// AArch64 (ARM64) Linux backend: NEXA programs compile to ARM64 code,
// link with the cross-compiler, and run under QEMU user-mode. These tests
// pin the code shape (callee-saved x19-x22 for integers, d8-d11 for
// floats) and, more importantly, that programs produce the right output
// on ARM.
//
// The cross-toolchain lives in `~/workspace/arm-tools` (Debian bookworm
// .debs, extracted, not installed; see that directory's README.md). When
// it is absent the tests print a note and pass vacuously, so the suite
// stays green on machines without an ARM toolchain.
use nexa::{compile_to_assembly_for_target, compile_to_binary_for_target, Target};
use std::io::Write;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn arm_tools() -> Option<PathBuf> {
    let dir = std::env::var("ILICO_ARM_TOOLS")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            std::env::var("HOME")
                .map(|h| PathBuf::from(h).join("workspace/arm-tools"))
                .unwrap_or_else(|_| PathBuf::from("workspace/arm-tools"))
        });
    if dir.join("usr/bin/aarch64-linux-gnu-gcc").exists()
        && dir.join("usr/bin/qemu-aarch64-static").exists()
    {
        Some(dir)
    } else {
        None
    }
}

fn asm(source: &str) -> String {
    compile_to_assembly_for_target("test.nexa", source, Target::Aarch64)
        .expect("should compile")
}

fn run_arm(name: &str, source: &str) -> Option<std::process::Output> {
    let tools = arm_tools()?;
    let cc = tools.join("usr/bin/aarch64-linux-gnu-gcc");
    let sysroot = tools.clone();
    // The cross tools need their host libraries (libopcodes/libbfd).
    let host_libs = tools.join("usr/lib/x86_64-linux-gnu");
    let ld_path = match std::env::var("LD_LIBRARY_PATH") {
        Ok(old) => format!("{}:{}", host_libs.display(), old),
        Err(_) => host_libs.display().to_string(),
    };
    // The env only affects child processes spawned below.
    std::env::set_var("ILICO_AARCH64_CC", &cc);
    std::env::set_var("ILICO_AARCH64_SYSROOT", &sysroot);
    std::env::set_var("LD_LIBRARY_PATH", &ld_path);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir()
        .join(format!("aarch64-test-{}-{}-{}", name, std::process::id(), n));
    std::fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("program");
    compile_to_binary_for_target(
        &format!("{}.nexa", name),
        source,
        bin.to_str().unwrap(),
        Target::Aarch64,
    )
    .expect("should compile");
    let qemu = tools.join("usr/bin/qemu-aarch64-static");
    let out = Command::new(&qemu)
        .arg("-L")
        .arg(&sysroot)
        .arg(&bin)
        .env("LD_LIBRARY_PATH", "/usr/aarch64-linux-gnu/lib")
        .output()
        .expect("should run");
    let _ = std::fs::remove_dir_all(&dir);
    Some(out)
}

fn stdout(name: &str, source: &str) -> Option<String> {
    let out = run_arm(name, source)?;
    assert!(out.status.success(), "program failed: {:?}", out);
    Some(String::from_utf8(out.stdout).unwrap())
}

#[test]
fn int_variable_uses_a_register() {
// A local variable (top-level variables are globals and live in
    // the global state array, shared with actions).
    let out = asm("action f() {\n    var i = 0\n    i = i + 1\n    return i\n}\nprint(f())\n");
    assert!(
        out.contains("mov x19, #0") || out.contains("adds x19, x19, #1"),
        "expected an x19 register use, got:\n{}",
        out
    );
}

#[test]
fn int_arithmetic_under_qemu() {
    let Some(out) = stdout("int_arith", "print(7 + 8)\nprint(9 * 6)\nprint(20 - 4)\nprint(17 / 5)\nprint(17 % 5)\n") else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "15\n54\n16\n3\n2\n");
}

#[test]
fn float_loop_under_qemu() {
    let Some(out) = stdout(
        "float_loop",
        "var x = 0.0\nvar i = 0\nwhile i < 10 {\n  x = x + 0.5\n  i = i + 1\n}\nprint(x)\nprint(i)\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "5.0\n10\n");
}

#[test]
fn string_concat_under_qemu() {
    let Some(out) = stdout(
        "str_concat",
        "var s = \"hello\"\ns = s + \" world\"\nprint(s)\nprint(len(s))\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "hello world\n11\n");
}

#[test]
fn action_call_under_qemu() {
    let Some(out) = stdout(
        "action_call",
        "action double(n) {\n  return n * 2\n}\nprint(double(21))\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "42\n");
}

#[test]
fn fib_under_qemu() {
    let Some(out) = stdout(
        "fib",
        "action fib(n) {\n  if n < 2 {\n    return n\n  }\n  return fib(n - 1) + fib(n - 2)\n}\nprint(fib(10))\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "55\n");
}

// ---- UI support (AArch64) ----
// The UI emitters were ported from the x86-64 backend: the render
// function, event handlers and the global `__nexa_ui_state` array are
// emitted as AArch64 code, and UI programs link the same C runtime
// (GTK first, headless fallback). Real GTK windows cannot be tested
// on this x86-64 machine; these tests verify the headless backend
// under QEMU instead, exactly like tests/ui_test.rs does natively.

const UI_COUNTER: &str = include_str!("../examples/ui_counter.nexa");
const UI_FORM: &str = include_str!("../examples/ui_form.nexa");
const UI_CALCULATOR: &str = include_str!("../examples/ui_calculator.nexa");

fn run_arm_ui(name: &str, source: &str, stdin_input: &str) -> Option<std::process::Output> {
    let tools = arm_tools()?;
    let cc = tools.join("usr/bin/aarch64-linux-gnu-gcc");
    let sysroot = tools.clone();
    let host_libs = tools.join("usr/lib/x86_64-linux-gnu");
    let ld_path = match std::env::var("LD_LIBRARY_PATH") {
        Ok(old) => format!("{}:{}", host_libs.display(), old),
        Err(_) => host_libs.display().to_string(),
    };
    std::env::set_var("ILICO_AARCH64_CC", &cc);
    std::env::set_var("ILICO_AARCH64_SYSROOT", &sysroot);
    std::env::set_var("LD_LIBRARY_PATH", &ld_path);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "aarch64-ui-test-{}-{}-{}",
        name,
        std::process::id(),
        n
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("program");
    compile_to_binary_for_target(
        &format!("{}.nexa", name),
        source,
        bin.to_str().unwrap(),
        Target::Aarch64,
    )
    .expect("UI program should compile for AArch64");
    let qemu = tools.join("usr/bin/qemu-aarch64-static");
    let mut child = Command::new(&qemu)
        .arg("-L")
        .arg(&sysroot)
        .arg(&bin)
        .env("LD_LIBRARY_PATH", "/usr/aarch64-linux-gnu/lib")
        .env("NEXA_UI_HEADLESS", "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("should run under QEMU");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin_input.as_bytes())
        .unwrap();
    let out = child.wait_with_output().expect("wait for UI binary");
    let _ = std::fs::remove_dir_all(&dir);
    Some(out)
}

#[test]
fn ui_app_emits_render_and_handlers() {
    let out = asm(UI_COUNTER);
    assert!(
        out.contains("__nexa_ui_render:"),
        "expected a render function, got:\n{}",
        out
    );
    assert!(
        out.contains("__nexa_ui_handler_0:"),
        "expected an Increment handler, got:\n{}",
        out
    );
    assert!(
        out.contains("__nexa_ui_handler_1:"),
        "expected a Reset handler, got:\n{}",
        out
    );
    assert!(out.contains("bl nexa_ui_init"), "expected nexa_ui_init call");
    assert!(out.contains("bl nexa_ui_run"), "expected nexa_ui_run call");
    assert!(
        out.contains("__nexa_ui_state:"),
        "expected the global UI state array, got:\n{}",
        out
    );
}

#[test]
fn ui_foreach_button_uses_ctx_call() {
    // A Button inside a ForEach template must call nexa_ui_button_ctx
    // (not nexa_ui_button) so the runtime snapshots this row's
    // item/index slots when the button is registered; the handler then
    // acts on its own row instead of the last element. Mirrors
    // ui_counter_asm_shape in tests/win64_test.rs.
    let out = asm(
        "app(\"List\") {\n    state items = [\"a\", \"b\"]\n\n    Window {\n        title(\"List\")\n        size(400, 300)\n\n        Column {\n            ForEach(item, i in items) {\n                Button(\"Tap \" + item) {\n                    on_click {\n                        print(i)\n                    }\n                }\n            }\n        }\n    }\n}\n",
    );
    assert!(
        out.contains("__nexa_ui_foreach_body_0:"),
        "expected a ForEach template body, got:\n{}",
        out
    );
    assert!(
        out.contains("bl nexa_ui_button_ctx"),
        "expected the ctx button call inside the template, got:\n{}",
        out
    );
}

#[test]
fn ui_counter_clicks_under_qemu() {
    let Some(out) = run_arm_ui(
        "ui_counter",
        UI_COUNTER,
        "click Increment\nclick Increment\nclick Reset\nquit\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert!(
        out.status.success(),
        "counter exited with {:?}, stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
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
fn ui_form_typing_and_toggle_under_qemu() {
    let Some(out) = run_arm_ui(
        "ui_form",
        UI_FORM,
        "type name Alice\ntoggle checked\nquit\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert!(
        out.status.success(),
        "form exited with {:?}, stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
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

// ---- Struct print / compare (Phase 1 fix 3) ----
// Mirrors the new tests in tests/struct_test.rs: struct values print as
// `Point{x: 1, y: 2.0}` and compare field-wise (NaN != NaN, string
// fields by value, literals as owned temporaries).

const STRUCT_POINT: &str = "struct Point {\n    x: Int\n    y: Int\n}\n";

#[test]
fn struct_print_and_eq_helpers_emitted() {
    let out = asm("struct Point {\n    x: Int\n    y: Float\n}\nvar p = Point { x: 1, y: 2.0 }\nprint(p)\nprint(p == p)\n");
    for want in [
        "__nexa_print_Point:",
        "__nexa_struct_eq_Point:",
        "__nexa_format_float:",
        ".LC_fmt_str:",
        ".LC_struct_null:",
        ".LC_fmt_int_plain:",
        "bl __nexa_print_Point",
        "bl __nexa_struct_eq_Point",
        "bl putchar",
    ] {
        assert!(out.contains(want), "expected {}, got:\n{}", want, out);
    }
    // One struct only here, but the release helper labels must be
    // per-struct: two structs must assemble, not collide on `.Lrel_done`.
    let out = asm("struct Point {\n    x: Int\n    y: Int\n}\nstruct Line {\n    a: Point\n    b: Point\n}\nvar l = Line { a: Point { x: 1, y: 2 }, b: Point { x: 3, y: 4 } }\nprint(l)\n");
    assert!(out.contains("__nexa_print_Line:"), "expected Line print helper");
    assert!(out.contains(".Lrel_Point_done:"), "expected per-struct release label");
    assert!(out.contains(".Lrel_Line_done:"), "expected per-struct release label");
}

#[test]
fn struct_print_shows_fields_under_qemu() {
    let Some(out) = stdout(
        "arm_print_struct",
        "struct Point {\n    x: Int\n    y: Float\n}\nvar p = Point { x: 1, y: 2.0 }\nprint(p)\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "Point{x: 1, y: 2.0}\n");
}

#[test]
fn struct_print_string_and_bool_fields_under_qemu() {
    let Some(out) = stdout(
        "arm_print_struct_str_bool",
        "struct Point {\n    x: Int\n    y: Float\n    label: String\n    on: Bool\n}\nvar p = Point { x: 1, y: 2.0, label: \"hi\", on: true }\nprint(p)\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "Point{x: 1, y: 2.0, label: hi, on: true}\n");
}

#[test]
fn struct_print_nested_under_qemu() {
    let Some(out) = stdout(
        "arm_print_nested",
        "struct Point {\n    x: Int\n    y: Int\n}\nstruct Line {\n    a: Point\n    b: Point\n}\nvar p = Point { x: 1, y: 2 }\nvar q = Point { x: 3, y: 4 }\nvar l = Line { a: p, b: q }\nprint(l)\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "Line{a: Point{x: 1, y: 2}, b: Point{x: 3, y: 4}}\n");
}

#[test]
fn struct_print_literal_directly_under_qemu() {
    let Some(out) = stdout(
        "arm_print_literal",
        "struct Point {\n    x: Int\n    y: Float\n}\nprint(Point { x: 5, y: 6.0 })\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "Point{x: 5, y: 6.0}\n");
}

#[test]
fn struct_equality_and_inequality_under_qemu() {
    let Some(out) = stdout(
        "arm_struct_eq",
        &format!(
            "{}var p = Point {{ x: 1, y: 2 }}\nvar q = Point {{ x: 1, y: 2 }}\nvar r = Point {{ x: 1, y: 3 }}\nvar s = Point {{ x: 9, y: 2 }}\nprint(p == q)\nprint(p == r)\nprint(p == s)\nprint(p != r)\nprint(p != q)\n",
            STRUCT_POINT
        ),
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "true\nfalse\nfalse\ntrue\nfalse\n");
}

#[test]
fn struct_equality_float_field_and_last_field_under_qemu() {
    let Some(out) = stdout(
        "arm_struct_eq_float",
        "struct Point {\n    x: Int\n    y: Float\n}\nvar p = Point { x: 1, y: 2.0 }\nvar q = Point { x: 1, y: 2.0 }\nvar r = Point { x: 1, y: 3.0 }\nprint(p == q)\nprint(p == r)\nprint(p != r)\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "true\nfalse\ntrue\n");
}

#[test]
fn struct_equality_string_field_by_value_under_qemu() {
    let Some(out) = stdout(
        "arm_struct_eq_str",
        "struct Tag {\n    label: String\n    n: Int\n}\nvar a = Tag { label: \"hi\", n: 1 }\nvar b = Tag { label: \"h\" + \"i\", n: 1 }\nvar c = Tag { label: \"bye\", n: 1 }\nprint(a == b)\nprint(a == c)\nprint(a != c)\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "true\nfalse\ntrue\n");
}

#[test]
fn struct_equality_nan_float_field_under_qemu() {
    let Some(out) = stdout(
        "arm_struct_eq_nan",
        "struct Point {\n    x: Int\n    y: Float\n}\nvar nan = 0.0 / 0.0\nvar p = Point { x: 1, y: nan }\nprint(p == p)\nprint(p != p)\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "false\ntrue\n");
}

#[test]
fn struct_equality_literal_operands_under_qemu() {
    let Some(out) = stdout(
        "arm_struct_eq_lit",
        &format!(
            "{}var p = Point {{ x: 1, y: 2 }}\nprint(Point {{ x: 1, y: 2 }} == p)\nprint(Point {{ x: 1, y: 9 }} == p)\n",
            STRUCT_POINT
        ),
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "true\nfalse\n");
}

#[test]
fn ui_calculator_under_qemu() {
    let Some(out) = run_arm_ui(
        "ui_calculator",
        UI_CALCULATOR,
        "click 7\nclick +\nclick 8\nclick =\nclick C\nclick 9\nclick *\nclick 6\nclick =\nclick 8\nclick /\nclick 2\nclick =\nclick 5\nclick /\nclick 0\nclick =\nquit\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert!(
        out.status.success(),
        "calculator exited with {:?}, stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let snapshots: Vec<&str> = stdout.split("Window Calculator size=320x420").collect();
    assert_eq!(snapshots.len(), 19, "expected 18 snapshots, got:\n{}", stdout);
    assert!(snapshots[5].contains("Text 15"), "7 + 8:\n{}", stdout);
    assert!(snapshots[10].contains("Text 54"), "9 * 6:\n{}", stdout);
    assert!(snapshots[14].contains("Text 4"), "8 / 2:\n{}", stdout);
    assert!(snapshots[18].contains("Text 0"), "5 / 0 guard:\n{}", stdout);
}

// ---- Array refcounting (Phase 1 fix 4) ----
// Mirrors the new tests in tests/memory_test.rs: arrays are
// reference-counted like strings and structs, so aliasing, action
// arguments, returns, literal temporaries, string elements and nested
// arrays all stay alive exactly as long as they are referenced, and a
// loop that rebuilds an array every iteration does not leak. A full
// 1M-iteration RSS check under QEMU would be slow, so the leak loop
// runs with a small iteration count here and the release helpers and
// call sites are asserted on the emitted assembly instead.

#[test]
fn array_release_helpers_emitted() {
    let out = asm("var a = [1, 2, 3]\nprint(a[0])\n");
    for want in [
        "__nexa_release_array_Int:",
        "bl __nexa_release_array_Int",
        // A fresh literal starts at refcount 1.
        "mov x9, #1\n    str x9, [x0, #16]",
    ] {
        assert!(out.contains(want), "expected {}, got:\n{}", want, out);
    }
    // String elements get their own helper (which releases each
    // element), and nested arrays close under nesting.
    let out = asm("var s = [\"a\", \"b\"]\nvar m = [[1, 2], [3, 4]]\nprint(s[0])\nprint(m[0][1])\n");
    for want in [
        "__nexa_release_array_String:",
        "__nexa_release_array_Array_Int:",
        "__nexa_release_array_Int:",
        "bl __nexa_release_array_String",
        "bl __nexa_release_array_Array_Int",
        // The outer helper releases its inner arrays with the inner helper.
        "bl __nexa_release_array_Int",
        // Borrowed string elements are retained into the literal.
        "bl __nexa_retain",
    ] {
        assert!(out.contains(want), "expected {}, got:\n{}", want, out);
    }
    // A float-element helper needs no per-element loop, just the free.
    let out = asm("var f = [1.0, 2.0]\nprint(f[1])\n");
    assert!(
        out.contains("__nexa_release_array_Float:"),
        "expected a Float array helper, got:\n{}",
        out
    );
}

#[test]
fn array_alias_survives_reassign_under_qemu() {
    let Some(out) = stdout(
        "arm_array_alias",
        "var a = [1, 2, 3]\nlet b = a\na = [9, 9]\nprint(a[0])\nprint(b[0])\nprint(b[1])\nprint(b[2])\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "9\n1\n2\n3\n");
}

#[test]
fn array_action_arg_survives_under_qemu() {
    let Some(out) = stdout(
        "arm_array_arg",
        "action show(arr) {\n    print(arr[0])\n    print(len(arr))\n}\nvar a = [7, 8]\nshow(a)\nprint(a[0])\nprint(a[1])\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "7\n2\n7\n8\n");
}

#[test]
fn array_return_from_action_under_qemu() {
    let Some(out) = stdout(
        "arm_array_return",
        "action make(n) {\n    return [n, n + 1]\n}\nvar a = make(5)\nprint(a[0])\nprint(a[1])\nprint(len(a))\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "5\n6\n2\n");
}

#[test]
fn array_return_borrowed_under_qemu() {
    let Some(out) = stdout(
        "arm_array_return_borrowed",
        "action ident(arr) {\n    return arr\n}\nvar a = [3, 4]\nvar b = ident(a)\nprint(b[0])\nprint(a[0])\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "3\n3\n");
}

#[test]
fn array_literal_index_and_len_under_qemu() {
    let Some(out) = stdout(
        "arm_array_lit_temp",
        "print([10, 20][1])\nprint(len([5, 6, 7, 8]))\nprint([1, 2][0])\nprint([1.5, 2.5][1])\nprint(len([1.0, 2.0, 3.0]))\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "20\n4\n1\n2.5\n3\n");
}

#[test]
fn array_of_strings_aliasing_under_qemu() {
    let Some(out) = stdout(
        "arm_array_str",
        "var s = [\"hello\", \"world\"]\nlet t = s\ns[0] = \"bye\"\nprint(s[0])\nprint(t[0])\nprint(t[1])\nprint(len(s))\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "bye\nbye\nworld\n2\n");
}

#[test]
fn array_of_strings_freed_with_array_under_qemu() {
    let Some(out) = stdout(
        "arm_array_str_loop",
        "var a = [\"x\"]\nvar i = 0\nwhile i < 1000 {\n    a = [\"chunk-\" + \"0123456789\"]\n    i = i + 1\n}\nprint(a[0])\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "chunk-0123456789\n");
}

#[test]
fn array_of_arrays_under_qemu() {
    let Some(out) = stdout(
        "arm_array_nested",
        "var m = [[1, 2], [3, 4]]\nprint(m[0][1])\nprint(m[1][0])\nprint(len(m))\nprint(len(m[0]))\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "2\n3\n2\n2\n");
}

#[test]
fn array_element_self_assign_under_qemu() {
    let Some(out) = stdout(
        "arm_array_self_elem",
        "var a = [\"keep\", \"other\"]\na[0] = a[0]\nprint(a[0])\nprint(a[1])\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "keep\nother\n");
}

#[test]
fn array_loop_rebuild_under_qemu() {
    // Small-iteration version of the leak loop: each iteration builds
    // a fresh array and discards the old one, so the last value must
    // be the final iteration's. (The matching 1M-iteration RSS check
    // runs natively in tests/memory_test.rs; under QEMU the release
    // helpers and call sites are asserted in
    // array_release_helpers_emitted instead.)
    let Some(out) = stdout(
        "arm_array_loop",
        "var a = [0]\nvar i = 0\nwhile i < 1000 {\n    a = [i, i + 1, i + 2, i + 3]\n    i = i + 1\n}\nprint(a[0])\nprint(a[3])\nprint(\"done\")\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "999\n1002\ndone\n");
    let asm_out = asm(
        "var a = [0]\nvar i = 0\nwhile i < 1000 {\n    a = [i, i + 1, i + 2, i + 3]\n    i = i + 1\n}\nprint(a[0])\n",
    );
    assert!(
        asm_out.contains("bl __nexa_release_array_Int"),
        "expected the reassign release in the loop, got:\n{}",
        asm_out
    );
}

#[test]
fn array_literal_element_is_owned_under_qemu() {
    // A heap element loaded out of a fresh array literal is owned by
    // the caller: the literal is released right after the load, so the
    // element is retained first (otherwise the release would free the
    // value being used). Mirrors array_literal_element_is_owned in
    // tests/memory_test.rs.
    let Some(out) = stdout(
        "arm_array_lit_elem_owned",
        "print([\"a\" + \"b\", \"c\"][0])\nvar s = [\"a\" + \"b\", \"c\"][0]\nprint(s)\nvar n = [[1, 2], [3, 4]][0]\nprint(n[1])\nprint(len(n))\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "ab\nab\n2\n2\n");
    // The same load in a loop: the freed element block must not be
    // reused out from under the print.
    let Some(out) = stdout(
        "arm_array_lit_elem_loop",
        "var i = 0\nwhile i < 100 {\n    print([\"x\" + \"y\", \"z\"][0])\n    i = i + 1\n}\nprint(\"after\")\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert!(out.ends_with("after\n"));
    assert_eq!(out.lines().filter(|l| *l == "xy").count(), 100);
}

#[test]
fn struct_field_from_literal_is_owned_under_qemu() {
    // A heap field loaded out of a fresh struct literal is owned by
    // the caller: the literal is released right after the load, so the
    // field is retained first. Mirrors
    // struct_field_from_literal_is_owned in tests/struct_test.rs.
    let Some(out) = stdout(
        "arm_field_lit_owned",
        "struct Box {\n    label: String\n}\nprint(Box { label: \"a\" + \"b\" }.label)\nvar s = Box { label: \"a\" + \"b\" }.label\nprint(s)\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "ab\nab\n");
}

// ---- Array append (Phase 1 fix 5) ----
// Mirrors the new tests in tests/memory_test.rs: `append(arr, value)`
// grows an array in place when uniquely owned, reallocates
// (copy-on-write) when shared, retains borrowed heap values, and
// handles float elements, nested arrays and repeated growth past
// capacity. All run for real under QEMU.

#[test]
fn array_append_helpers_emitted() {
    let out = asm("var a = [1, 2, 3]\nappend(a, 4)\nprint(a[3])\n");
    for want in [
        "__nexa_append_array_Int:",
        "bl __nexa_append_array_Int",
        ".Lerr_arr_size:",
        "array append overflow",
    ] {
        assert!(out.contains(want), "expected {}, got:\n{}", want, out);
    }
    // String and nested-array helpers exist too, with a retain loop
    // only for heap element types.
    let out = asm("var s = [\"a\"]\nvar m = [[1]]\nappend(s, \"b\")\nappend(m, [2])\nprint(s[1])\nprint(m[1][0])\n");
    for want in [
        "__nexa_append_array_String:",
        "__nexa_append_array_Array_Int:",
        "bl __nexa_append_array_String",
        "bl __nexa_append_array_Array_Int",
        "bl __nexa_retain",
    ] {
        assert!(out.contains(want), "expected {}, got:\n{}", want, out);
    }
    // A float-element helper needs no per-element retain loop.
    let out = asm("var f = [1.0]\nappend(f, 2.0)\nprint(f[1])\n");
    assert!(
        out.contains("__nexa_append_array_Float:"),
        "expected a Float array helper, got:\n{}",
        out
    );
}

#[test]
fn append_grows_int_array_under_qemu() {
    let Some(out) = stdout(
        "arm_append_int",
        "var a = [1, 2, 3]\nappend(a, 4)\nappend(a, 5)\nprint(len(a))\nprint(a[0])\nprint(a[3])\nprint(a[4])\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "5\n1\n4\n5\n");
}

#[test]
fn append_copy_on_write_shared_array_under_qemu() {
    // `b` aliases `a`; appending to `a` must not change `b` (the array
    // is shared, so append reallocates instead of mutating in place).
    let Some(out) = stdout(
        "arm_append_cow",
        "var a = [1, 2, 3]\nappend(a, 4)\nappend(a, 5)\nvar b = a\nappend(a, 6)\nprint(len(a))\nprint(len(b))\nprint(a[5])\nprint(b[0])\nprint(b[4])\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "6\n5\n6\n1\n5\n");
}

#[test]
fn append_string_elements_and_borrowed_value_under_qemu() {
    // A borrowed string value (a variable) is retained when stored, so
    // reassigning the variable afterwards leaves the element intact.
    let Some(out) = stdout(
        "arm_append_str",
        "var strs = [\"x\"]\nvar s = \"y\"\nappend(strs, s)\ns = \"z\"\nappend(strs, \"w\")\nprint(len(strs))\nprint(strs[0])\nprint(strs[1])\nprint(strs[2])\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "3\nx\ny\nw\n");
}

#[test]
fn append_float_elements_under_qemu() {
    let Some(out) = stdout(
        "arm_append_float",
        "var f = [1.5]\nappend(f, 2.5)\nappend(f, 3.5)\nprint(len(f))\nprint(f[0])\nprint(f[1])\nprint(f[2])\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "3\n1.5\n2.5\n3.5\n");
}

#[test]
fn append_many_times_grows_past_capacity_under_qemu() {
    // 100 appends cross several capacity doublings (16 -> 32 -> 64
    // -> 128); every element must survive the reallocations.
    let Some(out) = stdout(
        "arm_append_loop",
        "var a = [0]\nvar i = 1\nwhile i < 100 {\n    append(a, i)\n    i = i + 1\n}\nprint(len(a))\nprint(a[0])\nprint(a[1])\nprint(a[50])\nprint(a[99])\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "100\n0\n1\n50\n99\n");
}

#[test]
fn append_shared_string_array_keeps_elements_under_qemu() {
    // A shared append reallocates; the new block is an additional
    // owner of the heap elements, so freeing the old block afterwards
    // (and allocating fresh strings over the freed memory) must not
    // disturb the new array's elements.
    let Some(out) = stdout(
        "arm_append_shared_str",
        "var a = [\"a\" + \"lpha\", \"b\" + \"eta\"]\nvar b = a\nappend(a, \"gamma\")\nb = [\"q\"]\nvar i = 0\nwhile i < 50 {\n    var s = \"Z\" + \"ZZZZ\"\n    i = i + 1\n}\nprint(a[0])\nprint(a[1])\nprint(a[2])\nprint(len(a))\nprint(len(b))\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "alpha\nbeta\ngamma\n3\n1\n");
}

#[test]
fn append_nested_arrays_under_qemu() {
    let Some(out) = stdout(
        "arm_append_nested",
        "var m = [[1, 2]]\nappend(m, [3, 4])\nprint(len(m))\nprint(m[0][1])\nprint(m[1][0])\nprint(len(m[1]))\n",
    ) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "2\n2\n3\n2\n");
}

/// `append` rejection cases: the first argument must be an array
/// variable, the value must match the element type, and the result is
/// Void (so it cannot be bound or used in an expression).
fn rejects_append_arm(source: &str) {
    let err = compile_to_assembly_for_target("test.nexa", source, Target::Aarch64)
        .expect_err("expected a semantic error");
    assert!(
        err.kind == "Semantic Error",
        "expected a Semantic Error, got {}: {}",
        err.kind,
        err.message
    );
}

#[test]
fn rejects_append_misuse_under_qemu() {
    rejects_append_arm("var x = 1\nappend(x, 2)\n");
    rejects_append_arm("var a = [1, 2]\nappend(a, \"s\")\n");
    rejects_append_arm("append([1, 2], 3)\n");
    rejects_append_arm("var a = [1, 2]\nappend(a)\n");
    rejects_append_arm("var a = [1, 2]\nlet x = append(a, 3)\nprint(x)\n");
}

#[test]
fn enum_singletons_helpers_and_match_under_qemu() {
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
    let Some(out) = stdout("arm_enum", source) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "Screen.Detail\ntrue\ndetail\nother\n");
}

#[test]
fn enum_payloads_bindings_and_deep_list_under_qemu() {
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
    let Some(out) = stdout("arm_enum_payload", source) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "Shape.Circle(2.0)\ntrue\nhi!\n99999\nList.Nil\n");
}

#[test]
fn generic_option_result_under_qemu() {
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
    let Some(out) = stdout("arm_generic_option_result", source) else {
        eprintln!("no ARM toolchain; skipping");
        return;
    };
    assert_eq!(out, "Result.Ok(data)\nResult.Err(missing)\nOption.None\nOption.Some(Option.Some(x))\ntrue\ndata\n");
}
