// Windows x86-64 backend: NEXA programs compile to Windows x86-64 code,
// link with the MinGW cross-compiler into a PE32+ .exe, and run under
// Wine. These tests pin the code shape (callee-saved r12-r15 for
// integers, xmm6-xmm9 for floats, Windows calling convention) and, more
// importantly, that programs produce the right output on Windows.
//
// The cross-toolchain lives in `~/workspace/win-tools` (MinGW-w64
// cross-gcc plus Wine 8.0, extracted, not installed; see that directory's
// README.md). When it is absent the tests print a note and pass
// vacuously, so the suite stays green on machines without a Windows
// toolchain.
use nexa::{compile_to_assembly_for_target, compile_to_binary_for_target, Target};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

// Wine's shared prefix serializes (and sometimes stalls) parallel
// invocations, so the Wine runs are serialized with this lock.
static WINE_LOCK: Mutex<()> = Mutex::new(());

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn win_tools() -> Option<PathBuf> {
    let dir = std::env::var("NEXA_WIN_TOOLS")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            std::env::var("HOME")
                .map(|h| PathBuf::from(h).join("workspace/win-tools"))
                .unwrap_or_else(|_| PathBuf::from("workspace/win-tools"))
        });
    if dir.join("usr/bin/x86_64-w64-mingw32-gcc-posix").exists()
        && dir.join("run-win.sh").exists()
    {
        Some(dir)
    } else {
        None
    }
}

fn asm(source: &str) -> String {
    compile_to_assembly_for_target("test.nexa", source, Target::Win64).expect("should compile")
}

fn run_win(name: &str, source: &str) -> Option<std::process::Output> {
    let tools = win_tools()?;
    let _guard = WINE_LOCK.lock().unwrap();
    let cc = tools.join("usr/bin/x86_64-w64-mingw32-gcc-posix");
    // The env only affects child processes spawned below.
    std::env::set_var("NEXA_WIN64_CC", &cc);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir()
        .join(format!("win64-test-{}-{}-{}", name, std::process::id(), n));
    std::fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("program.exe");
    compile_to_binary_for_target(
        &format!("{}.nexa", name),
        source,
        bin.to_str().unwrap(),
        Target::Win64,
    )
    .expect("should compile");
    let runner = tools.join("run-win.sh");
    // Wine programs always run under a timeout: a hung guest binary must
    // not stall the suite (the ARM string-concat hang wasted minutes).
    let out = Command::new("timeout")
        .arg("60")
        .arg(&runner)
        .arg(&bin)
        .output()
        .expect("should run");
    let _ = std::fs::remove_dir_all(&dir);
    Some(out)
}

fn stdout(name: &str, source: &str) -> Option<String> {
    let out = run_win(name, source)?;
    assert!(out.status.success(), "program failed: {:?}", out);
    // The MinGW CRT runs in text mode, so prints end in CRLF.
    Some(String::from_utf8(out.stdout).unwrap().replace("\r\n", "\n"))
}

#[test]
fn int_variable_uses_a_register() {
    let out = asm("var i = 0\ni = i + 1\nprint(i)\n");
    assert!(
        out.contains("add r12, 1") || out.contains("mov r12, rax"),
        "expected an r12 register use, got:\n{}",
        out
    );
}

#[test]
fn int_arithmetic_under_wine() {
    let Some(out) = stdout(
        "int_arith",
        "print(7 + 8)\nprint(9 * 6)\nprint(20 - 4)\nprint(17 / 5)\nprint(17 % 5)\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "15\n54\n16\n3\n2\n");
}

#[test]
fn float_loop_under_wine() {
    let Some(out) = stdout(
        "float_loop",
        "var x = 0.0\nvar i = 0\nwhile i < 10 {\n  x = x + 0.5\n  i = i + 1\n}\nprint(x)\nprint(i)\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "5\n10\n");
}

#[test]
fn string_concat_under_wine() {
    let Some(out) = stdout(
        "str_concat",
        "var s = \"hello\"\ns = s + \" world\"\nprint(s)\nprint(len(s))\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "hello world\n11\n");
}

#[test]
fn action_call_under_wine() {
    let Some(out) = stdout(
        "action_call",
        "action double(n) {\n  return n * 2\n}\nprint(double(21))\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "42\n");
}

#[test]
fn fib_under_wine() {
    let Some(out) = stdout(
        "fib",
        "action fib(n) {\n  if n < 2 {\n    return n\n  }\n  return fib(n - 1) + fib(n - 2)\n}\nprint(fib(10))\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "55\n");
}
