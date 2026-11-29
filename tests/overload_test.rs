//! Overloading tests: several actions sharing one name, told apart by
//! their inferred parameter types; call sites resolve to the most specific
//! compatible overload. Native runs pin the dispatch; analyzer checks pin
//! the rejections.

use nexa::{analyze_source, compile_to_binary};
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn run_native(name: &str, source: &str) -> Output {
    let dir = PathBuf::from(format!(
        "target/overload-tests/{}-{}-{}",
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

fn run_headless(name: &str, source: &str, stdin_input: &str) -> Output {
    let dir = PathBuf::from(format!(
        "target/overload-tests/{}-{}-{}",
        name,
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("program");
    compile_to_binary(&format!("{}.nexa", name), source, bin.to_str().unwrap())
        .unwrap_or_else(|e| panic!("UI compilation failed for {}:\n{}", name, e));
    let mut child = Command::new(&bin)
        .env("NEXA_UI_HEADLESS", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("execute UI binary");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin_input.as_bytes())
        .unwrap();
    let output = child.wait_with_output().expect("wait for UI binary");
    let _ = fs::remove_dir_all(&dir);
    output
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).to_string()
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

#[test]
fn string_and_int_overloads() {
    let out = run_native(
        "log_both",
        "action log(msg) {\n    print(msg)\n}\naction log(n) {\n    print(n + 1)\n}\nlog(\"hello\")\nlog(41)\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "hello\n42\n");
}

#[test]
fn arity_overloads() {
    let out = run_native(
        "show_arity",
        "action show(x) {\n    print(x)\n}\naction show(x, y) {\n    print(x + y)\n}\nshow(5)\nshow(3, 4)\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "5\n7\n");
}

#[test]
fn float_and_int_overloads() {
    let out = run_native(
        "show_numeric",
        "action show(x) {\n    print(x + 1)\n}\naction show(x) {\n    print(x + 1.5)\n}\nshow(5)\nshow(2.5)\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "6\n4\n");
}

#[test]
fn bool_and_int_overloads() {
    let out = run_native(
        "show_bool",
        "action show(b) {\n    print(b)\n}\naction show(n) {\n    print(n + 1)\n}\nshow(true)\nshow(41)\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "true\n42\n");
}

#[test]
fn variable_argument_resolves_overload() {
    let out = run_native(
        "log_var",
        "action log(msg) {\n    print(msg)\n}\naction log(n) {\n    print(n + 1)\n}\nlet n = 42\nlet s = \"hi\"\nlog(n)\nlog(s)\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "43\nhi\n");
}

#[test]
fn overload_called_from_action_resolves_across_passes() {
    // greet(x) inside call_it cannot resolve until call_it's own parameter
    // is pinned by its call sites — the multi-pass fixpoint.
    let out = run_native(
        "nested_overload",
        "action greet(n) {\n    print(n + 1)\n}\naction greet(s) {\n    print(s)\n}\naction call_it(x) {\n    greet(x + 1)\n}\naction call_it(s) {\n    greet(s)\n}\ncall_it(41)\ncall_it(\"hi\")\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "43\nhi\n");
}

#[test]
fn ui_handler_calls_overload() {
    let out = run_headless(
        "ui_overload",
        "action announce(n) {\n    print(n + 100)\n}\naction announce(s) {\n    print(s)\n}\napp(\"Counter\") {\n    state count = 0\n\n    Window {\n        title(\"Counter\")\n        size(480, 320)\n\n        Column {\n            Text(count)\n\n            Button(\"Bump\") {\n                on_click {\n                    count = count + 1\n                    announce(count)\n                }\n            }\n        }\n    }\n}\n",
        "click Bump\nclick Bump\nquit\n",
    );
    assert!(out.status.success());
    assert!(
        stdout(&out).contains("101") && stdout(&out).contains("102"),
        "stdout was:\n{}",
        stdout(&out)
    );
}

#[test]
fn rejects_single_definition_called_with_two_types() {
    rejects(
        "action log(msg) {\n    print(msg)\n}\nlog(\"hello\")\nlog(123)\n",
    );
}

#[test]
fn rejects_no_matching_overload() {
    rejects("action show(n) {\n    print(n + 1)\n}\nshow(\"hi\")\n");
}

#[test]
fn rejects_ambiguous_overloads() {
    rejects(
        "action log(a) {\n    print(a)\n}\naction log(b) {\n    print(b)\n}\nlog(\"hi\")\n",
    );
}

#[test]
fn rejects_wrong_arity() {
    rejects("action show(x) {\n    print(x)\n}\nshow(1, 2)\n");
}

#[test]
fn rejects_undefined_action() {
    rejects("print(1)\nnosuch(2)\n");
}
