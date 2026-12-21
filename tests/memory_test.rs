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

#[test]
fn array_alias_survives_reassign() {
    // `let b = a` aliases the array: reassigning `a` must not free the
    // array `b` still points at.
    let out = run_native(
        "array_alias",
        "var a = [1, 2, 3]\nlet b = a\na = [9, 9]\nprint(a[0])\nprint(b[0])\nprint(b[1])\nprint(b[2])\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "9\n1\n2\n3\n");
}

#[test]
fn array_action_arg_survives() {
    // The callee releases its parameter at exit; the caller's array
    // must stay alive (the call site retained it).
    let out = run_native(
        "array_arg",
        "action show(arr) {\n    print(arr[0])\n    print(len(arr))\n}\nvar a = [7, 8]\nshow(a)\nprint(a[0])\nprint(a[1])\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "7\n2\n7\n8\n");
}

#[test]
fn array_return_from_action() {
    // A fresh array returned from an action is transferred to the
    // caller, which owns it.
    let out = run_native(
        "array_return",
        "action make(n) {\n    return [n, n + 1]\n}\nvar a = make(5)\nprint(a[0])\nprint(a[1])\nprint(len(a))\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "5\n6\n2\n");
}

#[test]
fn array_return_borrowed() {
    // Returning a borrowed array (a parameter) retains it, so the
    // caller's reference survives the callee's exit release.
    let out = run_native(
        "array_return_borrowed",
        "action ident(arr) {\n    return arr\n}\nvar a = [3, 4]\nvar b = ident(a)\nprint(b[0])\nprint(a[0])\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "3\n3\n");
}

#[test]
fn array_literal_index_and_len() {
    // An array literal used only as an index/len base is a temporary:
    // it must be released after use, not leak per evaluation.
    let out = run_native(
        "array_lit_temp",
        "print([10, 20][1])\nprint(len([5, 6, 7, 8]))\nprint([1, 2][0])\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "20\n4\n1\n");
}

#[test]
fn array_of_strings_aliasing() {
    // String elements are owned by the array (retained at literal
    // build); replacing an element releases the old string, and the
    // alias sees the new value.
    let out = run_native(
        "array_str",
        "var s = [\"hello\", \"world\"]\nlet t = s\ns[0] = \"bye\"\nprint(s[0])\nprint(t[0])\nprint(t[1])\nprint(len(s))\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "bye\nbye\nworld\n2\n");
}

#[test]
fn array_of_strings_freed_with_array() {
    // Heap elements are released when the array is freed: a loop that
    // builds string arrays and discards them must not leak the strings.
    let out = run_native(
        "array_str_loop",
        "var a = [\"x\"]\nvar i = 0\nwhile i < 1000 {\n    a = [\"chunk-\" + \"0123456789\"]\n    i = i + 1\n}\nprint(a[0])\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "chunk-0123456789\n");
}

#[test]
fn array_of_arrays() {
    // Nested arrays: the outer array's release frees the inner ones.
    let out = run_native(
        "array_nested",
        "var m = [[1, 2], [3, 4]]\nprint(m[0][1])\nprint(m[1][0])\nprint(len(m))\nprint(len(m[0]))\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "2\n3\n2\n2\n");
}

#[test]
fn array_element_self_assign() {
    // `a[i] = a[i]` retains before releasing, so the element survives.
    let out = run_native(
        "array_self_elem",
        "var a = [\"keep\", \"other\"]\na[0] = a[0]\nprint(a[0])\nprint(a[1])\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "keep\nother\n");
}

#[test]
fn array_loop_allocations_stay_bounded() {
    // One million fresh arrays, each discarded by reassignment. With
    // reference counting the peak RSS stays near the binary's own size;
    // without freeing it would grow by ~50 MB.
    let bin = build(
        "array_leak_loop",
        "var a = [0]\nvar i = 0\nwhile i < 1000000 {\n    a = [i, i + 1, i + 2, i + 3]\n    i = i + 1\n}\nprint(\"done\")\n",
    );
    let mut child = Command::new(&bin)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn array leak-loop binary");
    let peak = peak_rss_kb(&mut child);
    let output = child.wait_with_output().expect("wait for array leak-loop binary");
    let _ = fs::remove_dir_all(bin.parent().unwrap());
    assert!(output.status.success());
    assert_eq!(stdout(&output), "done\n");
    assert!(
        peak < 20 * 1024,
        "peak RSS was {} KiB for 1M fresh arrays; memory is leaking",
        peak
    );
}

#[test]
fn array_literal_element_is_owned() {
    // A heap element loaded out of a fresh array literal is owned by
    // the caller: the literal is released right after the load, so the
    // element is retained first (otherwise the release would free the
    // value being used).
    let out = run_native(
        "array_lit_elem_owned",
        "print([\"a\" + \"b\", \"c\"][0])\nvar s = [\"a\" + \"b\", \"c\"][0]\nprint(s)\nvar n = [[1, 2], [3, 4]][0]\nprint(n[1])\nprint(len(n))\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "ab\nab\n2\n2\n");
    // The same load in a loop: the freed element block must not be
    // reused out from under the print.
    let out = run_native(
        "array_lit_elem_loop",
        "var i = 0\nwhile i < 100 {\n    print([\"x\" + \"y\", \"z\"][0])\n    i = i + 1\n}\nprint(\"after\")\n",
    );
    assert!(out.status.success());
    assert!(stdout(&out).ends_with("after\n"));
    assert_eq!(stdout(&out).lines().filter(|l| *l == "xy").count(), 100);
}

/// `append` rejection cases: the first argument must be an array
/// variable, the value must match the element type, and the result is
/// Void (so it cannot be bound or used in an expression).
fn rejects_append(name: &str, source: &str) {
    let dir = PathBuf::from(format!(
        "target/memory-tests/reject-{}-{}-{}",
        name,
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("program");
    let err = compile_to_binary(&format!("{}.nexa", name), source, bin.to_str().unwrap())
        .expect_err("expected a semantic error");
    assert!(
        err.kind == "Semantic Error",
        "expected a Semantic Error, got {}: {}",
        err.kind,
        err.message
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn append_grows_int_array() {
    let out = run_native(
        "append_int",
        "var a = [1, 2, 3]\nappend(a, 4)\nappend(a, 5)\nprint(len(a))\nprint(a[0])\nprint(a[3])\nprint(a[4])\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "5\n1\n4\n5\n");
}

#[test]
fn append_copy_on_write_shared_array() {
    // `b` aliases `a`; appending to `a` must not change `b` (the array
    // is shared, so append reallocates instead of mutating in place).
    let out = run_native(
        "append_cow",
        "var a = [1, 2, 3]\nappend(a, 4)\nappend(a, 5)\nvar b = a\nappend(a, 6)\nprint(len(a))\nprint(len(b))\nprint(a[5])\nprint(b[0])\nprint(b[4])\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "6\n5\n6\n1\n5\n");
}

#[test]
fn append_string_elements_and_borrowed_value() {
    // A borrowed string value (a variable) is retained when stored, so
    // reassigning the variable afterwards leaves the element intact.
    let out = run_native(
        "append_str",
        "var strs = [\"x\"]\nvar s = \"y\"\nappend(strs, s)\ns = \"z\"\nappend(strs, \"w\")\nprint(len(strs))\nprint(strs[0])\nprint(strs[1])\nprint(strs[2])\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "3\nx\ny\nw\n");
}

#[test]
fn append_float_elements() {
    let out = run_native(
        "append_float",
        "var f = [1.5]\nappend(f, 2.5)\nappend(f, 3.5)\nprint(len(f))\nprint(f[0])\nprint(f[1])\nprint(f[2])\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "3\n1.5\n2.5\n3.5\n");
}

#[test]
fn append_many_times_grows_past_capacity() {
    // 100 appends cross several capacity doublings (16 -> 32 -> 64
    // -> 128); every element must survive the reallocations.
    let out = run_native(
        "append_loop",
        "var a = [0]\nvar i = 1\nwhile i < 100 {\n    append(a, i)\n    i = i + 1\n}\nprint(len(a))\nprint(a[0])\nprint(a[1])\nprint(a[50])\nprint(a[99])\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "100\n0\n1\n50\n99\n");
}

#[test]
fn append_shared_string_array_keeps_elements() {
    // A shared append reallocates; the new block is an additional
    // owner of the heap elements, so freeing the old block afterwards
    // (and allocating fresh strings over the freed memory) must not
    // disturb the new array's elements.
    let out = run_native(
        "append_shared_str",
        "var a = [\"a\" + \"lpha\", \"b\" + \"eta\"]\nvar b = a\nappend(a, \"gamma\")\nb = [\"q\"]\nvar i = 0\nwhile i < 50 {\n    var s = \"Z\" + \"ZZZZ\"\n    i = i + 1\n}\nprint(a[0])\nprint(a[1])\nprint(a[2])\nprint(len(a))\nprint(len(b))\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "alpha\nbeta\ngamma\n3\n1\n");
}

#[test]
fn append_nested_arrays() {
    let out = run_native(
        "append_nested",
        "var m = [[1, 2]]\nappend(m, [3, 4])\nprint(len(m))\nprint(m[0][1])\nprint(m[1][0])\nprint(len(m[1]))\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "2\n2\n3\n2\n");
}

#[test]
fn rejects_append_misuse() {
    rejects_append(
        "append_non_array",
        "var x = 1\nappend(x, 2)\n",
    );
    rejects_append(
        "append_wrong_element_type",
        "var a = [1, 2]\nappend(a, \"s\")\n",
    );
    rejects_append(
        "append_non_variable",
        "append([1, 2], 3)\n",
    );
    rejects_append(
        "append_wrong_arg_count",
        "var a = [1, 2]\nappend(a)\n",
    );
    rejects_append(
        "append_result_is_void",
        "var a = [1, 2]\nlet x = append(a, 3)\nprint(x)\n",
    );
}


#[test]
fn action_return_heap_loop_allocations_stay_bounded() {
    // Regression: a heap value returned from a user action transfers one
    // owned reference to the caller. `owned_heap_type` used to miss
    // action calls, so every receipt retained an extra reference and
    // leaked it (2M calls grew RSS past 100 MB). The action needs
    // several statements so it is not inlined away.
    let bin = build(
        "action_return_leak_loop",
        "action make() {\n    var xs = [1, 2, 3, 4, 5, 6, 7, 8]\n    append(xs, 9)\n    return xs\n}\nvar total = 0\nvar i = 0\nwhile i < 1000000 {\n    var ys = make()\n    total = total + ys[0]\n    i = i + 1\n}\nprint(total)\n",
    );
    let mut child = Command::new(&bin)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn action-return leak-loop binary");
    let peak = peak_rss_kb(&mut child);
    let output = child.wait_with_output().expect("wait for binary");
    let _ = fs::remove_dir_all(bin.parent().unwrap());
    assert!(output.status.success());
    assert_eq!(stdout(&output), "1000000\n");
    assert!(
        peak < 20 * 1024,
        "peak RSS was {} KiB for 1M action-returned arrays; memory is leaking",
        peak
    );
}

#[test]
fn action_return_string_and_struct_owned() {
    // String and struct returns are owned by the caller too: binding,
    // aliasing, reassigning and forwarding must neither leak (checked
    // by the RSS test above for arrays) nor double-free.
    let out = run_native(
        "action_return_string",
        "action greet(name) {\n    var s = \"hello \"\n    s = s + name\n    return s\n}\nvar a = greet(\"nexa\")\nlet b = a\na = greet(\"world\")\nprint(a)\nprint(b)\nprint(greet(\"direct\"))\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "hello world\nhello nexa\nhello direct\n");

    let out = run_native(
        "action_return_struct",
        "struct Point {\n    x: Int\n    y: Int\n}\naction origin() {\n    var p = Point { x: 3, y: 4 }\n    p.x = p.x + 1\n    return p\n}\nvar a = origin()\nlet b = a\na = origin()\nprint(a.x)\nprint(b.x)\nprint(origin().y)\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "4\n4\n4\n");
}

#[test]
fn action_return_forwarded_and_consumed() {
    // Returning another action's heap result, passing it as an argument,
    // storing it in a container, and using it as an index/len base all
    // transfer the single owned reference exactly once.
    let out = run_native(
        "action_return_forward",
        "action make() {\n    var xs = [10, 20, 30]\n    append(xs, 40)\n    return xs\n}\naction wrap() {\n    var ys = make()\n    return ys\n}\naction show(n) {\n    print(n)\n    print(n + 1)\n}\nvar a = wrap()\nshow(a[1])\nshow(make()[1])\nprint(a[3])\nprint(make()[2])\nprint(len(make()))\nvar box = [make()]\nprint(box[0][0])\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "20\n21\n20\n21\n40\n30\n4\n10\n");
}

#[test]
fn len_of_fresh_string_temp_releases_it() {
    // `len(<fresh string>)` must release the temporary after measuring
    // it, like the array branch already did.
    let out = run_native(
        "len_fresh_string",
        "print(len(\"hello\" + \" world\"))\nvar s = \"abc\"\nprint(len(s + \"defg\"))\nprint(len(s))\nprint(s)\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "11\n7\n3\nabc\n");

    let bin = build(
        "len_string_leak_loop",
        "var chunk = \"0123456789\"\nvar total = 0\nvar i = 0\nwhile i < 1000000 {\n    total = total + len(\"chunk-\" + chunk)\n    i = i + 1\n}\nprint(total)\n",
    );
    let mut child = Command::new(&bin)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn len-string leak-loop binary");
    let peak = peak_rss_kb(&mut child);
    let output = child.wait_with_output().expect("wait for binary");
    let _ = fs::remove_dir_all(bin.parent().unwrap());
    assert!(output.status.success());
    assert_eq!(stdout(&output), "16000000\n");
    assert!(
        peak < 20 * 1024,
        "peak RSS was {} KiB for 1M len() string temporaries; memory is leaking",
        peak
    );
}

#[test]
fn self_append_fresh_temp_releases_it() {
    // `s = s + <fresh string>`: the append helper copies from the
    // appendend, so an owned temporary must be released afterwards.
    let out = run_native(
        "self_append_fresh",
        "var s = \"x\"\nvar t = \"z\"\nvar i = 0\nwhile i < 5 {\n    s = s + (\"y\" + t)\n    i = i + 1\n}\nprint(s)\nprint(len(s))\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "xyzyzyzyzyz\n11\n");

    // Aliased appendend (borrowed) must not be released: the helper
    // falls back to a fresh string and both aliases stay valid.
    let out = run_native(
        "self_append_alias",
        "var s = \"ab\"\nlet t = s\ns = s + t\nprint(s)\nprint(t)\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "abab\nab\n");

    let bin = build(
        "self_append_leak_loop",
        "var chunk = \"0123456789\"\nvar total = 0\nvar i = 0\nwhile i < 1000000 {\n    var s = \"x\"\n    s = s + (\"chunk-\" + chunk)\n    total = total + len(s)\n    i = i + 1\n}\nprint(total)\n",
    );
    let mut child = Command::new(&bin)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn self-append leak-loop binary");
    let peak = peak_rss_kb(&mut child);
    let output = child.wait_with_output().expect("wait for binary");
    let _ = fs::remove_dir_all(bin.parent().unwrap());
    assert!(output.status.success());
    assert_eq!(stdout(&output), "17000000\n");
    assert!(
        peak < 20 * 1024,
        "peak RSS was {} KiB for 1M self-append temporaries; memory is leaking",
        peak
    );
}

#[test]
fn enum_payload_loop_allocations_stay_bounded() {
    // One million payload-carrying enum values with heap payloads,
    // each discarded by reassignment and by match binding. With
    // reference counting the peak RSS stays bounded; leaking the
    // enum blocks or their string payloads would grow it by tens
    // of MB.
    let bin = build(
        "enum_payload_leak_loop",
        "enum Shape {\n    Point\n    Label(String)\n}\nvar shape = Shape.Point\nvar total = 0\nvar i = 0\nwhile i < 1000000 {\n    shape = Shape.Label(\"chunk-\" + \"0123456789\")\n    match shape {\n        Label(text) { total = total + len(text) }\n        Point { total = total + 100 }\n    }\n    i = i + 1\n}\nprint(total)\n",
    );
    let mut child = Command::new(&bin)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn enum payload leak-loop binary");
    let peak = peak_rss_kb(&mut child);
    let output = child.wait_with_output().expect("wait for binary");
    let _ = fs::remove_dir_all(bin.parent().unwrap());
    assert!(output.status.success());
    assert_eq!(stdout(&output), "16000000\n");
    assert!(
        peak < 20 * 1024,
        "peak RSS was {} KiB for 1M enum payload values; memory is leaking",
        peak
    );
}
