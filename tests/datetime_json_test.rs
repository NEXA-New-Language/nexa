//! datetime / JSON builtins: now, today, format_datetime, json_escape,
//! json_has, json_get_string/int/float/bool.
//! today/format_datetime render in local time, so native runs pin TZ
//! to JST (POSIX form, no tzdata needed): epoch 0 is 09:00 there.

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

fn run_native(name: &str, source: &str) -> Output {
    let dir = PathBuf::from(format!(
        "target/datetime-json-tests/{}-{}-{}",
        name,
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("program");
    compile_to_binary(&format!("{}.nexa", name), source, bin.to_str().unwrap())
        .unwrap_or_else(|e| panic!("compilation failed for {}:\n{}", name, e));
    let output = Command::new(fs::canonicalize(&bin).unwrap())
        .current_dir(&dir)
        .env("TZ", "JST-9")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("execute binary");
    let _ = fs::remove_dir_all(&dir);
    output
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).to_string()
}

#[test]
fn datetime_basics() {
    let out = run_native(
        "datetime",
        r#"
print(format_datetime(0))
print(len(today()))
print(len(split(today(), "-")))
print(now() > 1700000000)
print(format_datetime(now()) == "")
"#,
    );
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(stdout(&out), "1970-01-01 09:00:00\n10\n3\ntrue\nfalse\n");
}

#[test]
fn json_extraction() {
    let out = run_native(
        "json",
        r#"
var text = "{\"name\":\"rintaro\",\"age\":20,\"score\":9.5,\"admin\":true,\"off\":false,\"nested\":{\"age\":99},\"tags\":[\"a\",\"b\"]}"
print(json_get_string(text, "name"))
print(json_get_int(text, "age"))
print(json_get_float(text, "score"))
print(json_get_float(text, "age"))
print(json_get_bool(text, "admin"))
print(json_get_bool(text, "off"))
print(json_has(text, "off"))
print(json_has(text, "nested"))
print(json_get_string(text, "age") == "")
print(json_get_int(text, "name"))
print(json_get_int(text, "missing"))
print(json_has(text, "missing"))
"#,
    );
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        stdout(&out),
        "rintaro\n20\n9.5\n20.0\ntrue\nfalse\ntrue\ntrue\ntrue\n0\n0\nfalse\n"
    );
}

#[test]
fn json_escapes_and_tricky_strings() {
    let out = run_native(
        "json_escape",
        r#"
var text = "{\"msg\":\"a } brace and \\\"quote\\\"\",\"uni\":\"\\u3053\\u3093\",\"neg\":-42}"
print(json_get_string(text, "msg"))
print(json_get_string(text, "uni"))
print(json_get_int(text, "neg"))
var built = "{\"name\":\"" + json_escape("a\"b\nc") + "\",\"n\":7}"
print(json_get_string(built, "name") == "a\"b\nc")
print(json_get_int(built, "n"))
print(json_get_string("not json", "name") == "")
print(json_get_int("{\"a\":}", "a"))
print(json_has("{\"a\":}", "a"))
"#,
    );
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        stdout(&out),
        "a } brace and \"quote\"\n\u{3053}\u{3093}\n-42\ntrue\n7\ntrue\n0\nfalse\n"
    );
}

#[test]
fn builtins_compose_in_actions() {
    // Return-type inference for the new builtins inside actions.
    let out = run_native(
        "actions",
        r#"
action age_of(text) {
    return json_get_int(text, "age")
}
action stamp() {
    return format_datetime(0)
}
print(age_of("{\"age\":33}"))
print(stamp())
"#,
    );
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(stdout(&out), "33\n1970-01-01 09:00:00\n");
}

#[test]
fn rejects_misuse() {
    rejects("print(now(1))");
    rejects("print(format_datetime(\"now\"))");
    rejects("print(json_get_int(\"{}\"))");
    rejects("print(json_get_string(1, \"a\"))");
    rejects("action now() {\n    return 1\n}\nprint(now())");
}

#[test]
fn all_targets_emit_runtime_calls() {
    // Assembly generation for every backend (runtime execution is
    // verified on x86_64 Linux above; the C runtime is shared).
    let source = r#"
print(format_datetime(now()))
print(json_get_float("{\"score\":1.5}", "score"))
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
        assert!(asm.contains("__nexa_now"), "{:?} missing now call", target);
        assert!(
            asm.contains("__nexa_format_datetime"),
            "{:?} missing format_datetime call",
            target
        );
        assert!(
            asm.contains("__nexa_json_get_float"),
            "{:?} missing json_get_float call",
            target
        );
    }
}
