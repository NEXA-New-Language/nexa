//! Memory freeing tests: reference counting on the string header.
//! Correctness first (no use-after-free, no double-free), then a real
//! leak check: a loop that builds a fresh string every iteration must
//! keep its peak RSS bounded.

use nexa::compile_to_binary;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn build(name: &str, source: &str) -> PathBuf {
    let dir = PathBuf::from(format!(
        "target/memory-tests/{}-{}-{}",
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

/// Peak resident set size (KiB) of a running child, polled from /proc.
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
            Ok(None) => std::thread::sleep(Duration::from_millis(2)),
            Err(_) => break,
        }
    }
    peak
}

#[test]
fn reassign_in_loop_keeps_last_value() {
    let out = run_native(
        "reassign_loop",
        "var s = \"\"\nvar i = 0\nwhile i < 1000 {\n    s = \"chunk-\" + \"0123456789\"\n    i = i + 1\n}\nprint(s)\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "chunk-0123456789\n");
}

#[test]
fn alias_survives_reassign() {
    let out = run_native(
        "alias",
        "var a = \"hello\"\nlet b = a\na = \"goodbye\"\nprint(a)\nprint(b)\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "goodbye\nhello\n");
}

#[test]
fn action_arg_survives_append() {
    // The callee appends to its own parameter copy; the caller's string
    // must be unchanged afterwards (the shared buffer is not appended
    // to in place, and the callee's exit release must not free it).
    let out = run_native(
        "arg_append",
        "action shout(s) {\n    print(s)\n    s = s + \"!\"\n    print(s)\n}\nvar a = \"hello\"\nshout(a)\nprint(a)\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "hello\nhello!\nhello\n");
}

#[test]
fn action_arg_fresh_concat() {
    let out = run_native(
        "arg_concat",
        "action take(s) {\n    let t = s\n    print(t)\n}\ntake(\"item-\" + \"42\")\nprint(\"done\")\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "item-42\ndone\n");
}

#[test]
fn self_append_in_loop() {
    let out = run_native(
        "self_append",
        "var s = \"x\"\nrepeat 5 {\n    s = s + \"y\"\n}\nprint(s)\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "xyyyyy\n");
}

#[test]
fn concat_temps_in_loop() {
    // A concatenation used only for a comparison and a print is a
    // temporary: it must be released after use, not leak per iteration.
    let out = run_native(
        "concat_temps",
        "var hits = 0\nvar i = 0\nwhile i < 1000 {\n    if \"a\" + \"b\" == \"ab\" {\n        hits = hits + 1\n    }\n    i = i + 1\n}\nprint(hits)\nprint(\"n=\" + \"1000\")\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "1000\nn=1000\n");
}

#[test]
fn ui_state_string_reassign() {
    let out = run_headless(
        "ui_state_str",
        "app(\"Greeter\") {\n    state name = \"world\"\n\n    Window {\n        title(\"Greeter\")\n        size(480, 320)\n\n        Column {\n            Text(name)\n\n            Button(\"Set\") {\n                on_click {\n                    name = \"nexa\"\n                }\n            }\n        }\n    }\n}\n",
        "click Set\nquit\n",
    );
    assert!(out.status.success());
    assert!(
        stdout(&out).contains("nexa"),
        "stdout was:\n{}",
        stdout(&out)
    );
}

#[test]
fn loop_allocations_stay_bounded() {
    // One million fresh strings, each discarded by reassignment. With
    // reference counting the peak RSS stays near the binary's own size;
    // without freeing it would grow by ~50 MB.
    let bin = build(
        "leak_loop",
        "var s = \"\"\nvar i = 0\nwhile i < 1000000 {\n    s = \"chunk-\" + \"0123456789\"\n    i = i + 1\n}\nprint(\"done\")\n",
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
    assert_eq!(stdout(&output), "done\n");
    assert!(
        peak < 20 * 1024,
        "peak RSS was {} KiB for 1M fresh strings; memory is leaking",
        peak
    );
}
