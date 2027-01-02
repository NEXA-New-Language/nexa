//! CLI builtins: args(), exit(code), eprint(value).
//!
//! Pinned semantics: args() is the command-line arguments after the
//! program name, as a fresh [String] on every call ([] when there are
//! none). exit(code) ends the program with that status, flushing
//! output first; the code is handed to the OS as-is. eprint(value)
//! is print to stderr for Int/Float/String/Bool, formatted exactly
//! like print; struct/enum/array values are a semantic error.

use nexa::{analyze_source, compile_to_assembly_for_target, compile_to_binary, Target};
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn rejects(source: &str) {
    let result = analyze_source("test.nexa", source);
    assert!(
        result.is_err(),
        "Expected semantic error, but source was accepted:\n{}",
        source
    );
    assert_eq!(result.unwrap_err().kind, "Semantic Error");
}

fn run_native(name: &str, source: &str, args: &[&str]) -> Output {
    let dir = PathBuf::from(format!(
        "target/cli-builtins-tests/{}-{}-{}",
        name,
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("program");
    compile_to_binary(&format!("{}.nexa", name), source, bin.to_str().unwrap())
        .unwrap_or_else(|e| panic!("compilation failed for {}:\n{}", name, e));
    let output = Command::new(fs::canonicalize(&bin).unwrap())
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("execute binary");
    let _ = fs::remove_dir_all(bin.parent().unwrap());
    output
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).to_string()
}

#[test]
fn args_are_the_arguments_after_the_program_name() {
    let out = run_native(
        "args",
        r#"
let a = args()
print(len(a))
for item in a {
    print(item)
}
"#,
        &["hello", "two words", ""],
    );
    assert!(out.status.success(), "stderr={}", stderr(&out));
    assert_eq!(stdout(&out), "3\nhello\ntwo words\n\n");
    assert_eq!(stderr(&out), "");
}

#[test]
fn args_is_empty_without_arguments() {
    let out = run_native(
        "args-empty",
        r#"
print(len(args()))
print(len(args()) == 0)
"#,
        &[],
    );
    assert!(out.status.success(), "stderr={}", stderr(&out));
    assert_eq!(stdout(&out), "0\ntrue\n");
}

#[test]
fn args_returns_a_fresh_array_each_call() {
    // Mutating one result must not leak into the next call.
    let out = run_native(
        "args-fresh",
        r#"
var a = args()
append(a, "extra")
print(len(a))
print(len(args()))
"#,
        &["one"],
    );
    assert!(out.status.success(), "stderr={}", stderr(&out));
    assert_eq!(stdout(&out), "2\n1\n");
}

#[test]
fn exit_ends_with_the_given_code_and_flushes_stdout() {
    let out = run_native(
        "exit-code",
        r#"
print("before")
exit(7)
print("after")
"#,
        &[],
    );
    assert_eq!(out.status.code(), Some(7));
    assert_eq!(stdout(&out), "before\n");
}

#[test]
fn exit_code_can_come_from_args() {
    // The self-hosting compiler shape: read args, report, exit.
    let out = run_native(
        "exit-from-args",
        r#"
let a = args()
if len(a) == 0 {
    eprint("usage: program <code>")
    exit(2)
}
exit(parse_int(a[0]))
"#,
        &[],
    );
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(stdout(&out), "");
    assert_eq!(stderr(&out), "usage: program <code>\n");

    let out = run_native(
        "exit-from-args-ok",
        r#"
let a = args()
if len(a) == 0 {
    eprint("usage: program <code>")
    exit(2)
}
exit(parse_int(a[0]))
"#,
        &["3"],
    );
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(stderr(&out), "");
}

#[test]
fn eprint_writes_scalars_to_stderr_like_print() {
    let out = run_native(
        "eprint",
        r#"
print("out")
eprint("err")
eprint(42)
eprint(4.0)
eprint(4.5)
eprint(true)
eprint("a" + "b")
"#,
        &[],
    );
    assert!(out.status.success(), "stderr={}", stderr(&out));
    assert_eq!(stdout(&out), "out\n");
    assert_eq!(stderr(&out), "err\n42\n4.0\n4.5\ntrue\nab\n");
}

#[test]
fn cli_builtins_work_through_wrapper_actions() {
    // exit pins its parameter as Int; eprint/args work untyped.
    let out = run_native(
        "wrappers",
        r#"
action die(code) {
    exit(code)
}
action log(message) {
    eprint(message)
}
action count_args() {
    return len(args())
}
log("wrapping")
print(count_args())
die(5)
"#,
        &["x", "y"],
    );
    assert_eq!(out.status.code(), Some(5));
    assert_eq!(stdout(&out), "2\n");
    assert_eq!(stderr(&out), "wrapping\n");
}

#[test]
fn cli_builtins_reject_wrong_shapes() {
    rejects("print(args(1))");
    rejects("exit()");
    rejects("exit(1, 2)");
    rejects("exit(\"1\")");
    rejects("exit(1.5)");
    rejects("eprint()");
    rejects("eprint(1, 2)");
    rejects("eprint([1, 2])");
    // Reserved names, like every other builtin.
    rejects("action args() {\n    return 1\n}");
    rejects("action exit(code) {\n    print(code)\n}");
    rejects("action eprint(value) {\n    print(value)\n}");
}

#[test]
fn eprint_rejects_struct_and_enum_values() {
    rejects(
        r#"
struct Point { x: Int, y: Int }
let p = Point { x: 1, y: 2 }
eprint(p)
"#,
    );
    rejects(
        r#"
enum Shape { Point, Circle(Float) }
eprint(Shape.Point)
"#,
    );
    // Also through an untyped wrapper action.
    rejects(
        r#"
struct Point { x: Int, y: Int }
action log(value) {
    eprint(value)
}
log(Point { x: 1, y: 2 })
"#,
    );
}

#[test]
fn all_targets_emit_runtime_calls() {
    // Assembly generation for every backend (runtime execution is
    // verified on x86_64 Linux above; the C runtime is shared, and
    // every main hands argc/argv to __nexa_init_args first).
    let source = r#"
let a = args()
eprint("err")
eprint(42)
eprint(4.5)
eprint(true)
print(len(a))
exit(0)
"#;
    for target in [
        Target::X86_64,
        Target::Aarch64,
        Target::Win64,
        Target::Macos,
        Target::MacosArm,
    ] {
        let asm = compile_to_assembly_for_target("test.nexa", source, target)
            .unwrap_or_else(|e| panic!("{:?} failed: {}", target, e));
        for symbol in [
            "__nexa_init_args",
            "__nexa_args",
            "__nexa_exit",
            "__nexa_eprint_string",
            "__nexa_eprint_int",
            "__nexa_eprint_float",
            "__nexa_eprint_bool",
        ] {
            assert!(
                asm.contains(symbol),
                "{:?} missing {} call",
                target,
                symbol
            );
        }
    }
}
