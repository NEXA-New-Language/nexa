//! UI 1.6 slice 2: save_text / load_text / split builtins.
//! Native runs execute in a fresh temp directory so relative paths
//! land there; the missing-file case is the first-launch path.

use nexa::{analyze_source, compile_to_binary};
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

fn run_native(name: &str, source: &str) -> (Output, PathBuf) {
    let dir = PathBuf::from(format!(
        "target/file-tests/{}-{}-{}",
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
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("execute binary");
    (output, dir)
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).to_string()
}

#[test]
fn save_load_split_round_trip() {
    let (out, dir) = run_native(
        "round_trip",
        r#"
save_text("todos.txt", "1|Buy milk\n0|Write code\n")
let text = load_text("todos.txt")
let lines = split(text, "\n")
print(len(lines))
let first = split(lines[0], "|")
print(first[0])
print(first[1])
let second = split(lines[1], "|")
print(second[0] == "0")
print(second[1])
"#,
    );
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    // Trailing newline yields a final empty piece: 3 lines.
    assert_eq!(stdout(&out), "3\n1\nBuy milk\ntrue\nWrite code\n");
    assert_eq!(
        fs::read_to_string(dir.join("todos.txt")).unwrap(),
        "1|Buy milk\n0|Write code\n"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn load_missing_file_is_empty() {
    let (out, dir) = run_native(
        "missing",
        r#"
print(load_text("nope.txt") == "")
print(len(split(load_text("nope.txt"), "\n")))
"#,
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "true\n0\n");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn save_overwrites_and_split_edges() {
    let (out, dir) = run_native(
        "overwrite",
        r#"
save_text("data.txt", "old contents that are longer")
save_text("data.txt", "a,b,")
print(load_text("data.txt"))
print(len(split(load_text("data.txt"), ",")))
print(len(split("abc", "")))
print(split("abc", "")[0])
print(len(split("", ",")))
"#,
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "a,b,\n3\n1\nabc\n0\n");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn builtins_compose_in_actions() {
    // Return-type inference for len/load_text/split inside actions.
    let (out, dir) = run_native(
        "actions",
        r#"
action count_parts(s) {
    return len(split(s, "|"))
}
action first_line(path) {
    return split(load_text(path), "\n")[0]
}
save_text("x.txt", "hello\nworld")
print(count_parts("a|b|c"))
print(first_line("x.txt"))
"#,
    );
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(stdout(&out), "3\nhello\n");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rejects_file_builtin_misuse() {
    rejects("save_text(\"x.txt\")\n");
    rejects("save_text(\"x.txt\", \"y\", \"z\")\n");
    rejects("save_text(1, \"y\")\n");
    rejects("save_text(\"x.txt\", 1)\n");
    rejects("let x = load_text()\n");
    rejects("let x = load_text(1)\n");
    rejects("let x = split(\"a\")\n");
    rejects("let x = split(1, \",\")\n");
    rejects("let x = split(\"a\", 1)\n");
    rejects("let x = save_text(\"x.txt\", \"y\")\n");
    rejects("action split(a, b) { return a }\nprint(1)\n");
}

#[test]
fn all_backends_emit_file_builtin_calls() {
    // Language-level builtins: every backend emits the calls, with the
    // Mach-O leading underscore on both macOS targets (Intel Mac UI
    // panics by design, but non-UI file code must still work there).
    let source = r#"
save_text("x.txt", "a|b")
let parts = split(load_text("x.txt"), "|")
print(parts[0])
"#;
    for (target, prefix) in [
        (nexa::Target::X86_64, ""),
        (nexa::Target::Aarch64, ""),
        (nexa::Target::Win64, ""),
        (nexa::Target::Macos, "_"),
        (nexa::Target::MacosArm, "_"),
    ] {
        let asm = nexa::compile_to_assembly_for_target("test.nexa", source, target)
            .expect("compiles for target");
        for name in ["__nexa_save_text", "__nexa_load_text", "__nexa_split"] {
            assert!(
                asm.contains(&format!("{}{}", prefix, name)),
                "{:?} asm missing {}{}:\n{}",
                target,
                prefix,
                name,
                asm
            );
        }
    }
}
