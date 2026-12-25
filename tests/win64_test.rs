// Windows x86-64 backend: NEXA programs compile to Windows x86-64 code,
// link with the MinGW cross-compiler into a PE32+ .exe, and run under
// Wine. These tests pin the code shape (callee-saved r12-r15 for
// integers, xmm6-xmm9 for floats, Windows calling convention) and, more
// importantly, that programs produce the right output on Windows.
//
// The cross-toolchain lives in `~/workspace/win-tools` (MinGW-w64
// cross-gcc plus Wine 8.0, extracted, not installed; see that directory's
// README.md). When it is absent the tests print a note and pass
// vacuously, so the suite stays green on machines without a Windows
// toolchain.
use nexa::{compile_to_assembly_for_target, compile_to_binary_for_target, Target};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

// Wine's shared prefix serializes (and sometimes stalls) parallel
// invocations, so the Wine runs are serialized with this lock.
static WINE_LOCK: Mutex<()> = Mutex::new(());

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn win_tools() -> Option<PathBuf> {
    let dir = std::env::var("ILICO_WIN_TOOLS")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            std::env::var("HOME")
                .map(|h| PathBuf::from(h).join("workspace/win-tools"))
                .unwrap_or_else(|_| PathBuf::from("workspace/win-tools"))
        });
    if dir.join("usr/bin/x86_64-w64-mingw32-gcc-posix").exists()
        && dir.join("run-win.sh").exists()
    {
        Some(dir)
    } else {
        None
    }
}

fn asm(source: &str) -> String {
    compile_to_assembly_for_target("test.nexa", source, Target::Win64).expect("should compile")
}

fn run_win(name: &str, source: &str) -> Option<std::process::Output> {
    let tools = win_tools()?;
    let _guard = WINE_LOCK.lock().unwrap();
    let cc = tools.join("usr/bin/x86_64-w64-mingw32-gcc-posix");
    // The env only affects child processes spawned below.
    std::env::set_var("ILICO_WIN64_CC", &cc);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir()
        .join(format!("win64-test-{}-{}-{}", name, std::process::id(), n));
    std::fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("program.exe");
    compile_to_binary_for_target(
        &format!("{}.nexa", name),
        source,
        bin.to_str().unwrap(),
        Target::Win64,
    )
    .expect("should compile");
    let runner = tools.join("run-win.sh");
    // Wine programs always run under a timeout: a hung guest binary must
    // not stall the suite (the ARM string-concat hang wasted minutes).
    let out = Command::new("timeout")
        .arg("60")
        .arg(&runner)
        .arg(&bin)
        .output()
        .expect("should run");
    let _ = std::fs::remove_dir_all(&dir);
    Some(out)
}

fn stdout(name: &str, source: &str) -> Option<String> {
    let out = run_win(name, source)?;
    assert!(out.status.success(), "program failed: {:?}", out);
    // The MinGW CRT runs in text mode, so prints end in CRLF.
    Some(String::from_utf8(out.stdout).unwrap().replace("\r\n", "\n"))
}

#[test]
fn int_variable_uses_a_register() {
// A local variable (top-level variables are globals and live in
    // the global state array, shared with actions).
    let out = asm("action f() {\n    var i = 0\n    i = i + 1\n    return i\n}\nprint(f())\n");
    assert!(
        out.contains("add r12, 1") || out.contains("mov r12, rax"),
        "expected an r12 register use, got:\n{}",
        out
    );
}

#[test]
fn int_arithmetic_under_wine() {
    let Some(out) = stdout(
        "int_arith",
        "print(7 + 8)\nprint(9 * 6)\nprint(20 - 4)\nprint(17 / 5)\nprint(17 % 5)\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "15\n54\n16\n3\n2\n");
}

#[test]
fn float_loop_under_wine() {
    let Some(out) = stdout(
        "float_loop",
        "var x = 0.0\nvar i = 0\nwhile i < 10 {\n  x = x + 0.5\n  i = i + 1\n}\nprint(x)\nprint(i)\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "5.0\n10\n");
}

#[test]
fn string_concat_under_wine() {
    let Some(out) = stdout(
        "str_concat",
        "var s = \"hello\"\ns = s + \" world\"\nprint(s)\nprint(len(s))\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "hello world\n11\n");
}

#[test]
fn action_call_under_wine() {
    let Some(out) = stdout(
        "action_call",
        "action double(n) {\n  return n * 2\n}\nprint(double(21))\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "42\n");
}

#[test]
fn fib_under_wine() {
    let Some(out) = stdout(
        "fib",
        "action fib(n) {\n  if n < 2 {\n    return n\n  }\n  return fib(n - 1) + fib(n - 2)\n}\nprint(fib(10))\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "55\n");
}

#[test]
fn print_struct_under_wine() {
    let Some(out) = stdout(
        "print_struct",
        "struct Point {\n    x: Int\n    y: Float\n}\nvar p = Point { x: 1, y: 2.0 }\nprint(p)\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "Point{x: 1, y: 2.0}\n");
}

#[test]
fn print_struct_with_string_and_bool_fields_under_wine() {
    let Some(out) = stdout(
        "print_struct_str_bool",
        "struct Point {\n    x: Int\n    y: Float\n    label: String\n    on: Bool\n}\nvar p = Point { x: 1, y: 2.0, label: \"hi\", on: true }\nprint(p)\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "Point{x: 1, y: 2.0, label: hi, on: true}\n");
}

#[test]
fn print_nested_struct_under_wine() {
    let Some(out) = stdout(
        "print_nested",
        "struct Point {\n    x: Int\n    y: Int\n}\nstruct Line {\n    a: Point\n    b: Point\n}\nvar p = Point { x: 1, y: 2 }\nvar q = Point { x: 3, y: 4 }\nvar l = Line { a: p, b: q }\nprint(l)\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "Line{a: Point{x: 1, y: 2}, b: Point{x: 3, y: 4}}\n");
}

#[test]
fn print_struct_literal_under_wine() {
    let Some(out) = stdout(
        "print_struct_literal",
        "struct Point {\n    x: Int\n    y: Float\n}\nprint(Point { x: 5, y: 6.0 })\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "Point{x: 5, y: 6.0}\n");
}

#[test]
fn struct_equality_under_wine() {
    let Some(out) = stdout(
        "struct_eq",
        "struct Point {\n    x: Int\n    y: Int\n}\nvar p = Point { x: 1, y: 2 }\nvar q = Point { x: 1, y: 2 }\nvar r = Point { x: 1, y: 3 }\nvar s = Point { x: 9, y: 2 }\nprint(p == q)\nprint(p == r)\nprint(p == s)\nprint(p != r)\nprint(p != q)\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "true\nfalse\nfalse\ntrue\nfalse\n");
}

#[test]
fn struct_equality_float_field_under_wine() {
    let Some(out) = stdout(
        "struct_eq_float",
        "struct Point {\n    x: Int\n    y: Float\n}\nvar p = Point { x: 1, y: 2.0 }\nvar q = Point { x: 1, y: 2.0 }\nvar r = Point { x: 1, y: 3.0 }\nprint(p == q)\nprint(p == r)\nprint(p != r)\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "true\nfalse\ntrue\n");
}

#[test]
fn struct_equality_string_field_by_value_under_wine() {
    // String fields compare by content, not by pointer: the second
    // struct's label is a fresh concatenation with the same text.
    let Some(out) = stdout(
        "struct_eq_str",
        "struct Tag {\n    label: String\n    n: Int\n}\nvar a = Tag { label: \"hi\", n: 1 }\nvar b = Tag { label: \"h\" + \"i\", n: 1 }\nvar c = Tag { label: \"bye\", n: 1 }\nprint(a == b)\nprint(a == c)\nprint(a != c)\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "true\nfalse\ntrue\n");
}

#[test]
fn struct_equality_nan_float_field_under_wine() {
    // NaN != NaN, so a struct holding a NaN float field is not equal
    // even to itself.
    let Some(out) = stdout(
        "struct_eq_nan",
        "struct Point {\n    x: Int\n    y: Float\n}\nvar nan = 0.0 / 0.0\nvar p = Point { x: 1, y: nan }\nprint(p == p)\nprint(p != p)\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "false\ntrue\n");
}

#[test]
fn struct_equality_literal_operands_under_wine() {
    // Struct literals as comparison operands are owned temporaries and
    // are released after the comparison.
    let Some(out) = stdout(
        "struct_eq_lit",
        "struct Point {\n    x: Int\n    y: Int\n}\nvar p = Point { x: 1, y: 2 }\nprint(Point { x: 1, y: 2 } == p)\nprint(Point { x: 1, y: 9 } == p)\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "true\nfalse\n");
}

#[test]
fn array_alias_survives_reassign_under_wine() {
    // `let b = a` aliases the array: reassigning `a` must not free the
    // array `b` still points at.
    let Some(out) = stdout(
        "array_alias",
        "var a = [1, 2, 3]\nlet b = a\na = [9, 9]\nprint(a[0])\nprint(b[0])\nprint(b[1])\nprint(b[2])\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "9\n1\n2\n3\n");
}

#[test]
fn array_action_arg_survives_under_wine() {
    // The callee releases its parameter at exit; the caller's array
    // must stay alive (the call site retained it).
    let Some(out) = stdout(
        "array_arg",
        "action show(arr) {\n    print(arr[0])\n    print(len(arr))\n}\nvar a = [7, 8]\nshow(a)\nprint(a[0])\nprint(a[1])\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "7\n2\n7\n8\n");
}

#[test]
fn array_return_from_action_under_wine() {
    // A fresh array returned from an action is transferred to the
    // caller, which owns it.
    let Some(out) = stdout(
        "array_return",
        "action make(n) {\n    return [n, n + 1]\n}\nvar a = make(5)\nprint(a[0])\nprint(a[1])\nprint(len(a))\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "5\n6\n2\n");
}

#[test]
fn array_return_borrowed_under_wine() {
    // Returning a borrowed array (a parameter) retains it, so the
    // caller's reference survives the callee's exit release.
    let Some(out) = stdout(
        "array_return_borrowed",
        "action ident(arr) {\n    return arr\n}\nvar a = [3, 4]\nvar b = ident(a)\nprint(b[0])\nprint(a[0])\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "3\n3\n");
}

#[test]
fn array_literal_index_and_len_under_wine() {
    // An array literal used only as an index/len base is a temporary:
    // it must be released after use, not leak per evaluation.
    let Some(out) = stdout(
        "array_lit_temp",
        "print([10, 20][1])\nprint(len([5, 6, 7, 8]))\nprint([1, 2][0])\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "20\n4\n1\n");
}

#[test]
fn array_of_strings_aliasing_under_wine() {
    // String elements are owned by the array (retained at literal
    // build); replacing an element releases the old string, and the
    // alias sees the new value.
    let Some(out) = stdout(
        "array_str",
        "var s = [\"hello\", \"world\"]\nlet t = s\ns[0] = \"bye\"\nprint(s[0])\nprint(t[0])\nprint(t[1])\nprint(len(s))\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "bye\nbye\nworld\n2\n");
}

#[test]
fn array_of_strings_freed_with_array_under_wine() {
    // Heap elements are released when the array is freed: a loop that
    // builds string arrays and discards them must not leak the strings.
    let Some(out) = stdout(
        "array_str_loop",
        "var a = [\"x\"]\nvar i = 0\nwhile i < 1000 {\n    a = [\"chunk-\" + \"0123456789\"]\n    i = i + 1\n}\nprint(a[0])\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "chunk-0123456789\n");
}

#[test]
fn array_of_arrays_under_wine() {
    // Nested arrays: the outer array's release frees the inner ones.
    let Some(out) = stdout(
        "array_nested",
        "var m = [[1, 2], [3, 4]]\nprint(m[0][1])\nprint(m[1][0])\nprint(len(m))\nprint(len(m[0]))\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "2\n3\n2\n2\n");
}

#[test]
fn array_element_self_assign_under_wine() {
    // `a[i] = a[i]` retains before releasing, so the element survives.
    let Some(out) = stdout(
        "array_self_elem",
        "var a = [\"keep\", \"other\"]\na[0] = a[0]\nprint(a[0])\nprint(a[1])\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "keep\nother\n");
}

#[test]
fn array_release_helpers_emitted() {
    // The per-element release helpers exist for every array element
    // type used, closed under nesting, and the reassignment path calls
    // them (a full 1M-iteration RSS loop under Wine would be too slow,
    // so the loop is run small below and the freeing is pinned here).
    let out = asm("var a = [0]\nvar i = 0\nwhile i < 1000 {\n    a = [i, i + 1, i + 2, i + 3]\n    i = i + 1\n}\nprint(a[0])\n");
    assert!(
        out.contains("__nexa_release_array_Int:"),
        "expected the Int array release helper, got:\n{}",
        out
    );
    assert!(
        out.contains("call __nexa_release_array_Int"),
        "expected a call to the Int array release helper, got:\n{}",
        out
    );
    assert!(
        out.contains("mov qword ptr [rax + 16], 1"),
        "expected a fresh array literal to start at refcount 1, got:\n{}",
        out
    );

    let out = asm("var s = [\"a\", \"b\"]\nprint(s[0])\n");
    assert!(
        out.contains("__nexa_release_array_String:"),
        "expected the String array release helper, got:\n{}",
        out
    );
    assert!(
        out.contains("call __nexa_release\n"),
        "expected the String array helper to release its elements, got:\n{}",
        out
    );

    let out = asm("var m = [[1, 2], [3, 4]]\nprint(m[0][1])\n");
    assert!(
        out.contains("__nexa_release_array_Array_Int:"),
        "expected the nested Array(Int) release helper, got:\n{}",
        out
    );
    assert!(
        out.contains("__nexa_release_array_Int:"),
        "expected the inner Int array release helper, got:\n{}",
        out
    );
    assert!(
        out.contains("call __nexa_release_array_Int"),
        "expected the outer helper to release its inner arrays, got:\n{}",
        out
    );
}

#[test]
fn array_loop_allocations_under_wine() {
    // A loop that builds a fresh array every iteration and discards it
    // by reassignment must produce the right output; the freeing itself
    // is pinned by `array_release_helpers_emitted` (a 1M-iteration RSS
    // check under Wine would be too slow).
    let Some(out) = stdout(
        "array_leak_loop",
        "var a = [0]\nvar i = 0\nwhile i < 1000 {\n    a = [i, i + 1, i + 2, i + 3]\n    i = i + 1\n}\nprint(a[0])\nprint(a[3])\nprint(\"done\")\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "999\n1002\ndone\n");
}

#[test]
fn array_literal_element_is_owned_under_wine() {
    // A heap element loaded out of a fresh array literal is owned by
    // the caller: the literal is released right after the load, so the
    // element is retained first (otherwise the release would free the
    // value being used).
    let Some(out) = stdout(
        "array_lit_elem_owned",
        "print([\"a\" + \"b\", \"c\"][0])\nvar s = [\"a\" + \"b\", \"c\"][0]\nprint(s)\nvar n = [[1, 2], [3, 4]][0]\nprint(n[1])\nprint(len(n))\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "ab\nab\n2\n2\n");
    // The same load in a loop: the freed element block must not be
    // reused out from under the print.
    let Some(out) = stdout(
        "array_lit_elem_loop",
        "var i = 0\nwhile i < 100 {\n    print([\"x\" + \"y\", \"z\"][0])\n    i = i + 1\n}\nprint(\"after\")\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert!(out.ends_with("after\n"));
    assert_eq!(out.lines().filter(|l| *l == "xy").count(), 100);
}

#[test]
fn struct_field_from_literal_is_owned_under_wine() {
    // A heap field loaded out of a fresh struct literal is owned by
    // the caller: the literal is released right after the load, so the
    // field is retained first.
    let Some(out) = stdout(
        "field_lit_owned",
        "struct Box {\n    label: String\n}\nprint(Box { label: \"a\" + \"b\" }.label)\nvar s = Box { label: \"a\" + \"b\" }.label\nprint(s)\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "ab\nab\n");
}

#[test]
fn owned_load_retains_before_base_release() {
    // Shape pin: a heap field/element loaded out of a fresh literal is
    // retained (rcx = value, call __nexa_retain) before the literal is
    // released, and a directly printed owned string is released after
    // the print. Runs even without the Windows toolchain.
    let out = asm("struct Box {\n    label: String\n}\nprint(Box { label: \"a\" + \"b\" }.label)\n");
    assert!(
        out.contains("call __nexa_retain"),
        "expected a retain before the struct-literal release, got:\n{}",
        out
    );
    let out = asm("print([\"a\" + \"b\", \"c\"][0])\n");
    assert!(
        out.contains("call __nexa_retain"),
        "expected a retain before the array-literal release, got:\n{}",
        out
    );
    assert!(
        out.contains("call __nexa_release\n"),
        "expected the printed owned string to be released, got:\n{}",
        out
    );
    // A value-typed load needs no retain.
    let out = asm("print([10, 20][1])\n");
    assert!(
        !out.contains("call __nexa_retain"),
        "value-typed element load must not retain, got:\n{}",
        out
    );
}

/// `append` rejection cases: the first argument must be an array
/// variable, the value must match the element type, and the result is
/// Void (so it cannot be bound or used in an expression). These are
/// semantic errors, so they need no Windows toolchain.
fn rejects_append(name: &str, source: &str) {
    let err = compile_to_assembly_for_target(&format!("{}.nexa", name), source, Target::Win64)
        .expect_err("expected a semantic error");
    assert!(
        err.kind == "Semantic Error",
        "expected a Semantic Error, got {}: {}",
        err.kind,
        err.message
    );
}

#[test]
fn append_grows_int_array_under_wine() {
    let Some(out) = stdout(
        "append_int",
        "var a = [1, 2, 3]\nappend(a, 4)\nappend(a, 5)\nprint(len(a))\nprint(a[0])\nprint(a[3])\nprint(a[4])\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "5\n1\n4\n5\n");
}

#[test]
fn append_copy_on_write_shared_array_under_wine() {
    // `b` aliases `a`; appending to `a` must not change `b` (the array
    // is shared, so append reallocates instead of mutating in place).
    let Some(out) = stdout(
        "append_cow",
        "var a = [1, 2, 3]\nappend(a, 4)\nappend(a, 5)\nvar b = a\nappend(a, 6)\nprint(len(a))\nprint(len(b))\nprint(a[5])\nprint(b[0])\nprint(b[4])\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "6\n5\n6\n1\n5\n");
}

#[test]
fn append_string_elements_and_borrowed_value_under_wine() {
    // A borrowed string value (a variable) is retained when stored, so
    // reassigning the variable afterwards leaves the element intact.
    let Some(out) = stdout(
        "append_str",
        "var strs = [\"x\"]\nvar s = \"y\"\nappend(strs, s)\ns = \"z\"\nappend(strs, \"w\")\nprint(len(strs))\nprint(strs[0])\nprint(strs[1])\nprint(strs[2])\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "3\nx\ny\nw\n");
}

#[test]
fn append_float_elements_under_wine() {
    let Some(out) = stdout(
        "append_float",
        "var f = [1.5]\nappend(f, 2.5)\nappend(f, 3.5)\nprint(len(f))\nprint(f[0])\nprint(f[1])\nprint(f[2])\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "3\n1.5\n2.5\n3.5\n");
}

#[test]
fn append_many_times_grows_past_capacity_under_wine() {
    // 100 appends cross several capacity doublings (16 -> 32 -> 64
    // -> 128); every element must survive the reallocations.
    let Some(out) = stdout(
        "append_loop",
        "var a = [0]\nvar i = 1\nwhile i < 100 {\n    append(a, i)\n    i = i + 1\n}\nprint(len(a))\nprint(a[0])\nprint(a[1])\nprint(a[50])\nprint(a[99])\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "100\n0\n1\n50\n99\n");
}

#[test]
fn append_shared_string_array_keeps_elements_under_wine() {
    // A shared append reallocates; the new block is an additional
    // owner of the heap elements, so freeing the old block afterwards
    // (and allocating fresh strings over the freed memory) must not
    // disturb the new array's elements.
    let Some(out) = stdout(
        "append_shared_str",
        "var a = [\"a\" + \"lpha\", \"b\" + \"eta\"]\nvar b = a\nappend(a, \"gamma\")\nb = [\"q\"]\nvar i = 0\nwhile i < 50 {\n    var s = \"Z\" + \"ZZZZ\"\n    i = i + 1\n}\nprint(a[0])\nprint(a[1])\nprint(a[2])\nprint(len(a))\nprint(len(b))\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "alpha\nbeta\ngamma\n3\n1\n");
}

#[test]
fn append_nested_arrays_under_wine() {
    let Some(out) = stdout(
        "append_nested",
        "var m = [[1, 2]]\nappend(m, [3, 4])\nprint(len(m))\nprint(m[0][1])\nprint(m[1][0])\nprint(len(m[1]))\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert_eq!(out, "2\n2\n3\n2\n");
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

const UI_COUNTER: &str = include_str!("../examples/ui_counter.nexa");
const UI_FORM: &str = include_str!("../examples/ui_form.nexa");

// A ForEach template with a Button: the button must register with
// the _ctx runtime call so its handler acts on its own row (UI 1.6
// slice 1, bug B), not the last-rendered element.
const UI_FOREACH: &str = r#"
app("List") {
    state items = ["a", "b"]

    Window {
        title("List")
        size(200, 200)

        ForEach(item, i in items) {
            Button(item) {
                on_click {
                    remove_at(items, i)
                }
            }
        }
    }
}
"#;

#[test]
fn ui_counter_asm_shape() {
    // A UI program no longer panics: the assembly hands the render
    // function to the runtime and keeps state in the global array.
    let out = asm(UI_COUNTER);
    for needle in [
        "call nexa_ui_init",
        "call nexa_ui_run",
        "__nexa_ui_render:",
        "__nexa_ui_handler_0:",
        "__nexa_ui_state:",
        ".globl __nexa_ui_state",
        "call nexa_ui_window",
        "call nexa_ui_button",
    ] {
        assert!(
            out.contains(needle),
            "expected {:?} in the UI assembly, got:\n{}",
            needle,
            out
        );
    }
    // The render function pointer and app name go in rcx/rdx (Win64),
    // not rdi/rsi (Linux).
    assert!(
        out.contains("lea rcx, [rip + __nexa_ui_render]"),
        "expected the render pointer in rcx, got:\n{}",
        out
    );
}

#[test]
fn ui_foreach_button_ctx_asm_shape() {
    // A Button inside a ForEach template registers with the _ctx
    // call (item/index slots in r8/r9), so the runtime can restore
    // this row's item/index before the handler runs; the plain call
    // must not appear, since this program has no button outside a
    // template.
    let out = asm(UI_FOREACH);
    assert!(
        out.contains("__nexa_ui_foreach_body_0:"),
        "expected the ForEach template body, got:\n{}",
        out
    );
    assert!(
        out.contains("call nexa_ui_button_ctx"),
        "expected nexa_ui_button_ctx in the ForEach assembly, got:\n{}",
        out
    );
    assert!(
        !out.contains("call nexa_ui_button\n"),
        "expected no plain nexa_ui_button call, got:\n{}",
        out
    );
}

#[test]
fn ui_form_asm_shape() {
    // TextField/Checkbox exercise the value-carrying handlers (the
    // event value arrives in rcx) and the five-argument checkbox call
    // (key, label, checked, handler in rcx/rdx/r8/r9, state slot on
    // the stack).
    let out = asm(UI_FORM);
    for needle in [
        "call nexa_ui_textfield",
        "call nexa_ui_checkbox",
        "__nexa_ui_handler_0:",
        "__nexa_ui_handler_1:",
        "call nexa_ui_text_str",
        "call nexa_ui_text_bool",
        "call nexa_ui_text_float",
        "lea r9, [rip + __nexa_ui_handler_",
        "mov [rsp + 32], rax",
    ] {
        assert!(
            out.contains(needle),
            "expected {:?} in the form UI assembly, got:\n{}",
            needle,
            out
        );
    }
}

fn link_win(name: &str, source: &str) -> Option<PathBuf> {
    let tools = win_tools()?;
    let cc = tools.join("usr/bin/x86_64-w64-mingw32-gcc-posix");
    std::env::set_var("ILICO_WIN64_CC", &cc);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("win64-ui-test-{}-{}-{}", name, std::process::id(), n));
    std::fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("program.exe");
    compile_to_binary_for_target(
        &format!("{}.nexa", name),
        source,
        bin.to_str().unwrap(),
        Target::Win64,
    )
    .expect("should compile");
    Some(bin)
}

#[test]
fn ui_counter_links() {
    // The GTK link attempt is expected to fail on this machine (Linux
    // .so paths), so the headless fallback (`-DNEXA_UI_NO_GTK`) is the
    // outcome pinned here: a binary is produced, not a GTK window.
    let Some(bin) = link_win("ui_counter", UI_COUNTER) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert!(bin.exists(), "expected the linked UI binary at {:?}", bin);
    let _ = std::fs::remove_dir_all(bin.parent().unwrap());
}

/// Run a linked UI binary under Wine with NEXA_UI_HEADLESS=1, feeding
/// it headless commands on stdin (see tests/ui_test.rs `run_headless`).
fn run_win_ui(name: &str, source: &str, stdin_input: &str) -> Option<std::process::Output> {
    use std::io::Write;
    use std::process::Stdio;
    let tools = win_tools()?;
    let bin = link_win(name, source)?;
    let _guard = WINE_LOCK.lock().unwrap();
    let runner = tools.join("run-win.sh");
    let mut child = Command::new("timeout")
        .arg("60")
        .arg(&runner)
        .arg(&bin)
        .env("NEXA_UI_HEADLESS", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("should run");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin_input.as_bytes())
        .unwrap();
    let out = child.wait_with_output().expect("wait for UI binary");
    let _ = std::fs::remove_dir_all(bin.parent().unwrap());
    Some(out)
}

#[test]
fn ui_counter_headless_under_wine() {
    let Some(out) = run_win_ui(
        "ui_counter",
        UI_COUNTER,
        "click Increment\nclick Increment\nclick Reset\nquit\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert!(
        out.status.success(),
        "counter exited with {:?}, stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap().replace("\r\n", "\n");
    // Initial snapshot, then one snapshot per click.
    let snapshots: Vec<&str> = stdout.split("Window Counter size=480x320").collect();
    assert_eq!(snapshots.len(), 5, "expected 4 snapshots, got:\n{}", stdout);
    assert!(snapshots[1].contains("Text 0"), "initial:\n{}", stdout);
    assert!(snapshots[2].contains("Text 1"), "after 1st click:\n{}", stdout);
    assert!(snapshots[3].contains("Text 2"), "after 2nd click:\n{}", stdout);
    assert!(snapshots[4].contains("Text 0"), "after reset:\n{}", stdout);
    assert!(stdout.contains("Text Hello, NEXA!"));
}

#[test]
fn ui_form_headless_under_wine() {
    let Some(out) = run_win_ui(
        "ui_form",
        UI_FORM,
        "type name Alice\ntoggle checked\nquit\n",
    ) else {
        eprintln!("no Windows toolchain; skipping");
        return;
    };
    assert!(
        out.status.success(),
        "form exited with {:?}, stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap().replace("\r\n", "\n");
    let snapshots: Vec<&str> = stdout.split("Window Form size=400x300").collect();
    assert_eq!(snapshots.len(), 4, "expected 3 snapshots, got:\n{}", stdout);
    assert!(snapshots[1].contains("TextField NEXA"));
    assert!(snapshots[2].contains("TextField Alice"), "after typing:\n{}", stdout);
    assert!(snapshots[2].contains("Text Alice"), "after typing:\n{}", stdout);
    assert!(
        snapshots[3].contains("Checkbox Agree to terms true"),
        "after toggle:\n{}",
        stdout
    );
    assert!(snapshots[3].contains("Text true"), "after toggle:\n{}", stdout);
}

#[test]
fn enum_singletons_helpers_and_match_under_wine() {
    let source = "enum Screen {\n    List\n    Detail\n}\nvar screen = Screen.Detail\nprint(screen)\nprint(screen == Screen.Detail)\nmatch screen {\n    List { print(\"list\") }\n    Detail { print(\"detail\") }\n}\nmatch screen {\n    List { print(\"list\") }\n    _ { print(\"other\") }\n}\n";
    let out = asm(source);
    for want in [
        "__nexa_enum_Screen_List:",
        "__nexa_enum_Screen_Detail:",
        "__nexa_print_enum_Screen:",
        "__nexa_release_enum_Screen_0:",
    ] {
        assert!(out.contains(want), "expected {}, got:\n{}", want, out);
    }
    let Some(out) = stdout("win_enum", source) else {
        eprintln!("no Wine/MinGW toolchain; skipping");
        return;
    };
    assert_eq!(out, "Screen.Detail\ntrue\ndetail\nother\n");
}

#[test]
fn enum_payloads_bindings_and_deep_list_under_wine() {
    let source = "enum Shape {\n    Point\n    Circle(Float)\n    Label(String)\n}\nenum List {\n    Cons(Int, List)\n    Nil\n}\nvar shape = Shape.Circle(2.0)\nprint(shape)\nprint(shape == Shape.Circle(2.0))\nmatch Shape.Label(\"hi\" + \"!\") {\n    Label(text) { print(text) }\n    _ { print(\"other\") }\n}\nvar list = List.Nil\nvar i = 0\nwhile i < 100000 {\n    list = List.Cons(i, list)\n    i = i + 1\n}\nmatch list {\n    Cons(head, _) { print(head) }\n    Nil { print(\"empty\") }\n}\nlist = List.Nil\nprint(list)\n";
    let out = asm(source);
    for want in [
        "__nexa_enum_Shape_Point:",
        "__nexa_print_enum_Shape:",
        "__nexa_release_enum_Shape_0:",
        "__nexa_enum_eq_Shape_0:",
        "__nexa_release_enum_List_0:",
    ] {
        assert!(out.contains(want), "expected {}, got:\n{}", want, out);
    }
    let Some(out) = stdout("win_enum_payload", source) else {
        eprintln!("no Wine/MinGW toolchain; skipping");
        return;
    };
    assert_eq!(out, "Shape.Circle(2.0)\ntrue\nhi!\n99999\nList.Nil\n");
}

#[test]
fn generic_option_result_under_wine() {
    let source = "action load(ok) {\n    if ok {\n        return Result.Ok(\"data\")\n    }\n    return Result.Err(\"missing\")\n}\nprint(load(true))\nprint(load(false))\nvar a = Option.Some(1)\na = Option.None\nprint(a)\nprint(Option.Some(Option.Some(\"x\")))\nprint(Option.Some(1) == Option.Some(1))\nmatch load(true) {\n    Ok(text) { print(text) }\n    Err(msg) { print(msg) }\n}\n";
    let out = asm(source);
    for want in [
        "__nexa_enum_Option_1_Int_None:",
        "__nexa_print_enum_Option_1_Int:",
        "__nexa_release_enum_Result_2_String_String:",
        "__nexa_enum_eq_Option_1_Int:",
    ] {
        assert!(out.contains(want), "expected {}, got:\n{}", want, out);
    }
    let Some(out) = stdout("win_generic_option_result", source) else {
        eprintln!("no Wine/MinGW toolchain; skipping");
        return;
    };
    assert_eq!(out, "Result.Ok(data)\nResult.Err(missing)\nOption.None\nOption.Some(Option.Some(x))\ntrue\ndata\n");
}
