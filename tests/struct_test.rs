//! Struct tests: named structs with typed fields, heap allocation,
//! field access/assignment, structs as action parameters, and UI state.

use nexa::compile_to_binary;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn build(name: &str, source: &str) -> PathBuf {
    let dir = PathBuf::from(format!(
        "target/struct-tests/{}-{}-{}",
        name,
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("program");
    compile_to_binary(&format!("{}.nexa", name), source, bin.to_str().unwrap())
        .unwrap_or_else(|e| panic!("compilation failed for {}:\n{}", name, e));
    bin
}

fn run_native(name: &str, source: &str) -> Output {
    let bin = build(name, source);
    let output = Command::new(&bin)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("execute binary");
    let _ = fs::remove_dir_all(bin.parent().unwrap());
    output
}

fn run_headless(name: &str, source: &str, stdin_input: &str) -> Output {
    let bin = build(name, source);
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
    let _ = fs::remove_dir_all(bin.parent().unwrap());
    output
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn rejects(name: &str, source: &str) {
    let dir = PathBuf::from(format!(
        "target/struct-tests/reject-{}-{}-{}",
        name,
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("program");
    let err = compile_to_binary(
        &format!("{}.nexa", name),
        source,
        bin.to_str().unwrap(),
    )
    .expect_err("expected a semantic error");
    assert!(
        err.kind == "Semantic Error",
        "expected a Semantic Error, got {}: {}",
        err.kind,
        err.message
    );
    let _ = fs::remove_dir_all(&dir);
}

/// Peak resident set size (KiB) of a running child, polled from /proc.
fn peak_rss_kb(child: &mut std::process::Child) -> u64 {
    let mut peak = 0u64;
    loop {
        if let Ok(status) = fs::read_to_string(format!("/proc/{}/status", child.id())) {
            for line in status.lines() {
                if let Some(rest) = line.strip_prefix("VmHWM:") {
                    if let Some(kb) = rest.split_whitespace().next() {
                        peak = peak.max(kb.parse().unwrap_or(0));
                    }
                }
            }
        }
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => std::thread::sleep(Duration::from_millis(2)),
            Err(_) => break,
        }
    }
    peak
}

const POINT: &str = "struct Point {\n    x: Int\n    y: Int\n}\n";

#[test]
fn basic_struct_read_and_reassign() {
    let out = run_native(
        "basic",
        &format!(
            "{}let p = Point {{ x: 10, y: 20 }}\nprint(p.x)\nprint(p.y)\np.x = 30\nprint(p.x)\nprint(p.y)\n",
            POINT
        ),
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "10\n20\n30\n20\n");
}

#[test]
fn nested_struct_field_access() {
    let out = run_native(
        "nested",
        "struct Point {\n    x: Int\n    y: Int\n}\nstruct Player {\n    name: String\n    pos: Point\n    hp: Int\n}\nlet p = Point { x: 3, y: 4 }\nlet player = Player { name: \"rintaro\", pos: p, hp: 100 }\nprint(player.name)\nprint(player.pos.x)\nprint(player.pos.y)\nprint(player.hp)\nplayer.pos.x = 9\nprint(p.x)\nprint(player.pos.x)\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "rintaro\n3\n4\n100\n9\n9\n");
}

#[test]
fn struct_string_field_aliasing() {
    // Two structs sharing one string: reassigning one struct's field must
    // not free the string the other struct's field still points to.
    let out = run_native(
        "alias",
        "struct Named {\n    name: String\n    n: Int\n}\nlet s = \"hello\"\nvar a = Named { name: s, n: 1 }\nlet b = Named { name: s, n: 2 }\na.name = \"goodbye\"\nprint(a.name)\nprint(b.name)\nprint(s)\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "goodbye\nhello\nhello\n");
}

#[test]
fn struct_copy_is_an_alias() {
    // A struct variable is a pointer to a heap block, so `let b = a`
    // aliases the same block (like an array): mutating through one name
    // is visible through the other.
    let out = run_native(
        "alias_block",
        &format!(
            "{}let a = Point {{ x: 1, y: 2 }}\nlet b = a\na.x = 99\nprint(b.x)\nprint(b.y)\n",
            POINT
        ),
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "99\n2\n");
}

#[test]
fn struct_as_action_param() {
    let out = run_native(
        "param",
        &format!(
            "{}action move(p) {{\n    p.x = p.x + 1\n    p.y = p.y + 2\n}}\nlet p = Point {{ x: 0, y: 0 }}\nmove(p)\nprint(p.x)\nprint(p.y)\nmove(Point {{ x: 10, y: 20 }})\nprint(p.x)\nprint(p.y)\n",
            POINT
        ),
    );
    assert!(out.status.success());
    // A struct is passed by reference (a heap pointer), so the action
    // mutates the caller's struct; the literal call leaves it alone.
    assert_eq!(stdout(&out), "1\n2\n1\n2\n");
}

#[test]
fn struct_field_in_expressions() {
    let out = run_native(
        "exprs",
        &format!(
            "{}let p = Point {{ x: 5, y: 7 }}\nlet q = Point {{ x: 2, y: 3 }}\nprint(p.x + q.y)\nprint(q.y + p.x)\nprint(p.x * 2 + q.x)\nprint(Point {{ x: 1, y: 2 }}.x)\nif p.x > 3 {{\n    print(1)\n}}\n",
            POINT
        ),
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "8\n8\n12\n1\n1\n");
}

#[test]
fn struct_with_float_and_bool_fields() {
    let out = run_native(
        "types",
        "struct Rect {\n    w: Float\n    h: Float\n    filled: Bool\n}\nvar r = Rect { w: 2.5, h: 4.0, filled: true }\nprint(r.w)\nprint(r.h)\nprint(r.filled)\nr.w = 3.5\nr.filled = false\nprint(r.w)\nprint(r.filled)\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "2.5\n4.0\ntrue\n3.5\nfalse\n");
}

#[test]
fn struct_reassign_in_loop() {
    let out = run_native(
        "loop_reassign",
        &format!(
            "{}var p = Point {{ x: 0, y: 0 }}\nvar i = 0\nwhile i < 1000 {{\n    p = Point {{ x: i, y: i + 1 }}\n    i = i + 1\n}}\nprint(p.x)\nprint(p.y)\n",
            POINT
        ),
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "999\n1000\n");
}

#[test]
fn struct_as_ui_state() {
    let out = run_headless(
        "ui_state",
        "struct Point {\n    x: Int\n    y: Int\n}\napp(\"Dot\") {\n    state pos = Point { x: 0, y: 0 }\n\n    Window {\n        title(\"Dot\")\n        size(480, 320)\n\n        Column {\n            Text(pos.x)\n\n            Button(\"Move\") {\n                on_click {\n                    pos.x = pos.x + 1\n                }\n            }\n        }\n    }\n}\n",
        "click Move\nclick Move\nquit\n",
    );
    assert!(out.status.success());
    assert!(
        stdout(&out).contains("2"),
        "stdout was:\n{}",
        stdout(&out)
    );
}

#[test]
fn struct_loop_allocations_stay_bounded() {
    // One million fresh structs, each discarded by reassignment. With
    // reference counting the peak RSS stays near the binary's own size.
    let bin = build(
        "leak_loop",
        &format!(
            "{}var p = Point {{ x: 0, y: 0 }}\nvar i = 0\nwhile i < 1000000 {{\n    p = Point {{ x: i, y: i }}\n    i = i + 1\n}}\nprint(p.x)\n",
            POINT
        ),
    );
    let mut child = Command::new(&bin)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn struct leak-loop binary");
    let peak = peak_rss_kb(&mut child);
    let output = child.wait_with_output().expect("wait for leak-loop binary");
    let _ = fs::remove_dir_all(bin.parent().unwrap());
    assert!(output.status.success());
    assert_eq!(stdout(&output), "999999\n");
    assert!(
        peak < 20 * 1024,
        "peak RSS was {} KiB for 1M fresh structs; memory is leaking",
        peak
    );
}

#[test]
fn rejects_undefined_struct() {
    rejects(
        "undef_struct",
        "let p = Missing { x: 1 }\nprint(p.x)\n",
    );
}

#[test]
fn rejects_missing_and_extra_fields() {
    rejects(
        "missing_field",
        &format!("{}let p = Point {{ x: 1 }}\nprint(p.x)\n", POINT),
    );
    rejects(
        "extra_field",
        &format!(
            "{}let p = Point {{ x: 1, y: 2, z: 3 }}\nprint(p.x)\n",
            POINT
        ),
    );
    rejects(
        "duplicate_field",
        &format!(
            "{}let p = Point {{ x: 1, x: 2, y: 3 }}\nprint(p.x)\n",
            POINT
        ),
    );
}

#[test]
fn rejects_wrong_field_type_and_unknown_field() {
    rejects(
        "wrong_field_type",
        &format!(
            "{}let p = Point {{ x: \"hi\", y: 2 }}\nprint(p.x)\n",
            POINT
        ),
    );
    rejects(
        "unknown_field",
        &format!("{}let p = Point {{ x: 1, y: 2 }}\nprint(p.z)\n", POINT),
    );
    rejects(
        "field_on_non_struct",
        "let n = 5\nprint(n.x)\n",
    );
}

#[test]
fn print_struct_shows_fields() {
    let out = run_native(
        "print_struct",
        "struct Point {\n    x: Int\n    y: Float\n}\nvar p = Point { x: 1, y: 2.0 }\nprint(p)\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "Point{x: 1, y: 2.0}\n");
}

#[test]
fn print_struct_with_string_and_bool_fields() {
    let out = run_native(
        "print_struct_str_bool",
        "struct Point {\n    x: Int\n    y: Float\n    label: String\n    on: Bool\n}\nvar p = Point { x: 1, y: 2.0, label: \"hi\", on: true }\nprint(p)\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "Point{x: 1, y: 2.0, label: hi, on: true}\n");
}

#[test]
fn print_nested_struct() {
    let out = run_native(
        "print_nested",
        "struct Point {\n    x: Int\n    y: Int\n}\nstruct Line {\n    a: Point\n    b: Point\n}\nvar p = Point { x: 1, y: 2 }\nvar q = Point { x: 3, y: 4 }\nvar l = Line { a: p, b: q }\nprint(l)\n",
    );
    assert!(out.status.success());
    assert_eq!(
        stdout(&out),
        "Line{a: Point{x: 1, y: 2}, b: Point{x: 3, y: 4}}\n"
    );
}

#[test]
fn print_struct_literal_directly() {
    // A struct literal printed directly is an owned temporary: print
    // borrows it, then it is released.
    let out = run_native(
        "print_literal",
        "struct Point {\n    x: Int\n    y: Float\n}\nprint(Point { x: 5, y: 6.0 })\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "Point{x: 5, y: 6.0}\n");
}

#[test]
fn struct_equality_and_inequality() {
    let out = run_native(
        "struct_eq",
        &format!(
            "{}var p = Point {{ x: 1, y: 2 }}\nvar q = Point {{ x: 1, y: 2 }}\nvar r = Point {{ x: 1, y: 3 }}\nvar s = Point {{ x: 9, y: 2 }}\nprint(p == q)\nprint(p == r)\nprint(p == s)\nprint(p != r)\nprint(p != q)\n",
            POINT
        ),
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "true\nfalse\nfalse\ntrue\nfalse\n");
}

#[test]
fn struct_equality_float_field_and_last_field() {
    let out = run_native(
        "struct_eq_float",
        "struct Point {\n    x: Int\n    y: Float\n}\nvar p = Point { x: 1, y: 2.0 }\nvar q = Point { x: 1, y: 2.0 }\nvar r = Point { x: 1, y: 3.0 }\nprint(p == q)\nprint(p == r)\nprint(p != r)\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "true\nfalse\ntrue\n");
}

#[test]
fn struct_equality_string_field_by_value() {
    // String fields compare by content, not by pointer: the second
    // struct's label is a fresh concatenation with the same text.
    let out = run_native(
        "struct_eq_str",
        "struct Tag {\n    label: String\n    n: Int\n}\nvar a = Tag { label: \"hi\", n: 1 }\nvar b = Tag { label: \"h\" + \"i\", n: 1 }\nvar c = Tag { label: \"bye\", n: 1 }\nprint(a == b)\nprint(a == c)\nprint(a != c)\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "true\nfalse\ntrue\n");
}

#[test]
fn struct_equality_nan_float_field() {
    // NaN != NaN, so a struct holding a NaN float field is not equal
    // even to itself.
    let out = run_native(
        "struct_eq_nan",
        "struct Point {\n    x: Int\n    y: Float\n}\nvar nan = 0.0 / 0.0\nvar p = Point { x: 1, y: nan }\nprint(p == p)\nprint(p != p)\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "false\ntrue\n");
}

#[test]
fn struct_equality_literal_operands() {
    // Struct literals as comparison operands are owned temporaries and
    // are released after the comparison.
    let out = run_native(
        "struct_eq_lit",
        &format!(
            "{}var p = Point {{ x: 1, y: 2 }}\nprint(Point {{ x: 1, y: 2 }} == p)\nprint(Point {{ x: 1, y: 9 }} == p)\n",
            POINT
        ),
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "true\nfalse\n");
}

#[test]
fn rejects_struct_vs_different_type_compare() {
    rejects(
        "compare_diff_struct",
        "struct Point {\n    x: Int\n    y: Int\n}\nstruct Pair {\n    x: Int\n    y: Int\n}\nvar p = Point { x: 1, y: 2 }\nvar q = Pair { x: 1, y: 2 }\nprint(p == q)\n",
    );
}

#[test]
fn rejects_duplicate_struct_and_unknown_type() {
    rejects(
        "dup_struct",
        "struct Point {\n    x: Int\n}\nstruct Point {\n    y: Int\n}\n",
    );
    rejects(
        "unknown_type",
        "struct Thing {\n    x: Missing\n}\n",
    );
}

#[test]
fn struct_field_from_literal_is_owned() {
    // A heap field loaded out of a fresh struct literal is owned by
    // the caller: the literal is released right after the load, so the
    // field is retained first.
    let out = run_native(
        "field_lit_owned",
        "struct Box {\n    label: String\n}\nprint(Box { label: \"a\" + \"b\" }.label)\nvar s = Box { label: \"a\" + \"b\" }.label\nprint(s)\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "ab\nab\n");
}
