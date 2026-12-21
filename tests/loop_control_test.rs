//! Loop control tests (v1.8.0 slice 2): `break` / `continue` in
//! `while`, `repeat` and the new `for item in items` loop (with the
//! optional `for item, i in items` index, the same shape as the UI
//! `ForEach(item, i in items)`).
//!
//! Semantics pinned here:
//! * `break`/`continue` affect the innermost loop only, and are a
//!   compile error outside a loop (including inside an action called
//!   from a loop).
//! * `for` iterates arrays only (not strings), evaluates the iterable
//!   once and retains it: `append`/rebinding inside the body do not
//!   change what is iterated, while element writes and `remove_at`
//!   act on the shared array and are visible later.
//! * The item and index are immutable `let`-like bindings scoped to
//!   the body; heap elements are retained per iteration and released
//!   when replaced, so iterating heap values does not leak.

use nexa::{analyze_source, compile_to_assembly_for_target, compile_to_binary, Target};
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn build(name: &str, source: &str) -> PathBuf {
    let dir = PathBuf::from(format!(
        "target/loop-control-tests/{}-{}-{}",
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

fn expect_stdout(name: &str, source: &str, expected: &str) {
    let out = run_native(name, source);
    assert!(
        out.status.success(),
        "{} failed: {}",
        name,
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(stdout(&out), expected, "{}", name);
}

/// The source must be rejected, with `needle` in the message or hint.
fn rejects(source: &str, needle: &str) {
    let err = analyze_source("test.nexa", source).expect_err("expected the program to be rejected");
    let text = format!("{} {:?}", err.message, err.hint);
    assert!(
        text.contains(needle),
        "expected error containing {:?}, got {}: {}",
        needle,
        err.kind,
        text
    );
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
fn for_basic_and_index() {
    expect_stdout(
        "for_basic",
        "let xs = [10, 20, 30]\nvar total = 0\nfor x in xs {\n    total = total + x\n}\nprint(total)\nfor x, i in xs {\n    print(i)\n    print(x)\n}\nfor x in [7] {\n    print(x)\n}\nvar empty = []\nappend(empty, 1)\nremove_at(empty, 0)\nfor x in empty {\n    print(x)\n}\nprint(\"done\")\n",
        "60\n0\n10\n1\n20\n2\n30\n7\ndone\n",
    );
}

#[test]
fn for_element_types() {
    // Float, Bool, String, struct, nested array and enum elements.
    expect_stdout(
        "for_types",
        "for f in [1.5, 2.5] {\n    print(f)\n}\nfor b in [true, false] {\n    print(b)\n}\nfor s in [\"a\" + \"lpha\", \"beta\"] {\n    print(s)\n}\nstruct Point {\n    x: Int\n    y: Int\n}\nfor p in [Point { x: 1, y: 2 }, Point { x: 3, y: 4 }] {\n    print(p.x + p.y)\n}\nfor row in [[1, 2], [3]] {\n    for v in row {\n        print(v)\n    }\n}\nenum Screen {\n    List\n    Detail\n}\nfor screen in [Screen.List, Screen.Detail] {\n    print(screen)\n}\n",
        "1.5\n2.5\ntrue\nfalse\nalpha\nbeta\n3\n7\n1\n2\n3\nScreen.List\nScreen.Detail\n",
    );
}

#[test]
fn break_continue_in_each_loop() {
    expect_stdout(
        "break_continue",
        // while: continue skips, break leaves.
        "var i = 0\nvar seen = 0\nwhile i < 10 {\n    i = i + 1\n    if i == 3 {\n        continue\n    }\n    if i == 6 {\n        break\n    }\n    seen = seen + i\n}\nprint(seen)\nprint(i)\n\
         var n = 0\nwhile true {\n    n = n + 1\n    if n >= 3 {\n        break\n    }\n}\nprint(n)\n\
         var reps = 0\nrepeat 10 {\n    reps = reps + 1\n    if reps < 3 {\n        continue\n    }\n    break\n}\nprint(reps)\n\
         var hits = 0\nrepeat 5 {\n    hits = hits + 1\n    continue\n    hits = hits + 100\n}\nprint(hits)\n\
         for x in [1, 2, 3, 4, 5] {\n    if x == 2 {\n        continue\n    }\n    if x == 4 {\n        break\n    }\n    print(x)\n}\n",
        "12\n6\n3\n3\n5\n1\n3\n",
    );
}

#[test]
fn nested_loops_break_innermost_only() {
    expect_stdout(
        "nested",
        "for a in [1, 2, 3] {\n    for b in [10, 20, 30] {\n        if b == 20 {\n            break\n        }\n        print(a * 100 + b)\n    }\n}\nvar outer = 0\nwhile outer < 3 {\n    outer = outer + 1\n    var inner = 0\n    while true {\n        inner = inner + 1\n        if inner == 2 {\n            break\n        }\n    }\n    print(outer * 10 + inner)\n}\nfor a in [1, 2] {\n    repeat 3 {\n        print(a)\n        continue\n    }\n    print(a * 10)\n}\n",
        "110\n210\n310\n12\n22\n32\n1\n1\n1\n10\n2\n2\n2\n20\n",
    );
}

#[test]
fn break_inside_match_and_return_inside_for() {
    expect_stdout(
        "match_return",
        "enum Screen {\n    List\n    Detail\n}\nfor screen in [Screen.List, Screen.Detail, Screen.List] {\n    match screen {\n        List { print(\"list\") }\n        Detail { break }\n    }\n    print(\"after\")\n}\naction first_over(xs, limit) {\n    for x in xs {\n        if x > limit {\n            return x\n        }\n    }\n    return 0 - 1\n}\nprint(first_over([1, 5, 9], 4))\nprint(first_over([1, 2], 4))\n",
        "list\nafter\n5\n-1\n",
    );
}

#[test]
fn for_in_action_infers_array_parameter() {
    // The parameter type is inferred from the iteration alone, and
    // the item type flows into the body and the return.
    expect_stdout(
        "action_param",
        "action sum(xs) {\n    var total = 0\n    for x in xs {\n        total = total + x\n    }\n    return total\n}\nprint(sum([1, 2, 3]))\naction shout_all(words) {\n    for w, i in words {\n        print(i)\n        print(w + \"!\")\n    }\n}\nshout_all([\"a\", \"b\"])\n",
        "6\n0\na!\n1\nb!\n",
    );
}

#[test]
fn iterable_evaluated_once_and_append_does_not_extend() {
    // The iterable expression runs once; appending to (or rebinding)
    // the array variable inside the body does not change the
    // iteration, because the loop retains the array and append is
    // copy-on-write on a shared array.
    expect_stdout(
        "snapshot",
        "action make() {\n    print(\"make\")\n    return [1, 2, 3]\n}\nfor x in make() {\n    print(x)\n}\nvar xs = [1, 2, 3]\nfor x in xs {\n    append(xs, 99)\n    print(x)\n}\nprint(len(xs))\nprint(xs[3])\nvar ys = [1, 2]\nfor y in ys {\n    ys = [9, 9, 9]\n    print(y)\n}\nprint(len(ys))\n",
        "make\n1\n2\n3\n1\n2\n3\n6\n99\n1\n2\n3\n",
    );
}

#[test]
fn element_writes_and_remove_at_are_live() {
    // Element writes act on the shared array, so later iterations
    // see them. remove_at also acts in place: the length is re-read
    // each iteration, so shrinking ends the loop cleanly.
    expect_stdout(
        "live",
        "var xs = [1, 2, 3]\nfor x, i in xs {\n    if i == 0 {\n        xs[2] = 30\n    }\n    print(x)\n}\nvar ys = [1, 2, 3]\nfor y in ys {\n    print(y)\n    remove_at(ys, 0)\n}\nprint(len(ys))\n",
        "1\n2\n30\n1\n3\n1\n",
    );
}

#[test]
fn empty_array_element_type_pinned_later() {
    // A still-empty array can be iterated; a later append pins the
    // element type, and the loop simply runs zero times.
    expect_stdout(
        "empty_pinned",
        "var xs = []\nfor x in xs {\n    print(x)\n}\nappend(xs, 42)\nfor x in xs {\n    print(x)\n}\n",
        "42\n",
    );
}

#[test]
fn heap_elements_retained_per_iteration_no_leak() {
    // Fresh heap strings in the array: each iteration retains the
    // element into the item slot and releases the previous one.
    // 200k iterations over the array must keep peak RSS bounded,
    // and the values must survive break/continue paths intact.
    let source = "var xs = [\"chunk-\" + \"0123456789\", \"other-\" + \"0123456789\"]\nvar total = 0\nvar round = 0\nwhile round < 100000 {\n    round = round + 1\n    for s in xs {\n        total = total + len(s)\n    }\n}\nprint(total)\nfor s in xs {\n    print(s)\n    break\n}\nprint(xs[1])\n";
    let bin = build("heap_rss", source);
    let mut child = Command::new(&bin)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("execute binary");
    let peak = peak_rss_kb(&mut child);
    let out = child.wait_with_output().expect("wait for binary");
    let _ = fs::remove_dir_all(bin.parent().unwrap());
    assert!(out.status.success());
    assert_eq!(
        stdout(&out),
        "3200000\nchunk-0123456789\nother-0123456789\n"
    );
    if peak > 0 {
        assert!(
            peak < 20 * 1024,
            "peak RSS was {} KiB iterating heap elements; memory is leaking",
            peak
        );
    }
}

#[test]
fn loop_control_errors() {
    rejects("break\n", "break outside of a loop");
    rejects("continue\n", "continue outside of a loop");
    rejects("if true {\n    break\n}\n", "break outside of a loop");
    // A loop cannot be broken from inside an action it calls.
    rejects(
        "action stop() {\n    break\n}\nwhile true {\n    stop()\n}\n",
        "break outside of a loop",
    );
    rejects("for x in 42 {\n    print(x)\n}\n", "for expects an array");
    rejects(
        "for c in \"abc\" {\n    print(c)\n}\n",
        "for cannot iterate over a String",
    );
    rejects("for x in true {\n    print(x)\n}\n", "for expects an array");
    // Item and index are immutable, like `let`.
    rejects(
        "for x in [1, 2] {\n    x = 9\n}\n",
        "Cannot assign to immutable variable 'x'",
    );
    rejects(
        "for x, i in [1, 2] {\n    i = 9\n}\n",
        "Cannot assign to immutable variable 'i'",
    );
    // No shadowing, like every other NEXA binding.
    rejects(
        "var x = 0\nfor x in [1] {\n    print(x)\n}\n",
        "already declared",
    );
    rejects("for x, x in [1] {\n    print(x)\n}\n", "already declared");
    // The item does not outlive the loop.
    rejects(
        "for x in [1] {\n    print(x)\n}\nprint(x)\n",
        "Undefined variable 'x'",
    );
    // Missing `in` is a syntax error naming the expected shape.
    rejects("for x [1] {\n    print(x)\n}\n", "Expected 'in'");
}

#[test]
fn all_targets_emit_for_loop() {
    // Assembly-level check for every backend: the for loop labels
    // and a jump to the continue label are present. Real execution
    // is x86_64 Linux (the tests above); the other backends are
    // covered by their QEMU/Wine/assemble suites in CI.
    let source = "for x, i in [1, 2, 3] {\n    if x == 2 {\n        continue\n    }\n    print(x + i)\n}\nvar n = 0\nwhile true {\n    n = n + 1\n    break\n}\nprint(n)\n";
    for target in [
        Target::X86_64,
        Target::Aarch64,
        Target::Win64,
        Target::Macos,
        Target::MacosArm,
    ] {
        let asm = compile_to_assembly_for_target("test.nexa", source, target)
            .unwrap_or_else(|e| panic!("assembly failed for {:?}: {}", target, e));
        assert!(
            asm.contains("for_start"),
            "{:?} asm has no for loop",
            target
        );
        assert!(asm.contains("for_next"), "{:?} asm has no for next", target);
        assert!(asm.contains("for_end"), "{:?} asm has no for end", target);
        assert!(
            asm.contains("while_end"),
            "{:?} asm has no while loop",
            target
        );
    }
}

#[test]
fn for_and_break_in_ui_handler() {
    // A handler body is a function boundary: loops work inside it,
    // and the item/index slots are released like other locals.
    let out = run_headless(
        "ui_handler",
        "app(\"Loop\") {\n    state total = 0\n    state scores = [10, 20, 30, 40]\n    Window {\n        Text(total)\n        Button(\"Sum\") {\n            on_click {\n                var sum = 0\n                for s in scores {\n                    if s == 30 {\n                        continue\n                    }\n                    if s == 40 {\n                        break\n                    }\n                    sum = sum + s\n                }\n                total = sum\n            }\n        }\n    }\n}\n",
        "click Sum\nquit\n",
    );
    assert!(
        out.status.success(),
        "UI handler failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout(&out).contains("30"),
        "expected total 30 in headless output:\n{}",
        stdout(&out)
    );
}

#[test]
fn return_heap_item_and_recursion() {
    // Returning the item retains it past the loop's exit releases;
    // a recursive action re-enters its for loop per call.
    expect_stdout(
        "return_item",
        "action first(words) {\n    for w in words {\n        return w\n    }\n    return \"none\"\n}\nprint(first([\"a\" + \"lpha\", \"beta\"]))\nprint(first([]))\naction depth_sum(n) {\n    var total = 0\n    for v in [n] {\n        total = total + v\n    }\n    if n > 0 {\n        total = total + depth_sum(n - 1)\n    }\n    return total\n}\nprint(depth_sum(4))\n",
        "alpha\nnone\n10\n",
    );
}

#[test]
fn dead_loops_and_break_after_heap_local() {
    expect_stdout(
        "dead_loops",
        "while false {\n    break\n}\nif false {\n    for s in [\"x\" + \"y\"] {\n        print(s)\n    }\n}\nvar i = 0\nwhile i < 3 {\n    i = i + 1\n    var s = \"chunk-\" + \"0123\"\n    if i == 2 {\n        break\n    }\n    print(s)\n}\nprint(i)\n",
        "chunk-0123\n2\n",
    );
}

#[test]
fn lint_tracks_loop_item() {
    let warnings = nexa::lint_source("test.nexa", "for x in [1, 2] {\n    print(1)\n}\n").unwrap();
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0].kind, "unused variable");
    assert!(warnings[0].message.contains("'x'"));
    assert!(
        nexa::lint_source("test.nexa", "for x, i in [1, 2] {\n    print(x + i)\n}\n")
            .unwrap()
            .is_empty()
    );
}
