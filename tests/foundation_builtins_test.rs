//! Foundation builtins (v1.8.0 slice 1): substring, char_at,
//! to_string (Int/Float/Bool), parse_int, parse_float.
//!
//! Pinned semantics: substring(s, start, length) and char_at(s, i)
//! index bytes like len(s) and clamp instead of trapping (out of
//! range reads as ""); to_string renders exactly like print;
//! parse_int/parse_float require the whole trimmed text to be one
//! number and read anything else as 0 / 0.0 (like json_get_*), with
//! Int overflow clamping to the Int range.

use nexa::{analyze_source, compile_to_assembly_for_target, compile_to_binary, Target};
use std::fs;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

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

fn build(name: &str, source: &str) -> PathBuf {
    let dir = PathBuf::from(format!(
        "target/foundation-builtins-tests/{}-{}-{}",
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
    let output = Command::new(fs::canonicalize(&bin).unwrap())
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

/// Peak resident set size (KiB) of a running child, polled from /proc
/// (same approach as tests/memory_test.rs).
fn peak_rss_kb(child: &mut Child) -> u64 {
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
            Ok(None) => std::thread::sleep(Duration::from_millis(1)),
            Err(_) => break,
        }
    }
    peak
}

#[test]
fn substring_and_char_at() {
    let out = run_native(
        "substring",
        r#"
print(substring("hello", 1, 3))
print(substring("hello", 0, 5))
print(substring("hello", 3, 99))
print(substring("hello", 5, 1) == "")
print(substring("hello", 99, 3) == "")
print(substring("hello", -2, 3))
print(substring("hello", 1, 0) == "")
print(substring("hello", 1, -3) == "")
print(substring("", 0, 3) == "")
print(char_at("hello", 0))
print(char_at("hello", 4))
print(char_at("hello", 5) == "")
print(char_at("hello", -1) == "")
print(char_at("", 0) == "")
print(len(char_at("hello", 2)))
"#,
    );
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        stdout(&out),
        "ell\nhello\nlo\ntrue\ntrue\nhel\ntrue\ntrue\ntrue\nh\no\ntrue\ntrue\ntrue\n1\n"
    );
}

#[test]
fn string_indices_are_bytes() {
    // len(s) counts bytes, so substring/char_at do too: a 3-byte
    // character is three positions, and a slice can split it. This
    // pins the documented limit until a unicode-aware API exists.
    let out = run_native(
        "bytes",
        r#"
print(len("あいう"))
print(len(substring("あいう", 0, 3)))
print(substring("あいう", 0, 9) == "あいう")
print(len(char_at("あ", 0)))
print(len(char_at("あ", 2)))
print(char_at("あ", 3) == "")
"#,
    );
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(stdout(&out), "9\n3\ntrue\n1\n1\ntrue\n");
}

#[test]
fn to_string_matches_print() {
    let out = run_native(
        "to_string",
        r#"
print(to_string(42))
print(to_string(-7))
print(to_string(0))
print(to_string(9223372036854775807))
print(to_string(4.0))
print(to_string(9.5))
print(to_string(0.1))
print(to_string(1000000.0))
print(to_string(true))
print(to_string(false))
print("n=" + to_string(42))
print(len(to_string(12345)))
print(to_string(42) == "42")
var flag = true
print(to_string(flag))
var ratio = 2.5
print(to_string(ratio))
"#,
    );
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    // 0.1 renders with %.17g, exactly as print(0.1) does.
    assert_eq!(
        stdout(&out),
        "42\n-7\n0\n9223372036854775807\n4.0\n9.5\n0.10000000000000001\n1000000.0\ntrue\nfalse\nn=42\n5\ntrue\ntrue\n2.5\n"
    );
}

#[test]
fn parse_int_semantics() {
    let out = run_native(
        "parse_int",
        r#"
print(parse_int("42"))
print(parse_int("  -13 "))
print(parse_int("+7"))
print(parse_int("007"))
print(parse_int("0"))
print(parse_int("-0"))
print(parse_int(""))
print(parse_int("   "))
print(parse_int("abc"))
print(parse_int("42abc"))
print(parse_int("4 2"))
print(parse_int("3.0"))
print(parse_int("1e3"))
print(parse_int("-"))
print(parse_int("--5"))
print(parse_int("9223372036854775807"))
print(parse_int("-9223372036854775808"))
print(parse_int("99999999999999999999"))
print(parse_int("-99999999999999999999"))
"#,
    );
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        stdout(&out),
        "42\n-13\n7\n7\n0\n0\n0\n0\n0\n0\n0\n0\n0\n0\n0\n9223372036854775807\n-9223372036854775808\n9223372036854775807\n-9223372036854775808\n"
    );
}

#[test]
fn parse_float_semantics() {
    let out = run_native(
        "parse_float",
        r#"
print(parse_float("9.5"))
print(parse_float(" 3 "))
print(parse_float("-0.5"))
print(parse_float("+2.5"))
print(parse_float(".5"))
print(parse_float("3."))
print(parse_float("1e3"))
print(parse_float("1.5E-2"))
print(parse_float(""))
print(parse_float("abc"))
print(parse_float("1.5x"))
print(parse_float("."))
print(parse_float("1e"))
print(parse_float("inf"))
print(parse_float("nan"))
print(parse_float("1e999"))
print(parse_float("1e-999"))
"#,
    );
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        stdout(&out),
        "9.5\n3.0\n-0.5\n2.5\n0.5\n3.0\n1000.0\n0.014999999999999999\n0.0\n0.0\n0.0\n0.0\n0.0\n0.0\n0.0\ninf\n0.0\n"
    );
}

#[test]
fn builtins_compose_and_round_trip() {
    let out = run_native(
        "compose",
        r#"
print(parse_int(to_string(-123)))
print(parse_float(to_string(9.5)))
print(parse_int(substring("xx42yy", 2, 2)))
print(substring("ab" + "cd", 1, 2))
var parts = [to_string(1), char_at("xy", 1), substring("hello", 0, 2)]
print(parts[0] + parts[1] + parts[2])
var total = 0
var i = 0
while i < len("hello") {
    if char_at("hello", i) == "l" {
        total = total + 1
    }
    i = i + 1
}
print(total)
"#,
    );
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(stdout(&out), "-123\n9.5\n42\nbc\n1yhe\n2\n");
}

#[test]
fn builtins_compose_in_actions() {
    // Return-type and parameter inference for the new builtins inside
    // actions (wrapper actions get signatures from the builtins).
    let out = run_native(
        "actions",
        r#"
action head(s) {
    return substring(s, 0, 3)
}
action show(n) {
    return to_string(n)
}
action amount(text) {
    return parse_int(text) + 1
}
action ratio(text) {
    return parse_float(text)
}
action first(s) {
    return char_at(s, 0)
}
print(head("hello"))
print(show(42))
print(amount("41"))
print(ratio("0.25"))
print(first("nexa"))
"#,
    );
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(stdout(&out), "hel\n42\n42\n0.25\nn\n");
}

#[test]
fn rejects_misuse() {
    rejects("print(substring(1, 0, 1))");
    rejects("print(substring(\"a\", 0))");
    rejects("print(substring(\"a\", 0, \"b\"))");
    rejects("print(char_at(\"a\", \"b\"))");
    rejects("print(char_at(\"a\"))");
    rejects("print(to_string(\"x\"))");
    rejects("print(to_string([1]))");
    rejects("print(to_string())");
    rejects("print(to_string(1, 2))");
    rejects("print(parse_int(42))");
    rejects("print(parse_float(1.5))");
    rejects("action parse_int(x) {\n    return 1\n}\nprint(parse_int(\"1\"))");
    rejects("action to_string(x) {\n    return \"x\"\n}\nprint(to_string(1))");
}

#[test]
fn fresh_strings_do_not_leak_in_a_loop() {
    // substring/char_at/to_string return fresh owned strings: a loop
    // that replaces one every iteration must keep peak RSS bounded
    // (the previous value is released on reassignment).
    let bin = build(
        "leak_loop",
        "var s = \"\"\nvar i = 0\nwhile i < 200000 {\n    s = substring(\"hello world\", 0, 5) + to_string(i) + char_at(\"abc\", 1)\n    i = i + 1\n}\nprint(s)\n",
    );
    let mut child = Command::new(&bin)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn leak-loop binary");
    let peak = peak_rss_kb(&mut child);
    let output = child.wait_with_output().expect("wait for leak-loop binary");
    let _ = fs::remove_dir_all(bin.parent().unwrap());
    assert!(output.status.success());
    assert_eq!(stdout(&output), "hello199999b\n");
    assert!(
        peak < 20 * 1024,
        "peak RSS was {} KiB for 200k fresh strings; memory is leaking",
        peak
    );
}

#[test]
fn all_targets_emit_runtime_calls() {
    // Assembly generation for every backend (runtime execution is
    // verified on x86_64 Linux above; the C runtime is shared).
    // to_string dispatches per argument type, so all three helpers
    // must appear.
    let source = r#"
print(substring("hello", 1, 3))
print(char_at("hello", 1))
print(to_string(42))
print(to_string(4.5))
print(to_string(true))
print(parse_int("42"))
print(parse_float("4.5"))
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
            "__nexa_substring",
            "__nexa_char_at",
            "__nexa_to_string_int",
            "__nexa_to_string_float",
            "__nexa_to_string_bool",
            "__nexa_parse_int",
            "__nexa_parse_float",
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
