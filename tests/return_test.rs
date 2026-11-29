//! Tests for `return`: actions can hand a value back to the caller.
//! The return type is inferred from the `return` statements (no returns,
//! or only bare `return`, means Void); every valued return in one action
//! must agree, and a valued action must return on every path.

use nexa::{analyze_source, compile_to_assembly, compile_to_binary, lint_source};
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn asm(source: &str) -> String {
    compile_to_assembly("test.nexa", source).expect("compiles")
}

fn accepts(source: &str) {
    let result = analyze_source("test.nexa", source);
    assert!(
        result.is_ok(),
        "Expected valid source, got: {:?}",
        result.err()
    );
}

fn rejects(source: &str) {
    let result = analyze_source("test.nexa", source);
    assert!(
        result.is_err(),
        "Expected semantic error, but source was accepted:\n{}",
        source
    );
    assert_eq!(result.unwrap_err().kind, "Semantic Error");
}

fn run_native(name: &str, source: &str) -> Output {
    let dir = PathBuf::from(format!(
        "target/return-tests/{}-{}-{}",
        name,
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("program");
    compile_to_binary(&format!("{}.nexa", name), source, bin.to_str().unwrap())
        .unwrap_or_else(|e| panic!("compilation failed for {}:\n{}", name, e));
    let output = Command::new(&bin)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("execute binary");
    let _ = fs::remove_dir_all(&dir);
    output
}

fn stdout_of(output: &Output) -> String {
    assert!(
        output.status.success(),
        "program failed: status {:?}, stderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout.clone()).expect("utf8 stdout")
}

#[test]
fn int_return_value_can_be_bound_and_nested() {
    let out = run_native(
        "int_return",
        r#"
action add(a, b) {
    return a + b
}

let x = add(10, 20)
print(x)
print(add(1, 2))
print(add(add(1, 2), add(3, 4)))
"#,
    );
    assert_eq!(stdout_of(&out), "30\n3\n10\n");
}

#[test]
fn float_return_value() {
    let out = run_native(
        "float_return",
        r#"
action half(x) {
    return x / 2.0
}

print(half(9.0))
"#,
    );
    assert_eq!(stdout_of(&out), "4.5\n");
}

#[test]
fn string_return_value() {
    let out = run_native(
        "string_return",
        r#"
action greet(name) {
    return "Hello " + name
}

print(greet("World"))
"#,
    );
    assert_eq!(stdout_of(&out), "Hello World\n");
}

#[test]
fn bool_return_value() {
    let out = run_native(
        "bool_return",
        r#"
action is_even(n) {
    return n % 2 == 0
}

print(is_even(4))
print(is_even(3))
"#,
    );
    assert_eq!(stdout_of(&out), "true\nfalse\n");
}

#[test]
fn early_return_in_if() {
    let out = run_native(
        "early_return",
        r#"
action abs(x) {
    if x < 0 {
        return 0 - x
    }
    return x
}

print(abs(0 - 5))
print(abs(3))
"#,
    );
    assert_eq!(stdout_of(&out), "5\n3\n");
}

#[test]
fn if_else_branches_both_return() {
    let out = run_native(
        "if_else_return",
        r#"
action pick(c) {
    if c {
        return 1
    } else {
        return 2
    }
}

print(pick(true))
print(pick(false))
"#,
    );
    assert_eq!(stdout_of(&out), "1\n2\n");
}

#[test]
fn recursive_fibonacci() {
    let out = run_native(
        "fibonacci",
        r#"
action fib(n) {
    if n < 2 {
        return n
    }
    return fib(n - 1) + fib(n - 2)
}

print(fib(10))
print(fib(0))
print(fib(1))
"#,
    );
    assert_eq!(stdout_of(&out), "55\n0\n1\n");
}

#[test]
fn bare_return_exits_void_action_early() {
    let out = run_native(
        "bare_return",
        r#"
action log(msg) {
    if msg == "" {
        return
    }
    print(msg)
}

log("")
log("hi")
"#,
    );
    assert_eq!(stdout_of(&out), "hi\n");
}

#[test]
fn return_inside_loop() {
    let out = run_native(
        "loop_return",
        r#"
action first_over(n) {
    var i = 0
    while i < 100 {
        if i > n {
            return i
        }
        i = i + 1
    }
    return 0 - 1
}

print(first_over(5))
"#,
    );
    assert_eq!(stdout_of(&out), "6\n");
}

#[test]
fn chained_calls_resolve_return_types() {
    // `double` returns what `add` returns, so the inference must resolve
    // the chain instead of leaving either type unknown.
    let out = run_native(
        "chained_return",
        r#"
action add(a, b) {
    return a + b
}

action double(x) {
    return add(x, x)
}

print(double(21))
"#,
    );
    assert_eq!(stdout_of(&out), "42\n");
}

#[test]
fn return_jumps_to_epilogue_without_zeroing_rax() {
    let out = asm(
        r#"
action add(a, b) {
    return a + b
}

print(add(1, 2))
"#,
    );
    assert!(
        out.contains("jmp __nexa_action_add_ret"),
        "return jumps to the action epilogue"
    );
    // The epilogue preserves the return value across the exit release
    // (which calls helpers that clobber rax) and never zeroes it.
    let epi = out
        .split("__nexa_action_add_ret:")
        .nth(1)
        .expect("return label in asm");
    let epi = epi.split("\n    ret").next().unwrap();
    assert!(
        epi.contains("push rax") && epi.contains("pop rax"),
        "the epilogue must preserve rax across the exit release: {epi}"
    );
    assert!(
        !epi.contains("xor eax, eax"),
        "the epilogue must not zero rax, or the return value is lost: {epi}"
    );
}

#[test]
fn void_call_still_zeroes_rax_but_valued_call_does_not() {
    let out = asm(
        r#"
action log(msg) {
    print(msg)
}

action add(a, b) {
    return a + b
}

log("hi")
print(add(1, 2))
"#,
    );
    assert!(
        out.contains("call __nexa_action_log\n    xor eax, eax"),
        "a void call leaves nothing behind, so rax is zeroed"
    );
    assert!(
        !out.contains("call __nexa_action_add\n    xor eax, eax"),
        "a valued call must keep its result in rax"
    );
}

#[test]
fn rejects_conflicting_return_types() {
    rejects(
        r#"
action f(c) {
    if c {
        return 1
    }
    return "x"
}

print(f(true))
"#,
    );
}

#[test]
fn rejects_top_level_return() {
    rejects("return 1\n");
}

#[test]
fn rejects_missing_return() {
    rejects(
        r#"
action f(c) {
    if c {
        return 1
    }
}

print(f(true))
"#,
    );
}

#[test]
fn rejects_void_action_as_value() {
    rejects(
        r#"
action log(msg) {
    print(msg)
}

let x = log("hi")
print(x)
"#,
    );
}

#[test]
fn rejects_bare_return_in_value_action() {
    rejects(
        r#"
action f(c) {
    if c {
        return
    }
    return 1
}

print(f(true))
"#,
    );
}

#[test]
fn rejects_return_of_void_call() {
    rejects(
        r#"
action f() {
    return print("hi")
}

print(f())
"#,
    );
}

#[test]
fn rejects_valued_return_in_handler_but_accepts_bare_return() {
    rejects(
        r#"
app("T") {
    state count = 0
    Window {
        Column {
            Button("b") {
                on_click {
                    return "x"
                }
            }
        }
    }
}
"#,
    );
    accepts(
        r#"
app("T") {
    state count = 0
    Window {
        Column {
            Button("b") {
                on_click {
                    if count == 0 {
                        return
                    }
                    count = count + 1
                }
            }
        }
    }
}
"#,
    );
}

#[test]
fn bare_return_in_handler_skips_the_rest_headless() {
    let source = r#"
app("T") {
    state count = 0
    Window {
        Column {
            Text(count)
            Button("b") {
                on_click {
                    if count == 0 {
                        return
                    }
                    count = count + 1
                }
            }
        }
    }
}
"#;
    let dir = PathBuf::from(format!(
        "target/return-tests/handler-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("program");
    compile_to_binary("handler.nexa", source, bin.to_str().unwrap())
        .expect("UI compilation failed");
    let mut child = Command::new(&bin)
        .env("NEXA_UI_HEADLESS", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn headless UI");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"click b\nquit\n")
        .unwrap();
    let output = child.wait_with_output().expect("headless UI output");
    let _ = fs::remove_dir_all(&dir);
    let text = stdout_of(&output);
    assert!(
        text.contains("Text 0"),
        "the early return keeps count at 0, got:\n{}",
        text
    );
}

#[test]
fn lint_counts_a_returned_variable_as_used() {
    let warnings = lint_source(
        "test.nexa",
        r#"
action f(a) {
    let y = a + 1
    return y
}

print(f(1))
"#,
    )
    .expect("valid source should parse");
    assert!(
        warnings.is_empty(),
        "a variable returned by an action is used, got: {:?}",
        warnings
    );
}
