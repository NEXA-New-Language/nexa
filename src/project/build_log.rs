//! Build progress log: one line per pipeline stage, kept on screen.
//!
//! The summary form (default) names each stage with a percent; the
//! verbose form (`ilico build --verbose`) shows what the compiler
//! actually did behind the scenes — inferred action signatures, the
//! imports that were spliced in, per-action instruction counts counted
//! from the generated assembly, how many retain/release calls were
//! inserted, and the exact assembler/linker commands that ran. Every
//! number is counted or measured from the real build; nothing is
//! estimated.

use crate::semantics::AnalyzedProgram;
use crate::syntax::ast::Stmt;
use crate::Target;

/// Collects build log lines and optionally prints each one as it is
/// produced, so a failure leaves the completed stages (and the failed
/// one) visible above the error.
pub struct BuildLog {
    verbose: bool,
    print: bool,
    total: usize,
    stage: usize,
    pub lines: Vec<String>,
}

impl BuildLog {
    pub fn new(verbose: bool, print: bool) -> Self {
        BuildLog {
            verbose,
            print,
            // Summary: Parse, Check, Codegen, Assemble, Link.
            // Verbose adds Imports between Parse and Check, which is
            // the order the loader actually resolves them in.
            total: if verbose { 6 } else { 5 },
            stage: 0,
            lines: Vec::new(),
        }
    }

    pub fn verbose(&self) -> bool {
        self.verbose
    }

    fn emit(&mut self, line: String) {
        if self.print {
            println!("{}", line);
        }
        self.lines.push(line);
    }

    /// `   Compiling prime-counter (release)` — verbose adds the target.
    pub fn header(&mut self, name: &str, release: bool, target: Target) {
        let mode = if release { "release" } else { "debug" };
        if self.verbose {
            self.emit(format!(
                "   Compiling {} ({}, {})",
                name,
                mode,
                target_short_name(target)
            ));
        } else {
            self.emit(format!("   Compiling {} ({})", name, mode));
        }
    }

    /// One completed stage. `summary` is the short detail shown by
    /// default, `verbose` the full detail; extra verbose lines (for
    /// example the retain/release count under Codegen) follow indented
    /// to the detail column.
    pub fn stage(&mut self, name: &str, summary: &str, verbose: &str, extra: &[String]) {
        self.stage += 1;
        if self.verbose {
            self.emit(format!(
                "   [{}/{}] {:<12} {}",
                self.stage, self.total, name, verbose
            ));
            for line in extra {
                self.emit(format!("                      {}", line));
            }
        } else {
            let percent = self.stage * 100 / self.total;
            self.emit(format!(
                "   [{}/{}] {:<12} {:<28} {:>3}%",
                self.stage, self.total, name, summary, percent
            ));
        }
    }

    /// The stage that failed, in place of its completion line. The
    /// error itself is returned to the caller and printed there.
    pub fn stage_failed(&mut self, name: &str) {
        self.stage += 1;
        self.emit(format!(
            "   [{}/{}] {:<12} FAILED",
            self.stage, self.total, name
        ));
    }

    /// A FAILED line for a stage whose completion line already
    /// printed (the GTK fallback recompile failing after Assemble
    /// succeeded): same stage number, no advance.
    pub fn stage_failed_again(&mut self, name: &str) {
        self.emit(format!(
            "   [{}/{}] {:<12} FAILED",
            self.stage, self.total, name
        ));
    }

    /// Verbose-only extra lines under the stage just printed (used for
    /// the assembler commands, known only once assembly finished).
    pub fn extra_lines(&mut self, extra: &[String]) {
        if self.verbose {
            for line in extra {
                self.emit(format!("                      {}", line));
            }
        }
    }
}

fn target_short_name(target: Target) -> &'static str {
    match target {
        Target::X86_64 => "x86_64-linux",
        Target::Aarch64 => "aarch64-linux",
        Target::Win64 => "x86_64-windows",
        Target::Macos => "x86_64-macos",
        Target::MacosArm => "aarch64-macos",
    }
}

/// Architecture name for the summary Codegen line.
pub fn target_arch_name(target: Target) -> &'static str {
    match target {
        Target::X86_64 | Target::Win64 | Target::Macos => "x86_64",
        Target::Aarch64 | Target::MacosArm => "aarch64",
    }
}

/// Action signatures as inferred by semantic analysis, in definition
/// order (one entry per overload): `is_prime: Int -> Bool`.
/// Returns `no actions` for a program without any.
pub fn action_signatures(analyzed: &AnalyzedProgram) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut seen: Vec<(String, usize)> = Vec::new();
    for stmt in &analyzed.program.statements {
        if let Stmt::Action { name, .. } = stmt {
            let index = seen.iter().filter(|(n, _)| n == &name.name).count();
            seen.push((name.name.clone(), index));
            if let Some(sig) = analyzed
                .actions
                .get(&name.name)
                .and_then(|overloads| overloads.get(index))
            {
                let params: Vec<String> = sig.params.iter().map(|ty| format!("{:?}", ty)).collect();
                parts.push(format!(
                    "{}: {} -> {:?}",
                    name.name,
                    params.join(", "),
                    sig.ret
                ));
            }
        }
    }
    if parts.is_empty() {
        "no actions".to_string()
    } else {
        parts.join(", ")
    }
}

/// Counts taken from the generated assembly text.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct AsmStats {
    /// (action label name, instruction count) in assembly order.
    pub actions: Vec<(String, usize)>,
    /// Instruction count of the top-level `main`, when present.
    pub main_instructions: Option<usize>,
    /// `call __nexa_retain` sites in user-generated code (main,
    /// actions, UI render/handlers) — runtime helper bodies such as
    /// `__nexa_str_append` are not counted.
    pub retain_calls: usize,
    /// `call __nexa_release*` sites in user-generated code.
    pub release_calls: usize,
}

/// Count instructions per action and retain/release call sites in
/// generated assembly. A section runs from a top-level label to the
/// next top-level label (local `.L` labels and `<action>_ret` labels
/// stay inside their action). Instruction lines are the non-empty
/// lines that are neither directives (`.section`, `.globl`, ...) nor
/// labels nor comments.
pub fn asm_stats(asm: &str) -> AsmStats {
    let mut stats = AsmStats::default();
    // Current section: (label, instruction count, is_user_code).
    let mut current: Option<(String, usize, bool)> = None;
    let finish = |stats: &mut AsmStats, current: &mut Option<(String, usize, bool)>| {
        if let Some((label, count, _)) = current.take() {
            let bare = label.trim_start_matches('_');
            if let Some(action) = bare.strip_prefix("nexa_action_") {
                stats.actions.push((action.to_string(), count));
            } else if bare == "main" {
                stats.main_instructions = Some(count);
            }
        }
    };
    for raw in asm.lines() {
        let line = raw.trim();
        if let Some(label) = top_level_label(line) {
            let bare = label.trim_start_matches('_');
            if bare.starts_with("nexa_action_") && bare.ends_with("_ret") {
                continue;
            }
            finish(&mut stats, &mut current);
            let is_user_code = bare == "main"
                || bare.starts_with("nexa_action_")
                || bare == "nexa_ui_render"
                || bare.starts_with("nexa_ui_handler_")
                || bare.starts_with("nexa_ui_foreach_body_");
            current = Some((label.to_string(), 0, is_user_code));
            continue;
        }
        if line.is_empty()
            || line.starts_with('.')
            || line.starts_with('#')
            || line.starts_with("//")
            || line.starts_with(';')
        {
            continue;
        }
        if let Some((_, count, is_user_code)) = &mut current {
            *count += 1;
            if *is_user_code {
                if let Some(target) = call_target(line) {
                    let bare = target.trim_start_matches('_');
                    if bare == "nexa_retain" {
                        stats.retain_calls += 1;
                    } else if bare.starts_with("nexa_release") {
                        stats.release_calls += 1;
                    }
                }
            }
        }
    }
    finish(&mut stats, &mut current);
    stats
}

/// `name:` at the start of a line, excluding local labels (`.L3:`).
fn top_level_label(line: &str) -> Option<&str> {
    let (label, rest) = line.split_once(':')?;
    if label.is_empty()
        || label.starts_with('.')
        || !label
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
        || !(rest.is_empty() || rest.starts_with(char::is_whitespace))
    {
        return None;
    }
    Some(label)
}

/// The callee of a `call X` (x86_64) or `bl X` (aarch64) instruction.
fn call_target(line: &str) -> Option<&str> {
    let mut parts = line.split_whitespace();
    match parts.next()? {
        "call" | "bl" => parts.next(),
        _ => None,
    }
}

/// Verbose Codegen detail: `is_prime (42 instructions), main (128
/// instructions)`. Falls back to the total when the program has no
/// actions and no main section (a UI program's render code).
pub fn codegen_detail(stats: &AsmStats) -> String {
    let mut parts: Vec<String> = stats
        .actions
        .iter()
        .map(|(name, count)| format!("{} ({} instructions)", name, count))
        .collect();
    if let Some(count) = stats.main_instructions {
        parts.push(format!("main ({} instructions)", count));
    }
    if parts.is_empty() {
        "no action or main section".to_string()
    } else {
        parts.join(", ")
    }
}

/// Verbose retain/release line under Codegen.
pub fn retain_release_line(stats: &AsmStats) -> String {
    let total = stats.retain_calls + stats.release_calls;
    if total == 0 {
        "retain/release: 0 inserted (no heap values)".to_string()
    } else {
        format!(
            "retain/release: {} inserted ({} retain, {} release)",
            total, stats.retain_calls, stats.release_calls
        )
    }
}
