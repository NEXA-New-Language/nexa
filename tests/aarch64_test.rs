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

// ---- UI support (AArch64) ----
// The UI emitters were ported from the x86-64 backend: the render
// function, event handlers and the global `__nexa_ui_state` array are
// emitted as AArch64 code, and UI programs link the same C runtime
// (GTK first, headless fallback). Real GTK windows cannot be tested
// on this x86-64 machine; these tests verify the headless backend
// under QEMU instead, exactly like tests/ui_test.rs does natively.

const UI_COUNTER: &str = include_str!("../examples/ui_counter.nexa");
const UI_FORM: &str = include_str!("../examples/ui_form.nexa");
const UI_CALCULATOR: &str = include_str!("../examples/ui_calculator.nexa");

fn run_arm_ui(name: &str, source: &str, stdin_input: &str) -> Option<std::process::Output> {
    let tools = arm_tools()?;
    let cc = tools.join("usr/bin/aarch64-linux-gnu-gcc");
    let sysroot = tools.clone();
    let host_libs = tools.join("usr/lib/x86_64-linux-gnu");
    let ld_path = match std::env::var("LD_LIBRARY_PATH") {
        Ok(old) => format!("{}:{}", host_libs.display(), old),
        Err(_) => host_libs.display().to_string(),
    };
    std::env::set_var("NEXA_AARCH64_CC", &cc);
    std::env::set_var("NEXA_AARCH64_SYSROOT", &sysroot);
    std::env::set_var("LD_LIBRARY_PATH", &ld_path);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "aarch64-ui-test-{}-{}-{}",
        name,
        std::process::id(),
        n
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("program");
    compile_to_binary_for_target(
        &format!("{}.nexa", name),
        source,
        bin.to_str().unwrap(),
        Target::Aarch64,
    )
    .expect("UI program should compile for AArch64");
    let qemu = tools.join("usr/bin/qemu-aarch64-static");
    let mut child = Command::new(&qemu)
        .arg("-L")
        .arg(&sysroot)
        .arg(&bin)
        .env("LD_LIBRARY_PATH", "/usr/aarch64-linux-gnu/lib")
        .env("NEXA_UI_HEADLESS", "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("should run under QEMU");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin_input.as_bytes())
        .unwrap();
    let out = child.wait_with_output().expect("wait for UI binary");
    let _ = std::fs::remove_dir_all(&dir);
    Some(out)
}

#[test]
fn ui_app_emits_render_and_handlers() {
    let out = asm(UI_COUNTER);
    assert!(
        out.contains("__nexa_ui_render:"),
        "expected a render function, got:\n{}",
        out
    );
    assert!(
        out.contains("__nexa_ui_handler_0:"),
        "expected an Increment handler, got:\n{}",
        out
    );
    assert!(
        out.contains("__nexa_ui_handler_1:"),
        "expected a Reset handler, got:\n{}",
        out
    );
    assert!(out.contains("bl nexa_ui_init"), "expected nexa_ui_init call");
    assert!(out.contains("bl nexa_ui_run"), "expected nexa_ui_run call");
    assert!(
        out.contains("__nexa_ui_state:"),
        "expected the global UI state array, got:\n{}",
        out
    );
}

#[test]
fn ui_counter_clicks_under_qemu() {
    let Some(out) = run_arm_ui(
        "ui_counter",
        UI_COUNTER,
        "click Increment\nclick Increment\nclick Reset\nquit\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert!(
        out.status.success(),
        "counter exited with {:?}, stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    // Initial snapshot, then one snapshot per click.
    let snapshots: Vec<&str> = stdout.split("Window Counter size=480x320").collect();
    assert_eq!(snapshots.len(), 5, "expected 4 snapshots, got:\n{}", stdout);
    assert!(snapshots[1].contains("Text 0"), "initial:\n{}", stdout);
    assert!(snapshots[2].contains("Text 1"), "after 1st click:\n{}", stdout);
    assert!(snapshots[3].contains("Text 2"), "after 2nd click:\n{}", stdout);
    assert!(snapshots[4].contains("Text 0"), "after reset:\n{}", stdout);
    assert!(stdout.contains("Text Hello, NEXA!"));
}

#[test]
fn ui_form_typing_and_toggle_under_qemu() {
    let Some(out) = run_arm_ui(
        "ui_form",
        UI_FORM,
        "type name Alice\ntoggle checked\nquit\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert!(
        out.status.success(),
        "form exited with {:?}, stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let snapshots: Vec<&str> = stdout.split("Window Form size=400x300").collect();
    assert_eq!(snapshots.len(), 4, "expected 3 snapshots, got:\n{}", stdout);
    assert!(snapshots[1].contains("TextField NEXA"));
    assert!(snapshots[2].contains("TextField Alice"), "after typing:\n{}", stdout);
    assert!(snapshots[2].contains("Text Alice"), "after typing:\n{}", stdout);
    assert!(snapshots[3].contains("Checkbox true"), "after toggle:\n{}", stdout);
    assert!(snapshots[3].contains("Text true"), "after toggle:\n{}", stdout);
}

#[test]
fn ui_calculator_under_qemu() {
    let Some(out) = run_arm_ui(
        "ui_calculator",
        UI_CALCULATOR,
        "click 7\nclick +\nclick 8\nclick =\nclick C\nclick 9\nclick *\nclick 6\nclick =\nclick 8\nclick /\nclick 2\nclick =\nclick 5\nclick /\nclick 0\nclick =\nquit\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert!(
        out.status.success(),
        "calculator exited with {:?}, stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let snapshots: Vec<&str> = stdout.split("Window Calculator size=320x420").collect();
    assert_eq!(snapshots.len(), 19, "expected 18 snapshots, got:\n{}", stdout);
    assert!(snapshots[5].contains("Text 15"), "7 + 8:\n{}", stdout);
    assert!(snapshots[10].contains("Text 54"), "9 * 6:\n{}", stdout);
    assert!(snapshots[14].contains("Text 4"), "8 / 2:\n{}", stdout);
    assert!(snapshots[18].contains("Text 0"), "5 / 0 guard:\n{}", stdout);
}
