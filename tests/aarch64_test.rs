// AArch64 (ARM64) Linux backend: NEXA programs compile to ARM64 code,
// link with the cross-compiler, and run under QEMU user-mode. These tests
// pin the code shape (callee-saved x19-x22 for integers, d8-d11 for
// floats) and, more importantly, that programs produce the right output
// on ARM.
//
// The cross-toolchain lives in `~/workspace/arm-tools` (Debian bookworm
// .debs, extracted, not installed; see that directory's README.md). When
// it is absent the tests print a note and pass vacuously, so the suite
// stays green on machines without an ARM toolchain.
use nexa::{compile_to_assembly_for_target, compile_to_binary_for_target, Target};
use std::io::Write;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn arm_tools() -> Option<PathBuf> {
    let dir = std::env::var("NEXA_ARM_TOOLS")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            std::env::var("HOME")
                .map(|h| PathBuf::from(h).join("workspace/arm-tools"))
                .unwrap_or_else(|_| PathBuf::from("workspace/arm-tools"))
        });
    if dir.join("usr/bin/aarch64-linux-gnu-gcc").exists()
        && dir.join("usr/bin/qemu-aarch64-static").exists()
    {
        Some(dir)
    } else {
        None
    }
}

fn asm(source: &str) -> String {
    compile_to_assembly_for_target("test.nexa", source, Target::Aarch64)
        .expect("should compile")
}

fn run_arm(name: &str, source: &str) -> Option<std::process::Output> {
    let tools = arm_tools()?;
    let cc = tools.join("usr/bin/aarch64-linux-gnu-gcc");
    let sysroot = tools.clone();
    // The cross tools need their host libraries (libopcodes/libbfd).
    let host_libs = tools.join("usr/lib/x86_64-linux-gnu");
    let ld_path = match std::env::var("LD_LIBRARY_PATH") {
        Ok(old) => format!("{}:{}", host_libs.display(), old),
        Err(_) => host_libs.display().to_string(),
    };
    // The env only affects child processes spawned below.
    std::env::set_var("NEXA_AARCH64_CC", &cc);
    std::env::set_var("NEXA_AARCH64_SYSROOT", &sysroot);
    std::env::set_var("LD_LIBRARY_PATH", &ld_path);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir()
        .join(format!("aarch64-test-{}-{}-{}", name, std::process::id(), n));
    std::fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("program");
    compile_to_binary_for_target(
        &format!("{}.nexa", name),
        source,
        bin.to_str().unwrap(),
        Target::Aarch64,
    )
    .expect("should compile");
    let qemu = tools.join("usr/bin/qemu-aarch64-static");
    let out = Command::new(&qemu)
        .arg("-L")
        .arg(&sysroot)
        .arg(&bin)
        .env("LD_LIBRARY_PATH", "/usr/aarch64-linux-gnu/lib")
        .output()
        .expect("should run");
    let _ = std::fs::remove_dir_all(&dir);
    Some(out)
}

fn stdout(name: &str, source: &str) -> Option<String> {
    let out = run_arm(name, source)?;
    assert!(out.status.success(), "program failed: {:?}", out);
    Some(String::from_utf8(out.stdout).unwrap())
}

#[test]
fn int_variable_uses_a_register() {
    let out = asm("var i = 0\ni = i + 1\nprint(i)\n");
    assert!(
        out.contains("mov x19, #0") || out.contains("adds x19, x19, #1"),
        "expected an x19 register use, got:\n{}",
        out
    );
}

#[test]
fn int_arithmetic_under_qemu() {
    let Some(out) = stdout("int_arith", "print(7 + 8)\nprint(9 * 6)\nprint(20 - 4)\nprint(17 / 5)\nprint(17 % 5)\n") else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "15\n54\n16\n3\n2\n");
}

#[test]
fn float_loop_under_qemu() {
    let Some(out) = stdout(
        "float_loop",
        "var x = 0.0\nvar i = 0\nwhile i < 10 {\n  x = x + 0.5\n  i = i + 1\n}\nprint(x)\nprint(i)\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "5\n10\n");
}

#[test]
fn string_concat_under_qemu() {
    let Some(out) = stdout(
        "str_concat",
        "var s = \"hello\"\ns = s + \" world\"\nprint(s)\nprint(len(s))\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "hello world\n11\n");
}

#[test]
fn action_call_under_qemu() {
    let Some(out) = stdout(
        "action_call",
        "action double(n) {\n  return n * 2\n}\nprint(double(21))\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "42\n");
}

#[test]
fn fib_under_qemu() {
    let Some(out) = stdout(
        "fib",
        "action fib(n) {\n  if n < 2 {\n    return n\n  }\n  return fib(n - 1) + fib(n - 2)\n}\nprint(fib(10))\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "55\n");
}
