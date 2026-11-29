// Intel macOS (x86_64) backend: NEXA programs compile to Mach-O code and
// link with Zig's bundled macOS SDK (`zig cc -target
// x86_64-macos.11.0-none`). These tests pin the code shape (the `_`
// symbol prefix, Mach-O sections, callee-saved r12-r15 for integers,
// xmm6-xmm9 for floats) and, more importantly, that programs assemble
// AND link into a valid Mach-O 64-bit x86_64 executable.
//
// Mach-O binaries CANNOT be run on this Linux machine (no Mac, no macOS
// emulator), so there is no runtime-output check here — the verification
// is the link itself (a misspelled symbol or a bad section would fail
// the link) plus `file` reporting a Mach-O executable.
//
// The Zig toolchain lives in `~/workspace/mac-tools` (Zig 0.17.1,
// extracted, not installed; see that directory's README.md). When it is
// absent the tests print a note and pass vacuously, so the suite stays
// green on machines without the toolchain.
use nexa::{compile_to_assembly_for_target, compile_to_binary_for_target, Target};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn mac_tools() -> Option<PathBuf> {
    let dir = std::env::var("NEXA_MAC_TOOLS")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            std::env::var("HOME")
                .map(|h| PathBuf::from(h).join("workspace/mac-tools"))
                .unwrap_or_else(|_| PathBuf::from("workspace/mac-tools"))
        });
    if dir.join("zig-x86_64-linux-0.17.1/zig").exists() {
        Some(dir)
    } else {
        None
    }
}

fn asm(source: &str) -> String {
    compile_to_assembly_for_target("test.nexa", source, Target::Macos).expect("should compile")
}

/// Compile a program to a Mach-O binary and return its path. Returns
/// None when the toolchain is absent.
fn compile_macos(name: &str, source: &str) -> Option<PathBuf> {
    let tools = mac_tools()?;
    let zig = tools.join("zig-x86_64-linux-0.17.1/zig");
    // The env only affects child processes spawned below.
    std::env::set_var(
        "NEXA_MACOS_CC",
        format!("{} cc -target x86_64-macos.11.0-none", zig.display()),
    );
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("macos-test-{}-{}-{}", name, std::process::id(), n));
    std::fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("program");
    compile_to_binary_for_target(
        &format!("{}.nexa", name),
        source,
        bin.to_str().unwrap(),
        Target::Macos,
    )
    .expect("should compile and link");
    Some(bin)
}

/// Assert the binary is a valid Mach-O 64-bit x86_64 executable.
fn assert_macho(bin: &PathBuf) {
    let out = Command::new("file")
        .arg(bin)
        .output()
        .expect("file should run");
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        text.contains("Mach-O 64-bit x86_64 executable"),
        "expected a Mach-O x86_64 executable, got: {}",
        text
    );
}

#[test]
fn asm_uses_macho_conventions() {
    let out = asm("var i = 0\ni = i + 1\nprint(i)\n");
    // Entry point and runtime helpers carry the macOS underscore prefix.
    assert!(out.contains("_main:"), "expected _main, got:\n{}", out);
    assert!(
        out.contains("___nexa_runtime_error"),
        "expected ___nexa_runtime_error, got:\n{}",
        out
    );
    assert!(out.contains("call _printf"), "expected call _printf, got:\n{}", out);
    // Mach-O sections, not ELF ones.
    assert!(out.contains(".section __TEXT,__text"), "expected __TEXT,__text, got:\n{}", out);
    assert!(out.contains(".section __TEXT,__const"), "expected __TEXT,__const, got:\n{}", out);
    assert!(out.contains(".section __DATA,__data"), "expected __DATA,__data, got:\n{}", out);
    assert!(!out.contains(".rodata"), "must not contain .rodata, got:\n{}", out);
    assert!(!out.contains("GNU-stack"), "must not contain GNU-stack, got:\n{}", out);
    assert!(!out.contains("call printf"), "must not call unprefixed printf, got:\n{}", out);
    // The integer variable lives in a callee-saved register.
    assert!(out.contains("r12"), "expected an r12 register use, got:\n{}", out);
}

#[test]
fn int_arithmetic_links() {
    let Some(bin) = compile_macos("int_arith", "print(7 + 8)\nprint(9 * 6)\nprint(20 - 4)\nprint(17 / 5)\nprint(17 % 5)\n") else {
        eprintln!("no macOS toolchain; skipping");
        return;
    };
    assert_macho(&bin);
}

#[test]
fn float_loop_links() {
    let Some(bin) = compile_macos(
        "float_loop",
        "var x = 0.0\nvar i = 0\nwhile i < 10 {\n  x = x + 0.5\n  i = i + 1\n}\nprint(x)\nprint(i)\n",
    ) else {
        eprintln!("no macOS toolchain; skipping");
        return;
    };
    assert_macho(&bin);
}

#[test]
fn string_concat_links() {
    let Some(bin) = compile_macos(
        "str_concat",
        "var s = \"hello\"\ns = s + \" world\"\nprint(s)\nprint(len(s))\n",
    ) else {
        eprintln!("no macOS toolchain; skipping");
        return;
    };
    assert_macho(&bin);
}

#[test]
fn action_call_links() {
    let Some(bin) = compile_macos(
        "action_call",
        "action double(n) {\n  return n * 2\n}\nprint(double(21))\n",
    ) else {
        eprintln!("no macOS toolchain; skipping");
        return;
    };
    assert_macho(&bin);
}

#[test]
fn fib_links() {
    let Some(bin) = compile_macos(
        "fib",
        "action fib(n) {\n  if n < 2 {\n    return n\n  }\n  return fib(n - 1) + fib(n - 2)\n}\nprint(fib(10))\n",
    ) else {
        eprintln!("no macOS toolchain; skipping");
        return;
    };
    assert_macho(&bin);
}
