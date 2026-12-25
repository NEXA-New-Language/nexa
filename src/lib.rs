#![allow(clippy::result_large_err)]

pub mod cli;
pub mod codegen;
pub mod diagnostics;
pub mod imports;
pub mod ir;
pub mod lint;
pub mod project;
pub mod semantics;
pub mod span;
pub mod syntax;
pub mod types;
pub mod ui;
pub mod vm;

use codegen::{AArch64CodeGen, MacosArmCodeGen, MacosCodeGen, Win64CodeGen, X86_64CodeGen};

/// Embedded C source of the file runtime (save_text/load_text/split),
/// linked into every generated program: those are language builtins,
/// not UI-only.
pub const FILE_RUNTIME_C: &str = include_str!("file_runtime.c");

/// Compilation target. The default is the host x86-64; `Aarch64` emits
/// AArch64 (ARM64) Linux code, linked with the cross-compiler named by
/// the `ILICO_AARCH64_CC` environment variable (default
/// `aarch64-linux-gnu-gcc`) and the sysroot named by
/// `ILICO_AARCH64_SYSROOT` when set. `Win64` emits Windows x86-64 code
/// (PE32+), linked with the MinGW cross-compiler named by
/// `ILICO_WIN64_CC` (default `x86_64-w64-mingw32-gcc-posix`). `Macos`
/// emits Intel macOS (x86_64) Mach-O code, linked with the compiler
/// command named by `ILICO_MACOS_CC` (default `zig cc -target
/// x86_64-macos.11.0-none`). `MacosArm` emits Apple Silicon macOS
/// (aarch64) Mach-O code, linked with the compiler command named by
/// `ILICO_MACOS_ARM_CC` (default `zig cc -target
/// aarch64-macos.11.0-none`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Target {
    X86_64,
    Aarch64,
    Win64,
    Macos,
    MacosArm,
}

impl Target {
    /// Canonical target triples, in the order shown by `--help` and in
    /// invalid-target errors.
    pub const VALID_TRIPLES: [&'static str; 5] = [
        "x86_64-linux-gnu",
        "aarch64-linux-gnu",
        "x86_64-windows",
        "x86_64-apple-darwin",
        "aarch64-apple-darwin",
    ];

    /// The target this `ilico` binary itself runs on, detected from the
    /// host platform (never hard-coded to one machine). Unknown hosts
    /// fall back to the historic x86-64 Linux default.
    pub fn host() -> Target {
        match (std::env::consts::ARCH, std::env::consts::OS) {
            ("x86_64", "linux") => Target::X86_64,
            ("aarch64", "linux") => Target::Aarch64,
            ("x86_64", "windows") => Target::Win64,
            ("x86_64", "macos") => Target::Macos,
            ("aarch64", "macos") => Target::MacosArm,
            _ => Target::X86_64,
        }
    }

    pub fn from_str(s: &str) -> Option<Target> {
        match s {
            "x86_64" | "x86_64-linux" | "x86_64-linux-gnu" | "x86-64" => Some(Target::X86_64),
            "aarch64" | "aarch64-linux" | "aarch64-linux-gnu" | "arm64" => Some(Target::Aarch64),
            "win64" | "x86_64-windows" | "windows" => Some(Target::Win64),
            "macos" | "x86_64-macos" | "darwin" | "intel-mac" => Some(Target::Macos),
            "aarch64-apple-darwin" | "arm64-macos" | "apple-silicon" | "aarch64-macos"
            | "macos-arm" => Some(Target::MacosArm),
            _ => None,
        }
    }

    pub fn triple(&self) -> &'static str {
        match self {
            Target::X86_64 => "x86_64-linux-gnu",
            Target::Aarch64 => "aarch64-linux-gnu",
            Target::Win64 => "x86_64-windows",
            Target::Macos => "x86_64-apple-darwin",
            Target::MacosArm => "aarch64-apple-darwin",
        }
    }
}
use diagnostics::Diagnostic;
use semantics::SemanticAnalyzer;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use syntax::ast::Program;
use syntax::lexer::Lexer;
use syntax::parser::Parser;

thread_local! {
    /// True while running inside `with_compiler_stack`, so nested
    /// entry points (compile -> parse) do not spawn again.
    static ON_COMPILER_STACK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run a compilation step on a thread with a large stack.
///
/// The parser, analyzer and backends walk the syntax tree
/// recursively, and a long generated expression (`1 + 1 + ...`
/// thousands of terms) makes a tree thousands of levels deep. On a
/// default 8 MiB main-thread stack that overflows and aborts the
/// compiler; on this stack it compiles. The parser still rejects
/// trees past a fixed depth with a diagnostic, so the stack needed
/// is bounded. The reservation is virtual until touched.
pub(crate) fn with_compiler_stack<T: Send>(work: impl FnOnce() -> T + Send) -> T {
    if ON_COMPILER_STACK.with(|flag| flag.get()) {
        return work();
    }
    std::thread::scope(|scope| {
        let handle = std::thread::Builder::new()
            .name("ilico-compiler".to_string())
            .stack_size(256 * 1024 * 1024)
            .spawn_scoped(scope, || {
                ON_COMPILER_STACK.with(|flag| flag.set(true));
                work()
            });
        let handle = handle.expect("spawn compiler thread");
        match handle.join() {
            Ok(value) => value,
            // A compiler panic stays a panic, with its message.
            Err(payload) => std::panic::resume_unwind(payload),
        }
    })
}

pub fn parse_source(file_name: &str, source: &str) -> Result<Program, Diagnostic> {
    with_compiler_stack(|| {
        let mut lexer = Lexer::new(file_name, source);
        let tokens = lexer.tokenize()?;
        let mut parser = Parser::new(file_name, tokens);
        parser.parse_program()
    })
}

pub fn analyze_source(file_name: &str, source: &str) -> Result<Program, Diagnostic> {
    with_compiler_stack(|| {
        let program = parse_source(file_name, source)?;
        let mut analyzer = SemanticAnalyzer::new(file_name);
        analyzer.analyze(&program)?;
        Ok(program)
    })
}

/// Run `ilico lint` over a source file: parse it and return the advisory
/// warnings. A parse failure is returned as an error; warnings never fail.
pub fn lint_source(file_name: &str, source: &str) -> Result<Vec<Diagnostic>, Diagnostic> {
    with_compiler_stack(|| {
        let program = parse_source(file_name, source)?;
        Ok(lint::lint_program(file_name, &program))
    })
}

/// True when the source is a NEXA UI 1.0 application (`app("Name") { ... }`).
/// Parse failures return false; the real parse reports the error later.
pub fn source_has_ui_app(source: &str) -> bool {
    parse_source("<ui-check>", source)
        .map(|program| ui::is_ui_program(&program))
        .unwrap_or(false)
}

pub fn compile_to_assembly(file_name: &str, source: &str) -> Result<String, Diagnostic> {
    compile_to_assembly_for_target(file_name, source, Target::X86_64)
}

pub fn compile_to_assembly_for_target(
    file_name: &str,
    source: &str,
    target: Target,
) -> Result<String, Diagnostic> {
    with_compiler_stack(|| compile_to_assembly_inner(file_name, source, target))
}

fn compile_to_assembly_inner(
    file_name: &str,
    source: &str,
    target: Target,
) -> Result<String, Diagnostic> {
    let program = parse_source(file_name, source)?;
    let mut analyzer = SemanticAnalyzer::new(file_name);
    let analyzed = analyzer.analyze_program(&program)?;
    match target {
        Target::X86_64 => {
            let codegen = X86_64CodeGen::new();
            Ok(codegen.generate_analyzed(&analyzed))
        }
        Target::Aarch64 => {
            let codegen = AArch64CodeGen::new();
            Ok(codegen.generate_analyzed(&analyzed))
        }
        Target::Win64 => {
            let codegen = Win64CodeGen::new();
            Ok(codegen.generate_analyzed(&analyzed))
        }
        Target::Macos => {
            let codegen = MacosCodeGen::new();
            Ok(codegen.generate_analyzed(&analyzed))
        }
        Target::MacosArm => {
            let codegen = MacosArmCodeGen::new();
            Ok(codegen.generate_analyzed(&analyzed))
        }
    }
}

pub fn compile_to_binary(
    file_name: &str,
    source: &str,
    output_path: &str,
) -> Result<(), Diagnostic> {
    compile_to_binary_for_target(file_name, source, output_path, Target::X86_64)
}

pub fn compile_to_binary_for_target(
    file_name: &str,
    source: &str,
    output_path: &str,
    target: Target,
) -> Result<(), Diagnostic> {
    let ui = source_has_ui_app(source);
    let asm_code = compile_to_assembly_for_target(file_name, source, target)?;
    link_asm_for_target(file_name, &asm_code, output_path, ui, target)
}

/// Render a diagnostic against the source of the file it names. The entry
/// source is used when the diagnostic names the entry file; otherwise the
/// named file is read (imported files live at absolute paths in diagnostics,
/// so this works from any working directory).
pub fn render_diagnostic(diag: &Diagnostic, entry_source: &str, entry_path: &Path) -> String {
    if Path::new(&diag.file_name) == entry_path {
        return diag.render(entry_source);
    }
    match fs::read_to_string(&diag.file_name) {
        Ok(text) => diag.render(&text),
        Err(_) => diag.render(entry_source),
    }
}

/// Analyze and generate assembly from an already-loaded program (imports
/// resolved by the module loader).
pub fn compile_program_to_assembly(program: &Program, file_name: &str) -> Result<String, Diagnostic> {
    compile_program_to_assembly_for_target(program, file_name, Target::X86_64)
}

pub fn compile_program_to_assembly_for_target(
    program: &Program,
    file_name: &str,
    target: Target,
) -> Result<String, Diagnostic> {
    with_compiler_stack(|| compile_program_inner(program, file_name, target))
}

fn compile_program_inner(
    program: &Program,
    file_name: &str,
    target: Target,
) -> Result<String, Diagnostic> {
    let analyzed = analyze_program(program, file_name)?;
    Ok(generate_assembly(&analyzed, target))
}

/// Semantic analysis of an already-loaded program, split out from
/// code generation so the project builder can log the Check and
/// Codegen stages (and the inferred signatures) separately.
pub fn analyze_program(
    program: &Program,
    file_name: &str,
) -> Result<semantics::AnalyzedProgram, Diagnostic> {
    with_compiler_stack(|| {
        let mut analyzer = SemanticAnalyzer::new(file_name);
        analyzer.analyze_program(program)
    })
}

/// Generate assembly from an analyzed program for `target`.
pub fn generate_assembly(analyzed: &semantics::AnalyzedProgram, target: Target) -> String {
    with_compiler_stack(|| generate_assembly_inner(analyzed, target))
}

fn generate_assembly_inner(analyzed: &semantics::AnalyzedProgram, target: Target) -> String {
    match target {
        Target::X86_64 => {
            let codegen = X86_64CodeGen::new();
            codegen.generate_analyzed(analyzed)
        }
        Target::Aarch64 => {
            let codegen = AArch64CodeGen::new();
            codegen.generate_analyzed(analyzed)
        }
        Target::Win64 => {
            let codegen = Win64CodeGen::new();
            codegen.generate_analyzed(analyzed)
        }
        Target::Macos => {
            let codegen = MacosCodeGen::new();
            codegen.generate_analyzed(analyzed)
        }
        Target::MacosArm => {
            let codegen = MacosArmCodeGen::new();
            codegen.generate_analyzed(analyzed)
        }
    }
}

/// Load a program from a file (resolving its imports) and compile it to
/// assembly.
pub fn compile_file_to_assembly(path: &Path, ctx: &imports::ImportContext) -> Result<String, Diagnostic> {
    compile_file_to_assembly_for_target(path, ctx, Target::X86_64)
}

pub fn compile_file_to_assembly_for_target(
    path: &Path,
    ctx: &imports::ImportContext,
    target: Target,
) -> Result<String, Diagnostic> {
    with_compiler_stack(|| {
        let program = imports::load_program(path, ctx)?;
        compile_program_to_assembly_for_target(&program, &path.display().to_string(), target)
    })
}

/// Load a program from a file (resolving its imports) and compile it to a
/// native binary. The UI check runs on the loaded program, so an app living
/// in an imported file is still detected.
pub fn compile_file_to_binary(
    path: &Path,
    output_path: &str,
    ctx: &imports::ImportContext,
) -> Result<(), Diagnostic> {
    compile_file_to_binary_for_target(path, output_path, ctx, Target::X86_64)
}

pub fn compile_file_to_binary_for_target(
    path: &Path,
    output_path: &str,
    ctx: &imports::ImportContext,
    target: Target,
) -> Result<(), Diagnostic> {
    with_compiler_stack(|| {
        let file_name = path.display().to_string();
        let program = imports::load_program(path, ctx)?;
        let ui = ui::is_ui_program(&program);
        let asm_code = compile_program_to_assembly_for_target(&program, &file_name, target)?;
        link_asm_for_target(&file_name, &asm_code, output_path, ui, target)
    })
}

/// Analyze a program loaded from a file (resolving its imports).
pub fn analyze_file(path: &Path, ctx: &imports::ImportContext) -> Result<Program, Diagnostic> {
    with_compiler_stack(|| {
        let program = imports::load_program(path, ctx)?;
        let mut analyzer = SemanticAnalyzer::new(path.display().to_string());
        analyzer.analyze(&program)?;
        Ok(program)
    })
}

/// Check a program loaded from a file (resolving its imports), collecting
/// every error instead of stopping at the first. Load failures (parse,
/// IO, import) are a single error. Returns the errors, empty when the
/// program is clean. Only `ilico check` uses this; build and run keep
/// stopping at the first error.
pub fn check_file(path: &Path, ctx: &imports::ImportContext) -> Vec<Diagnostic> {
    with_compiler_stack(|| match imports::load_program(path, ctx) {
        Ok(program) => {
            let mut analyzer = SemanticAnalyzer::new(path.display().to_string());
            analyzer.analyze_program_multi(&program).1
        }
        Err(diag) => vec![diag],
    })
}

/// Lint a program loaded from a file (resolving its imports).
pub fn lint_file(
    path: &Path,
    ctx: &imports::ImportContext,
) -> Result<Vec<Diagnostic>, Diagnostic> {
    with_compiler_stack(|| {
        let program = imports::load_program(path, ctx)?;
        Ok(lint::lint_program(&path.display().to_string(), &program))
    })
}

/// Write generated assembly to a temporary file and link it into a native
/// binary, removing the temporary file afterwards.
fn link_asm(
    file_name: &str,
    asm_code: &str,
    output_path: &str,
    ui: bool,
) -> Result<(), Diagnostic> {
    link_asm_for_target(file_name, asm_code, output_path, ui, Target::X86_64)
}

fn link_asm_for_target(
    file_name: &str,
    asm_code: &str,
    output_path: &str,
    ui: bool,
    target: Target,
) -> Result<(), Diagnostic> {
    if let Some(parent) = std::path::Path::new(output_path).parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| {
                Diagnostic::error(
                    "IO Error",
                    file_name,
                    crate::span::Span::new(0, 0, 1, 1),
                    format!("Cannot create output directory: {}", e),
                    None,
                )
            })?;
        }
    }
    let temp_asm = format!("{}.{}.s", output_path, std::process::id());

    fs::write(&temp_asm, asm_code).map_err(|e| {
        Diagnostic::error(
            "IO Error",
            file_name,
            crate::span::Span::new(0, 0, 1, 1),
            format!("Cannot write assembly: {}", e),
            None,
        )
    })?;

    let result = link_native_binary_for_target(Path::new(&temp_asm), Path::new(output_path), ui, &[], target);
    let _ = fs::remove_file(&temp_asm);

    result.map_err(|msg| {
        Diagnostic::error(
            "Linker Error",
            file_name,
            crate::span::Span::new(0, 0, 1, 1),
            msg,
            None,
        )
    })
}

/// Link generated assembly into a native binary with `cc`.
///
/// For UI programs the native UI runtime (`src/ui/runtime.c`) is compiled
/// and linked as well. It first tries to link the windowed GTK 3 backend;
/// if GTK cannot be linked on this machine it falls back to the headless
/// backend (`-DNEXA_UI_NO_GTK`), so UI programs always build.
pub fn link_native_binary(
    asm_path: &Path,
    output_path: &Path,
    ui: bool,
    extra_cc_args: &[&str],
) -> Result<(), String> {
    link_native_binary_for_target(asm_path, output_path, ui, extra_cc_args, Target::X86_64)
}

/// Link with an explicit target. For `Aarch64` the cross-compiler comes
/// from `ILICO_AARCH64_CC` (default `aarch64-linux-gnu-gcc`) and the
/// sysroot from `ILICO_AARCH64_SYSROOT` when set; the cross tools also need
/// their host libraries (e.g. libopcodes/libbfd) on `LD_LIBRARY_PATH`,
/// which the caller sets up. For `Macos` the compiler command comes from
/// `ILICO_MACOS_CC` (default `zig cc -target x86_64-macos.11.0-none`);
/// for `MacosArm` it comes from `ILICO_MACOS_ARM_CC` (default `zig cc
/// -target aarch64-macos.11.0-none`).
pub fn link_native_binary_for_target(
    asm_path: &Path,
    output_path: &Path,
    ui: bool,
    extra_cc_args: &[&str],
    target: Target,
) -> Result<(), String> {
    link_native_binary_staged(asm_path, output_path, ui, extra_cc_args, target, &mut |_| {})
        .map(|_| ())
        .map_err(|failure| failure.message)
}

/// Which phase of assembling/linking failed, so the build log can
/// mark the right stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkStage {
    Assemble,
    Link,
}

/// The commands that actually ran to assemble and link, in order.
/// The verbose build log prints them verbatim.
#[derive(Debug, Clone, Default)]
pub struct LinkReport {
    pub assemble_commands: Vec<String>,
    pub link_commands: Vec<String>,
}

/// A failed assemble/link, with the commands attempted up to the
/// failure (including a GTK fallback retry when one happened).
#[derive(Debug)]
pub struct LinkFailure {
    pub stage: LinkStage,
    pub message: String,
    pub report: LinkReport,
}

/// Assemble then link as two real phases: each input (generated
/// assembly, file runtime, UI runtime) is compiled to an object file
/// with `cc -c`, then the objects are linked. `on_assembled` runs
/// between the phases with the assemble commands, so the build log
/// can print its Assemble stage before linking starts. The GTK
/// fallback recompiles only the UI runtime headless and relinks.
pub fn link_native_binary_staged(
    asm_path: &Path,
    output_path: &Path,
    ui: bool,
    extra_cc_args: &[&str],
    target: Target,
    on_assembled: &mut dyn FnMut(&[String]),
) -> Result<LinkReport, LinkFailure> {
    let mut report = LinkReport::default();
    let runtime_path: Option<PathBuf> = if ui {
        let path = PathBuf::from(format!("{}.ilico-ui-runtime.c", output_path.display()));
        if let Err(e) = fs::write(&path, ui::RUNTIME_C) {
            return Err(LinkFailure {
                stage: LinkStage::Assemble,
                message: format!("Cannot write UI runtime source: {}", e),
                report,
            });
        }
        Some(path)
    } else {
        None
    };
    let file_runtime_path =
        PathBuf::from(format!("{}.ilico-file-runtime.c", output_path.display()));
    if let Err(e) = fs::write(&file_runtime_path, FILE_RUNTIME_C) {
        if let Some(path) = &runtime_path {
            let _ = fs::remove_file(path);
        }
        return Err(LinkFailure {
            stage: LinkStage::Assemble,
            message: format!("Cannot write file runtime source: {}", e),
            report,
        });
    }

    let result = link_attempt(
        asm_path,
        runtime_path.as_deref(),
        &file_runtime_path,
        output_path,
        extra_cc_args,
        target,
        &mut report,
        on_assembled,
    );

    if let Some(path) = &runtime_path {
        let _ = fs::remove_file(path);
    }
    let _ = fs::remove_file(&file_runtime_path);
    result.map(|_| report)
}

/// Object file path for an input: `<input>.o` next to the input, so
/// the generated assembly `name.s` assembles to `name.s.o` and the
/// runtime sources to `<output>.ilico-*-runtime.c.o`. All are removed
/// after linking.
fn object_path(input: &Path) -> PathBuf {
    PathBuf::from(format!("{}.o", input.display()))
}

/// Render a command the way it was invoked, quoting arguments that
/// contain whitespace so the line can be pasted into a shell.
fn render_command(prog: &str, args: &[String]) -> String {
    let mut parts = vec![prog.to_string()];
    for arg in args {
        if arg.chars().any(char::is_whitespace) {
            parts.push(format!("'{}'", arg.replace('\'', "'\\''")));
        } else {
            parts.push(arg.clone());
        }
    }
    parts.join(" ")
}

fn link_attempt(
    asm_path: &Path,
    runtime_path: Option<&Path>,
    file_runtime_path: &Path,
    output_path: &Path,
    extra_cc_args: &[&str],
    target: Target,
    report: &mut LinkReport,
    on_assembled: &mut dyn FnMut(&[String]),
) -> Result<(), LinkFailure> {
    // The C compiler that assembles and links. For AArch64 this is the
    // cross-compiler (plus its sysroot); for Win64 the MinGW cross-compiler;
    // for Macos it is the Zig driver command (program plus arguments, e.g.
    // `zig cc -target x86_64-macos.11.0-none`); for x86-64 it is the host
    // `cc`. The command string is split on whitespace: the first word is
    // the program, the rest are leading arguments.
    let (cc, sysroot): (String, Option<String>) = match target {
        Target::X86_64 => ("cc".to_string(), None),
        Target::Aarch64 => (
            std::env::var("ILICO_AARCH64_CC")
                .unwrap_or_else(|_| "aarch64-linux-gnu-gcc".to_string()),
            std::env::var("ILICO_AARCH64_SYSROOT").ok(),
        ),
        Target::Win64 => (
            std::env::var("ILICO_WIN64_CC")
                .unwrap_or_else(|_| "x86_64-w64-mingw32-gcc-posix".to_string()),
            None,
        ),
        Target::Macos => (
            std::env::var("ILICO_MACOS_CC")
                .unwrap_or_else(|_| "zig cc -target x86_64-macos.11.0-none".to_string()),
            None,
        ),
        Target::MacosArm => (
            std::env::var("ILICO_MACOS_ARM_CC")
                .unwrap_or_else(|_| "zig cc -target aarch64-macos.11.0-none".to_string()),
            None,
        ),
    };
    let cc_parts: Vec<String> = cc.split_whitespace().map(|w| w.to_string()).collect();
    let cc_prog = cc_parts.first().cloned().unwrap_or_else(|| "cc".to_string());
    let cc_args: Vec<String> = cc_parts.iter().skip(1).cloned().collect();

    // Leading arguments for compiling one input to an object. The
    // macOS driver arguments (`cc -target ...`) are required here;
    // the other targets historically pass none. `-s` (strip) is a
    // link-only flag and is filtered out of the compile phase.
    let compile_prefix: Vec<String> = {
        let mut prefix: Vec<String> = if target == Target::Macos || target == Target::MacosArm {
            cc_args.clone()
        } else {
            vec![]
        };
        if let Some(root) = &sysroot {
            prefix.push(format!("--sysroot={}", root));
        }
        prefix.extend(
            extra_cc_args
                .iter()
                .filter(|a| **a != "-s")
                .map(|a| a.to_string()),
        );
        prefix
    };
    // Leading arguments for the link itself. The Linux-only hardening
    // flags (PIE, full RELRO, noexecstack) do not apply to a Windows
    // PE link or a macOS Mach-O link; MinGW and Zig handle their
    // executables.
    let link_prefix: Vec<String> = {
        let mut prefix: Vec<String> = if target == Target::Win64 {
            vec![]
        } else if target == Target::Macos || target == Target::MacosArm {
            cc_args.clone()
        } else {
            vec![
                // Position-independent executable with full RELRO and an
                // immediate binding of lazy symbols (hardening; see README).
                "-pie".to_string(),
                "-fPIE".to_string(),
                "-Wl,-z,relro,-z,now,-z,noexecstack".to_string(),
            ]
        };
        if let Some(root) = &sysroot {
            prefix.push(format!("--sysroot={}", root));
        }
        prefix.extend(extra_cc_args.iter().map(|a| a.to_string()));
        prefix
    };

    let run = |args: &[String]| -> Result<std::process::Output, String> {
        Command::new(&cc_prog)
            .args(args)
            .output()
            .map_err(|e| format!("Failed to invoke linker '{}': {}", cc, e))
    };

    // Assemble phase: one `cc -c` per input, in link order.
    let mut inputs: Vec<PathBuf> = Vec::new();
    if let Some(runtime) = runtime_path {
        inputs.push(runtime.to_path_buf());
    }
    inputs.push(file_runtime_path.to_path_buf());
    inputs.push(asm_path.to_path_buf());
    let objects: Vec<PathBuf> = inputs.iter().map(|input| object_path(input)).collect();
    let cleanup_objects = |objects: &[PathBuf]| {
        for object in objects {
            let _ = fs::remove_file(object);
        }
    };

    for (input, object) in inputs.iter().zip(&objects) {
        let mut args = compile_prefix.clone();
        args.push("-c".to_string());
        args.push(input.to_string_lossy().into_owned());
        args.push("-o".to_string());
        args.push(object.to_string_lossy().into_owned());
        report.assemble_commands.push(render_command(&cc_prog, &args));
        match run(&args) {
            Ok(output) if output.status.success() => {}
            Ok(output) => {
                let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
                cleanup_objects(&objects);
                return Err(LinkFailure {
                    stage: LinkStage::Assemble,
                    message: format!(
                        "Assembler failed to generate object file.{}",
                        if stderr.trim().is_empty() {
                            String::new()
                        } else {
                            format!("\n{}", stderr.trim())
                        }
                    ),
                    report: std::mem::take(report),
                });
            }
            Err(message) => {
                cleanup_objects(&objects);
                return Err(LinkFailure {
                    stage: LinkStage::Assemble,
                    message,
                    report: std::mem::take(report),
                });
            }
        }
    }
    on_assembled(&report.assemble_commands);

    // Link phase, with the GTK fallback: a link failure mentioning
    // GTK means this machine cannot link the windowed backend, so
    // recompile the UI runtime headless and relink without GTK.
    let mut with_gtk = runtime_path.is_some();
    loop {
        let mut args = link_prefix.clone();
        args.extend(objects.iter().map(|o| o.to_string_lossy().into_owned()));
        args.push("-o".to_string());
        args.push(output_path.to_string_lossy().into_owned());
        args.push("-lm".to_string());
        if with_gtk {
            args.extend(gtk_link_args());
        }
        report.link_commands.push(render_command(&cc_prog, &args));
        match run(&args) {
            Ok(output) if output.status.success() => {
                cleanup_objects(&objects);
                return Ok(());
            }
            Ok(output) => {
                let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
                if with_gtk
                    && (stderr.contains("gtk")
                        || stderr.contains("gdk")
                        || stderr.contains("pango")
                        || stderr.contains("cannot find -l"))
                {
                    with_gtk = false;
                    // Recompile only the UI runtime, headless.
                    let runtime = runtime_path.expect("with_gtk implies a UI runtime");
                    let object = object_path(runtime);
                    let mut args = compile_prefix.clone();
                    args.push("-DNEXA_UI_NO_GTK".to_string());
                    args.push("-c".to_string());
                    args.push(runtime.to_string_lossy().into_owned());
                    args.push("-o".to_string());
                    args.push(object.to_string_lossy().into_owned());
                    report.assemble_commands.push(render_command(&cc_prog, &args));
                    match run(&args) {
                        Ok(output) if output.status.success() => continue,
                        Ok(output) => {
                            let stderr =
                                String::from_utf8_lossy(&output.stderr).into_owned();
                            cleanup_objects(&objects);
                            return Err(LinkFailure {
                                stage: LinkStage::Assemble,
                                message: format!(
                                    "Assembler failed to generate object file.{}",
                                    if stderr.trim().is_empty() {
                                        String::new()
                                    } else {
                                        format!("\n{}", stderr.trim())
                                    }
                                ),
                                report: std::mem::take(report),
                            });
                        }
                        Err(message) => {
                            cleanup_objects(&objects);
                            return Err(LinkFailure {
                                stage: LinkStage::Assemble,
                                message,
                                report: std::mem::take(report),
                            });
                        }
                    }
                }
                cleanup_objects(&objects);
                return Err(LinkFailure {
                    stage: LinkStage::Link,
                    message: format!(
                        "Linker failed to generate native binary.{}",
                        if stderr.trim().is_empty() {
                            String::new()
                        } else {
                            format!("\n{}", stderr.trim())
                        }
                    ),
                    report: std::mem::take(report),
                });
            }
            Err(message) => {
                cleanup_objects(&objects);
                return Err(LinkFailure {
                    stage: LinkStage::Link,
                    message,
                    report: std::mem::take(report),
                });
            }
        }
    }
}

/// Link arguments for GTK 3. The runtime library is usually present
/// without its development symlinks, so versioned `.so.0` files are passed
/// by path when the unversioned `.so` is missing.
fn gtk_link_args() -> Vec<String> {
    let libs = [
        "gtk-3",
        "gdk-3",
        "pangocairo-1.0",
        "pango-1.0",
        "atk-1.0",
        "cairo-gobject",
        "cairo",
        "gdk_pixbuf-2.0",
        "gio-2.0",
        "gobject-2.0",
        "glib-2.0",
    ];
    let dir = "/usr/lib/x86_64-linux-gnu";
    libs.iter()
        .map(|lib| {
            let so = format!("{}/lib{}.so", dir, lib);
            if Path::new(&so).exists() {
                return format!("-l{}", lib);
            }
            let so0 = format!("{}/lib{}.so.0", dir, lib);
            if Path::new(&so0).exists() {
                return so0;
            }
            format!("-l{}", lib)
        })
        .collect()
}
