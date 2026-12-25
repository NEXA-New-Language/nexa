// Apple Silicon macOS (aarch64) backend: NEXA programs compile to
// Mach-O code and link with Zig's bundled macOS SDK (`zig cc -target
// aarch64-macos.11.0-none`). These tests pin the code shape (the `_`
// symbol prefix, Mach-O sections, `@PAGE`/`@PAGEOFF` addressing,
// callee-saved x19-x28 for integers, d8-d15 for floats) and, more
// importantly, that programs assemble AND link into a valid Mach-O
// 64-bit arm64 executable.
//
// Mach-O binaries CANNOT be run on this Linux machine (no Mac, no macOS
// emulator), so there is no runtime-output check here — the verification
// is the link itself (a misspelled symbol or a bad section would fail
// the link) plus `file` reporting a Mach-O executable.
//
// The Zig toolchain lives in `~/workspace/mac-tools` (Zig 0.17.1,
// extracted, not installed; see that directory's README.md). When it is
// absent the tests print a note and pass vacuously, so the suite stays
// green on machines without the toolchain.
//
// Modeled on tests/macos_test.rs (the Intel macOS backend tests); the
// program sources are the same where they exist, with the x86_64
// asm-shape assertions adapted to the AArch64 forms the backend
// actually emits.
use nexa::{compile_to_assembly_for_target, compile_to_binary_for_target, Target};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn mac_tools() -> Option<PathBuf> {
    let dir = std::env::var("ILICO_MAC_TOOLS")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            std::env::var("HOME")
                .map(|h| PathBuf::from(h).join("workspace/mac-tools"))
                .unwrap_or_else(|_| PathBuf::from("workspace/mac-tools"))
        });
    if dir.join("zig-x86_64-linux-0.17.1/zig").exists() {
        Some(dir)
    } else {
        None
    }
}

fn asm(source: &str) -> String {
    compile_to_assembly_for_target("test.nexa", source, Target::MacosArm)
        .expect("should compile")
}

/// Compile a program to a Mach-O binary and return its path. Returns
/// None when the toolchain is absent.
fn compile_macos_arm(name: &str, source: &str) -> Option<PathBuf> {
    let tools = mac_tools()?;
    let zig = tools.join("zig-x86_64-linux-0.17.1/zig");
    // The env only affects child processes spawned below.
    std::env::set_var(
        "ILICO_MACOS_ARM_CC",
        format!("{} cc -target aarch64-macos.11.0-none", zig.display()),
    );
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir =
        std::env::temp_dir().join(format!("macos-arm-test-{}-{}-{}", name, std::process::id(), n));
    std::fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("program");
    compile_to_binary_for_target(
        &format!("{}.nexa", name),
        source,
        bin.to_str().unwrap(),
        Target::MacosArm,
    )
    .expect("should compile and link");
    Some(bin)
}

/// Assert the binary is a valid Mach-O 64-bit arm64 executable.
fn assert_macho(bin: &PathBuf) {
    let out = Command::new("file")
        .arg(bin)
        .output()
        .expect("file should run");
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        text.contains("Mach-O 64-bit arm64 executable"),
        "expected a Mach-O arm64 executable, got: {}",
        text
    );
}

#[test]
fn asm_uses_macho_conventions() {
    let out = asm("var i = 0\ni = i + 1\nprint(i)\n");
    // Entry point and runtime helpers carry the macOS underscore prefix.
    assert!(out.contains("_main:"), "expected _main, got:\n{}", out);
    assert!(
        out.contains("___nexa_runtime_error"),
        "expected ___nexa_runtime_error, got:\n{}",
        out
    );
    assert!(out.contains("bl _printf"), "expected bl _printf, got:\n{}", out);
    // Mach-O sections, not ELF ones.
    assert!(out.contains(".section __TEXT,__text"), "expected __TEXT,__text, got:\n{}", out);
    assert!(out.contains(".section __TEXT,__const"), "expected __TEXT,__const, got:\n{}", out);
    assert!(out.contains(".section __DATA,__data"), "expected __DATA,__data, got:\n{}", out);
    assert!(!out.contains(".rodata"), "must not contain .rodata, got:\n{}", out);
    assert!(!out.contains("GNU-stack"), "must not contain GNU-stack, got:\n{}", out);
    // No AArch64 Linux addressing (`#:lo12:`) and no unprefixed libc
    // calls: every libc call goes through the macOS underscore name.
    assert!(!out.contains("#:lo12:"), "must not contain #:lo12:, got:\n{}", out);
    for call in [
        "bl printf",
        "bl malloc",
        "bl free",
        "bl memcpy",
        "bl puts",
        "bl snprintf",
        "bl strcmp",
        "bl write",
        "bl exit",
        "bl fmod",
    ] {
        assert!(
            !out.contains(call),
            "must not call unprefixed {}, got:\n{}",
            call,
            out
        );
    }
    // AArch64 macOS addressing: page-relative loads everywhere.
    assert!(out.contains("@PAGE"), "expected @PAGE addressing, got:\n{}", out);
    assert!(out.contains("@PAGEOFF"), "expected @PAGEOFF addressing, got:\n{}", out);
    // A local integer variable lives in a callee-saved register
    // (top-level variables are globals in the global state array).
    let locals = asm("action f() {\n    var i = 0\n    i = i + 1\n    return i\n}\nprint(f())\n");
    assert!(locals.contains("x19"), "expected an x19 register use, got:\n{}", locals);
    // A local float variable lives in a callee-saved float register.
    let floats = asm("action f() {\n    var x = 0.0\n    x = x + 0.5\n    return x\n}\nprint(f())\n");
    assert!(floats.contains("d8"), "expected a d8 register use, got:\n{}", floats);
}

#[test]
fn ui_program_no_longer_panics() {
    // UI programs used to panic ("NEXA UI is not yet supported on
    // macOS"); they now compile — see ui_counter_asm_shape /
    // ui_counter_links below for the shape and link checks.
    let out = asm("app(\"Counter\") {\n    state count = 0\n    Window {\n        title(\"Counter\")\n        Text(count)\n    }\n}\n");
    assert!(out.contains("bl _nexa_ui_init"), "expected bl _nexa_ui_init, got:\n{}", out);
    assert!(out.contains("___nexa_ui_render:"), "expected ___nexa_ui_render, got:\n{}", out);
}

#[test]
fn int_arithmetic_links() {
    let Some(bin) = compile_macos_arm("int_arith", "print(7 + 8)\nprint(9 * 6)\nprint(20 - 4)\nprint(17 / 5)\nprint(17 % 5)\n") else {
        eprintln!("no macOS toolchain; skipping");
        return;
    };
    assert_macho(&bin);
}

#[test]
fn float_loop_links() {
    let Some(bin) = compile_macos_arm(
        "float_loop",
        "var x = 0.0\nvar i = 0\nwhile i < 10 {\n  x = x + 0.5\n  i = i + 1\n}\nprint(x)\nprint(i)\n",
    ) else {
        eprintln!("no macOS toolchain; skipping");
        return;
    };
    assert_macho(&bin);
}

#[test]
fn string_concat_links() {
    let Some(bin) = compile_macos_arm(
        "str_concat",
        "var s = \"hello\"\ns = s + \" world\"\nprint(s)\nprint(len(s))\n",
    ) else {
        eprintln!("no macOS toolchain; skipping");
        return;
    };
    assert_macho(&bin);
}

#[test]
fn action_call_links() {
    let Some(bin) = compile_macos_arm(
        "action_call",
        "action double(n) {\n  return n * 2\n}\nprint(double(21))\n",
    ) else {
        eprintln!("no macOS toolchain; skipping");
        return;
    };
    assert_macho(&bin);
}

#[test]
fn fib_links() {
    let Some(bin) = compile_macos_arm(
        "fib",
        "action fib(n) {\n  if n < 2 {\n    return n\n  }\n  return fib(n - 1) + fib(n - 2)\n}\nprint(fib(10))\n",
    ) else {
        eprintln!("no macOS toolchain; skipping");
        return;
    };
    assert_macho(&bin);
}

// Struct print/compare (Phase 1 fix 3): same shapes as the native
// struct tests, but as link + asm-shape checks — Mach-O binaries
// cannot run on this Linux machine.

const POINT_ALL_FIELDS: &str = "struct Point {\n    x: Int\n    y: Float\n    label: String\n    on: Bool\n}\n";

#[test]
fn struct_print_links() {
    let src = format!(
        "{}var p = Point {{ x: 1, y: 2.0, label: \"hi\", on: true }}\nprint(p)\n",
        POINT_ALL_FIELDS
    );
    let out = asm(&src);
    // One print helper per struct, with the macOS underscore prefix.
    assert!(
        out.contains("___nexa_print_Point:"),
        "expected ___nexa_print_Point, got:\n{}",
        out
    );
    assert!(
        out.contains("bl ___nexa_print_Point"),
        "expected a call to the print helper, got:\n{}",
        out
    );
    // Float fields go through the shared formatter; the helper adds no
    // newline itself, the call site does (putchar '\n').
    assert!(
        out.contains("bl ___nexa_format_float"),
        "expected a format_float call for the float field, got:\n{}",
        out
    );
    assert!(
        out.contains("bl _putchar"),
        "expected putchar for the trailing newline, got:\n{}",
        out
    );
    // The rodata labels the struct code needs.
    assert!(out.contains(".LC_fmt_str:"), "expected .LC_fmt_str, got:\n{}", out);
    assert!(
        out.contains(".LC_fmt_int_plain:"),
        "expected .LC_fmt_int_plain, got:\n{}",
        out
    );
    assert!(
        out.contains(".LC_struct_null:"),
        "expected .LC_struct_null, got:\n{}",
        out
    );
    let Some(bin) = compile_macos_arm("struct_print", &src) else {
        eprintln!("no macOS toolchain; skipping");
        return;
    };
    assert_macho(&bin);
}

#[test]
fn struct_print_nested_links() {
    let src = "struct Point {\n    x: Int\n    y: Int\n}\nstruct Line {\n    a: Point\n    b: Point\n}\nvar p = Point { x: 1, y: 2 }\nvar q = Point { x: 3, y: 4 }\nvar l = Line { a: p, b: q }\nprint(l)\n";
    let out = asm(src);
    assert!(
        out.contains("___nexa_print_Line:"),
        "expected ___nexa_print_Line, got:\n{}",
        out
    );
    assert!(
        out.contains("___nexa_print_Point:"),
        "expected ___nexa_print_Point, got:\n{}",
        out
    );
    // The Line helper recurses into the Point helper.
    assert!(
        out.contains("bl ___nexa_print_Point"),
        "expected the nested print call, got:\n{}",
        out
    );
    let Some(bin) = compile_macos_arm("struct_print_nested", src) else {
        eprintln!("no macOS toolchain; skipping");
        return;
    };
    assert_macho(&bin);
}

#[test]
fn struct_print_literal_links() {
    let src = "struct Point {\n    x: Int\n    y: Float\n}\nprint(Point { x: 5, y: 6.0 })\n";
    let out = asm(src);
    assert!(
        out.contains("bl ___nexa_print_Point"),
        "expected a call to the print helper, got:\n{}",
        out
    );
    // A literal printed directly is an owned temporary: released after
    // the print, with the pointer stashed in 16 bytes of stack (not
    // push/pop) so the stack stays aligned.
    assert!(
        out.contains("bl ___nexa_release_Point"),
        "expected the literal to be released, got:\n{}",
        out
    );
    assert!(
        out.contains("sub sp, sp, #16"),
        "expected a 16-byte stack stash, got:\n{}",
        out
    );
    let Some(bin) = compile_macos_arm("struct_print_literal", src) else {
        eprintln!("no macOS toolchain; skipping");
        return;
    };
    assert_macho(&bin);
}

#[test]
fn struct_equality_links() {
    let src = "struct Point {\n    x: Int\n    y: Int\n}\nvar p = Point { x: 1, y: 2 }\nvar q = Point { x: 1, y: 2 }\nvar r = Point { x: 1, y: 3 }\nprint(p == q)\nprint(p == r)\nprint(p != r)\nprint(p != q)\n";
    let out = asm(src);
    assert!(
        out.contains("___nexa_struct_eq_Point:"),
        "expected ___nexa_struct_eq_Point, got:\n{}",
        out
    );
    assert!(
        out.contains("bl ___nexa_struct_eq_Point"),
        "expected a call to the eq helper, got:\n{}",
        out
    );
    // `!=` inverts the helper's 1/0 result.
    assert!(
        out.contains("eor x0, x0, #1"),
        "expected the != inversion, got:\n{}",
        out
    );
    let Some(bin) = compile_macos_arm("struct_eq", src) else {
        eprintln!("no macOS toolchain; skipping");
        return;
    };
    assert_macho(&bin);
}

#[test]
fn struct_equality_float_and_string_fields_links() {
    let src = "struct Point {\n    x: Int\n    y: Float\n}\nstruct Tag {\n    label: String\n    n: Int\n}\nvar p = Point { x: 1, y: 2.0 }\nvar q = Point { x: 1, y: 2.0 }\nvar r = Point { x: 1, y: 3.0 }\nprint(p == q)\nprint(p == r)\nvar nan = 0.0 / 0.0\nvar pn = Point { x: 1, y: nan }\nprint(pn == pn)\nvar a = Tag { label: \"hi\", n: 1 }\nvar b = Tag { label: \"h\" + \"i\", n: 1 }\nprint(a == b)\n";
    let out = asm(src);
    // Float fields compare with fcmp plus the overflow-flag check, so
    // NaN never equals itself.
    assert!(
        out.contains("fcmp d0, d1"),
        "expected fcmp for the float field, got:\n{}",
        out
    );
    assert!(
        out.contains("b.vs .Leq_Point_false"),
        "expected the NaN overflow-flag check, got:\n{}",
        out
    );
    // String fields compare by content through the string helper.
    assert!(
        out.contains("bl ___nexa_str_eq"),
        "expected a string-field comparison, got:\n{}",
        out
    );
    let Some(bin) = compile_macos_arm("struct_eq_fields", src) else {
        eprintln!("no macOS toolchain; skipping");
        return;
    };
    assert_macho(&bin);
}

#[test]
fn struct_equality_literal_operands_links() {
    let src = "struct Point {\n    x: Int\n    y: Int\n}\nvar p = Point { x: 1, y: 2 }\nprint(Point { x: 1, y: 2 } == p)\nprint(Point { x: 1, y: 9 } == p)\n";
    let out = asm(src);
    assert!(
        out.contains("bl ___nexa_struct_eq_Point"),
        "expected a call to the eq helper, got:\n{}",
        out
    );
    // Struct literals as comparison operands are owned temporaries and
    // are released after the comparison.
    assert!(
        out.contains("bl ___nexa_release_Point"),
        "expected the literal operands to be released, got:\n{}",
        out
    );
    let Some(bin) = compile_macos_arm("struct_eq_literals", src) else {
        eprintln!("no macOS toolchain; skipping");
        return;
    };
    assert_macho(&bin);
}

// Array refcounting/freeing (Phase 1 fix 4): same programs as the
// native array tests in tests/memory_test.rs, but as link + asm-shape
// checks — Mach-O binaries cannot run on this Linux machine.

#[test]
fn array_alias_reassign_links() {
    let src = "var a = [1, 2, 3]\nlet b = a\na = [9, 9]\nprint(a[0])\nprint(b[0])\nprint(b[1])\nprint(b[2])\n";
    let out = asm(src);
    // One element-aware release helper per element type, macOS-prefixed.
    assert!(
        out.contains("___nexa_release_array_Int:"),
        "expected ___nexa_release_array_Int, got:\n{}",
        out
    );
    // A fresh literal starts at refcount 1, not 0.
    assert!(
        out.contains("mov x9, #1\n    str x9, [x0, #16]"),
        "expected the refcount-1 literal init, got:\n{}",
        out
    );
    // `let b = a` retains the borrowed array; reassigning `a` releases
    // the old array through the element-aware helper.
    assert!(
        out.contains("    bl ___nexa_retain"),
        "expected the alias retain, got:\n{}",
        out
    );
    assert!(
        out.contains("    bl ___nexa_release_array_Int"),
        "expected the reassign release, got:\n{}",
        out
    );
    let Some(bin) = compile_macos_arm("array_alias", src) else {
        eprintln!("no macOS toolchain; skipping");
        return;
    };
    assert_macho(&bin);
}

#[test]
fn array_action_arg_and_return_links() {
    let src = "action show(arr) {\n    print(arr[0])\n    print(len(arr))\n}\naction make(n) {\n    return [n, n + 1]\n}\naction ident(arr) {\n    return arr\n}\nvar a = [7, 8]\nshow(a)\nprint(a[0])\nprint(a[1])\nvar b = make(5)\nprint(b[0])\nprint(b[1])\nvar c = ident(a)\nprint(c[0])\nprint(a[0])\n";
    let out = asm(src);
    assert!(
        out.contains("___nexa_release_array_Int:"),
        "expected ___nexa_release_array_Int, got:\n{}",
        out
    );
    // The call site retains the borrowed argument, and the callee
    // releases its parameter at exit; returning a borrowed array
    // retains it too.
    assert!(
        out.contains("    bl ___nexa_retain"),
        "expected the call-arg / return retains, got:\n{}",
        out
    );
    assert!(
        out.contains("    bl ___nexa_release_array_Int"),
        "expected the callee-exit release, got:\n{}",
        out
    );
    let Some(bin) = compile_macos_arm("array_action", src) else {
        eprintln!("no macOS toolchain; skipping");
        return;
    };
    assert_macho(&bin);
}

#[test]
fn array_literal_index_and_len_links() {
    let src = "print([10, 20][1])\nprint(len([5, 6, 7, 8]))\nprint([1, 2][0])\n";
    let out = asm(src);
    assert!(
        out.contains("___nexa_release_array_Int:"),
        "expected ___nexa_release_array_Int, got:\n{}",
        out
    );
    // Array literals used only as an index/len base are temporaries:
    // released after use.
    assert!(
        out.contains("    bl ___nexa_release_array_Int"),
        "expected the literal temporaries to be released, got:\n{}",
        out
    );
    // `len()` stashes the pointer and length in 16 bytes of stack (not
    // push/pop) so the stack stays aligned for the release call.
    assert!(
        out.contains("sub sp, sp, #16"),
        "expected a 16-byte stack stash in len, got:\n{}",
        out
    );
    let Some(bin) = compile_macos_arm("array_lit_temp", src) else {
        eprintln!("no macOS toolchain; skipping");
        return;
    };
    assert_macho(&bin);
}

#[test]
fn array_of_strings_links() {
    let src = "var s = [\"hello\", \"world\"]\nlet t = s\ns[0] = \"bye\"\nprint(s[0])\nprint(t[0])\nprint(t[1])\nprint(len(s))\n";
    let out = asm(src);
    assert!(
        out.contains("___nexa_release_array_String:"),
        "expected ___nexa_release_array_String, got:\n{}",
        out
    );
    // The String-element helper loops and releases each element with
    // the plain string release.
    let helper = out
        .split("___nexa_release_array_String:")
        .nth(1)
        .unwrap()
        .split(".globl")
        .next()
        .unwrap();
    assert!(
        helper.contains(".Lrelarr_String_loop:"),
        "expected the element loop in the helper, got:\n{}",
        out
    );
    assert!(
        helper.contains("    bl ___nexa_release\n"),
        "expected the helper to release string elements, got:\n{}",
        out
    );
    // Replacing an element retains the new string first, then releases
    // the old one.
    assert!(
        out.contains("    bl ___nexa_retain"),
        "expected the element-store retain, got:\n{}",
        out
    );
    assert!(
        out.contains("    bl ___nexa_release\n"),
        "expected the old-element release, got:\n{}",
        out
    );
    let Some(bin) = compile_macos_arm("array_str", src) else {
        eprintln!("no macOS toolchain; skipping");
        return;
    };
    assert_macho(&bin);
}

#[test]
fn array_of_arrays_links() {
    let src = "var m = [[1, 2], [3, 4]]\nprint(m[0][1])\nprint(m[1][0])\nprint(len(m))\nprint(len(m[0]))\n";
    let out = asm(src);
    // Nested arrays need both helpers: the outer one and the inner one
    // it releases its elements with.
    assert!(
        out.contains("___nexa_release_array_Array_Int:"),
        "expected ___nexa_release_array_Array_Int, got:\n{}",
        out
    );
    assert!(
        out.contains("___nexa_release_array_Int:"),
        "expected ___nexa_release_array_Int, got:\n{}",
        out
    );
    let helper = out
        .split("___nexa_release_array_Array_Int:")
        .nth(1)
        .unwrap()
        .split(".globl")
        .next()
        .unwrap();
    assert!(
        helper.contains("    bl ___nexa_release_array_Int"),
        "expected the outer helper to release inner arrays, got:\n{}",
        out
    );
    // The inner literals are fresh/owned, so they are transferred into
    // the outer array as-is (no retain); each starts at refcount 1 and
    // the outer helper frees them when the outer array is freed.
    assert!(
        out.contains("mov x9, #1\n    str x9, [x0, #16]"),
        "expected the refcount-1 literal inits, got:\n{}",
        out
    );
    let Some(bin) = compile_macos_arm("array_nested", src) else {
        eprintln!("no macOS toolchain; skipping");
        return;
    };
    assert_macho(&bin);
}

#[test]
fn array_element_self_assign_links() {
    let src = "var a = [\"keep\", \"other\"]\na[0] = a[0]\nprint(a[0])\nprint(a[1])\n";
    let out = asm(src);
    // `a[0] = a[0]` retains the new value before releasing the old
    // element, so the element survives its own replacement.
    assert!(
        out.contains("    bl ___nexa_retain"),
        "expected the self-assign retain, got:\n{}",
        out
    );
    assert!(
        out.contains("    bl ___nexa_release\n"),
        "expected the old-element release, got:\n{}",
        out
    );
    let Some(bin) = compile_macos_arm("array_self_elem", src) else {
        eprintln!("no macOS toolchain; skipping");
        return;
    };
    assert_macho(&bin);
}

#[test]
fn array_leak_loop_shape_links() {
    // The 1M-allocation loop program: each fresh array is released when
    // the slot is reassigned, so the loop stays bounded (verified
    // natively in tests/memory_test.rs; here the shape is pinned and
    // the program must link).
    let src = "var a = [0]\nvar i = 0\nwhile i < 1000000 {\n    a = [i, i + 1, i + 2, i + 3]\n    i = i + 1\n}\nprint(\"done\")\n";
    let out = asm(src);
    assert!(
        out.contains("___nexa_release_array_Int:"),
        "expected ___nexa_release_array_Int, got:\n{}",
        out
    );
    assert!(
        out.contains("    bl ___nexa_release_array_Int"),
        "expected the per-iteration release, got:\n{}",
        out
    );
    let Some(bin) = compile_macos_arm("array_leak_loop", src) else {
        eprintln!("no macOS toolchain; skipping");
        return;
    };
    assert_macho(&bin);
}

#[test]
fn float_format_helper_shape() {
    // Fix 1's print_float is now a shared formatter plus a thin
    // wrapper: the wrapper formats into a stack buffer, then puts it.
    let out = asm("print(2.0)\n");
    assert!(
        out.contains("___nexa_format_float:"),
        "expected ___nexa_format_float, got:\n{}",
        out
    );
    assert!(
        out.contains("    bl ___nexa_format_float"),
        "expected the print wrapper to call the formatter, got:\n{}",
        out
    );
    assert!(
        out.contains("    bl _snprintf"),
        "expected snprintf inside the formatter, got:\n{}",
        out
    );
}

// Heap values loaded out of a fresh container literal (Phase 1 fix 4
// follow-up): same programs as `array_literal_element_is_owned` in
// tests/memory_test.rs and `struct_field_from_literal_is_owned` in
// tests/struct_test.rs, but as link + asm-shape checks — Mach-O
// binaries cannot run on this Linux machine.

#[test]
fn array_literal_element_is_owned_links() {
    // Same source as the native test.
    let src = "print([\"a\" + \"b\", \"c\"][0])\nvar s = [\"a\" + \"b\", \"c\"][0]\nprint(s)\nvar n = [[1, 2], [3, 4]][0]\nprint(n[1])\nprint(len(n))\n";
    let out = asm(src);
    // The string element is retained before the fresh array literal is
    // released: the retain is the first retain in the program (the
    // literal build retains nothing — both elements are fresh/owned or
    // immortal) and the first array release is that base release.
    // (The indented form avoids matching the `.globl ___nexa_retain`
    // declaration line, which contains the same substring.)
    let retain = out.find("    bl ___nexa_retain").expect("a retain");
    let release = out
        .find("    bl ___nexa_release_array_String")
        .expect("the base release");
    assert!(
        retain < release,
        "expected the element retain before the base release, got:\n{}",
        out
    );
    // The loaded string is owned, so printing it directly releases it
    // afterwards instead of leaking it.
    assert!(
        out.contains("    bl ___nexa_release\n"),
        "expected the loaded string to be released after print, got:\n{}",
        out
    );
    // The nested-array load, in isolation: the inner array is retained
    // before the fresh outer literal is released.
    let nested = asm("var n = [[1, 2], [3, 4]][0]\nprint(n[1])\nprint(len(n))\n");
    let retain = nested.find("    bl ___nexa_retain").expect("a retain");
    let release = nested
        .find("    bl ___nexa_release_array_Array_Int")
        .expect("the outer base release");
    assert!(
        retain < release,
        "expected the inner-array retain before the outer release, got:\n{}",
        nested
    );
    // A value-typed element needs no retain at all.
    let ints = asm("print([10, 20][1])\n");
    assert!(
        !ints.contains("    bl ___nexa_retain"),
        "expected no retain for an Int element, got:\n{}",
        ints
    );
    let Some(bin) = compile_macos_arm("array_lit_elem_owned", src) else {
        eprintln!("no macOS toolchain; skipping");
        return;
    };
    assert_macho(&bin);
}

#[test]
fn struct_field_from_literal_is_owned_links() {
    // Same source as the native test.
    let src = "struct Box {\n    label: String\n}\nprint(Box { label: \"a\" + \"b\" }.label)\nvar s = Box { label: \"a\" + \"b\" }.label\nprint(s)\n";
    let out = asm(src);
    // The label is retained before the fresh struct literal is released:
    // the retain is the first retain in the program (the literal build
    // retains nothing — the field is a fresh concatenation) and the
    // first struct release is that base release.
    let retain = out.find("    bl ___nexa_retain").expect("a retain");
    let release = out
        .find("    bl ___nexa_release_Box")
        .expect("the base release");
    assert!(
        retain < release,
        "expected the field retain before the base release, got:\n{}",
        out
    );
    // The loaded string is owned, so printing it directly releases it
    // afterwards instead of leaking it.
    assert!(
        out.contains("    bl ___nexa_release\n"),
        "expected the loaded string to be released after print, got:\n{}",
        out
    );
    // A value-typed field needs no retain at all.
    let floats = asm("struct P {\n    x: Float\n}\nprint(P { x: 1.5 }.x)\n");
    assert!(
        !floats.contains("    bl ___nexa_retain"),
        "expected no retain for a Float field, got:\n{}",
        floats
    );
    let Some(bin) = compile_macos_arm("field_lit_owned", src) else {
        eprintln!("no macOS toolchain; skipping");
        return;
    };
    assert_macho(&bin);
}

// `append` (fix 5): same programs as the native `append_*` tests in
// tests/memory_test.rs, but as link + asm-shape checks — Mach-O
// binaries cannot run on this Linux machine.

/// The append helper body for `elem`, cut off at the next `.globl`.
fn append_helper<'a>(out: &'a str, elem: &str) -> &'a str {
    out.split(&format!("___nexa_append_array_{}:", elem))
        .nth(1)
        .unwrap()
        .split(".globl")
        .next()
        .unwrap()
}

#[test]
fn append_grows_int_array_links() {
    // Same source as the native test.
    let src = "var a = [1, 2, 3]\nappend(a, 4)\nappend(a, 5)\nprint(len(a))\nprint(a[0])\nprint(a[3])\nprint(a[4])\n";
    let out = asm(src);
    assert!(
        out.contains("___nexa_append_array_Int:"),
        "expected ___nexa_append_array_Int, got:\n{}",
        out
    );
    assert!(
        out.contains("    bl ___nexa_append_array_Int"),
        "expected the append call, got:\n{}",
        out
    );
    // The helper grows with the Mach-O libc names, not the ELF ones.
    let helper = append_helper(&out, "Int");
    assert!(
        helper.contains("    bl _malloc"),
        "expected _malloc in the helper, got:\n{}",
        out
    );
    assert!(
        helper.contains("    bl _memcpy"),
        "expected _memcpy in the helper, got:\n{}",
        out
    );
    assert!(
        helper.contains("    bl _free"),
        "expected _free in the helper, got:\n{}",
        out
    );
    assert!(
        !out.contains("    bl malloc\n")
            && !out.contains("    bl memcpy\n")
            && !out.contains("    bl free\n"),
        "must not call unprefixed libc names, got:\n{}",
        out
    );
    // The prologue saves the frame pointer and the callee-saved
    // registers the helper uses, in pairs with stp.
    assert!(
        helper.contains(
            "    stp x29, x30, [sp, #-16]!\n    mov x29, sp\n    stp x19, x20, [sp, #-16]!\n    stp x21, x22, [sp, #-16]!\n    stp x23, x24, [sp, #-16]!\n"
        ),
        "expected the stp prologue, got:\n{}",
        out
    );
    // The in-place path stores the value and bumps the length.
    assert!(
        helper.contains("    str x20, [x19, x21, lsl #3]\n"),
        "expected the in-place store, got:\n{}",
        out
    );
    assert!(
        helper.contains("    add x21, x21, #1\n    str x21, [x19, #-24]\n"),
        "expected the in-place length bump, got:\n{}",
        out
    );
    // Overflow traps with the array-size message.
    assert!(
        out.contains(".Lerr_arr_size:"),
        "expected .Lerr_arr_size, got:\n{}",
        out
    );
    assert!(
        out.contains("array append overflow"),
        "expected the append overflow message, got:\n{}",
        out
    );
    assert!(
        helper.contains("    mov x1, x25\n"),
        "expected the trap location passed to runtime_error, got:\n{}",
        out
    );
    // LLVM's Mach-O assembler rejects a `#` comment line starting
    // with the word `error`; no emitted comment may do that.
    assert!(
        !out.contains("# error"),
        "must not contain a `# error` comment, got:\n{}",
        out
    );
    let Some(bin) = compile_macos_arm("append_int", src) else {
        eprintln!("no macOS toolchain; skipping");
        return;
    };
    assert_macho(&bin);
}

#[test]
fn append_copy_on_write_shared_array_links() {
    // Same source as the native test: `b` aliases `a`; appending to
    // `a` must not change `b` (the array is shared, so append
    // reallocates instead of mutating in place).
    let src = "var a = [1, 2, 3]\nappend(a, 4)\nappend(a, 5)\nvar b = a\nappend(a, 6)\nprint(len(a))\nprint(len(b))\nprint(a[5])\nprint(b[0])\nprint(b[4])\n";
    let out = asm(src);
    assert!(
        out.contains("___nexa_append_array_Int:"),
        "expected ___nexa_append_array_Int, got:\n{}",
        out
    );
    let helper = append_helper(&out, "Int");
    // The grow path branches on the refcount: a shared array takes the
    // shared path, which decrements the old refcount instead of
    // freeing the old block.
    assert!(
        helper.contains("    ldr x9, [x19, #-8]\n    cmp x9, #1\n"),
        "expected the refcount check, got:\n{}",
        out
    );
    assert!(
        helper.contains(".Lappend_Int_shared:"),
        "expected the shared path, got:\n{}",
        out
    );
    assert!(
        helper.contains("    sub x9, x9, #1\n    str x9, [x19, #-8]\n"),
        "expected the shared-path refcount decrement, got:\n{}",
        out
    );
    // The helper returns the (possibly new) pointer and the call site
    // stores it back into the slot with a plain store.
    assert!(
        helper.contains("    add x0, x23, #24\n"),
        "expected the new-pointer return, got:\n{}",
        out
    );
    let Some(bin) = compile_macos_arm("append_cow", src) else {
        eprintln!("no macOS toolchain; skipping");
        return;
    };
    assert_macho(&bin);
}

#[test]
fn append_string_elements_and_borrowed_value_links() {
    // Same source as the native test: a borrowed string value (a
    // variable) is retained when stored, so reassigning the variable
    // afterwards leaves the element intact.
    let src = "var strs = [\"x\"]\nvar s = \"y\"\nappend(strs, s)\ns = \"z\"\nappend(strs, \"w\")\nprint(len(strs))\nprint(strs[0])\nprint(strs[1])\nprint(strs[2])\n";
    let out = asm(src);
    assert!(
        out.contains("___nexa_append_array_String:"),
        "expected ___nexa_append_array_String, got:\n{}",
        out
    );
    assert!(
        out.contains("    bl ___nexa_append_array_String"),
        "expected the append call, got:\n{}",
        out
    );
    let helper = append_helper(&out, "String");
    // The shared path retains each copied heap element (the new block
    // is an additional owner).
    assert!(
        helper.contains(".Lappend_String_retain:"),
        "expected the shared-path retain loop, got:\n{}",
        out
    );
    assert!(
        helper.contains("    bl ___nexa_retain\n"),
        "expected the helper to retain copied elements, got:\n{}",
        out
    );
    // The call site retains the borrowed value before the call; the
    // retain comes before the append call in the program body.
    let main = out.split("_main:").nth(1).unwrap();
    let retain = main.find("    bl ___nexa_retain").expect("a retain");
    let call = main
        .find("    bl ___nexa_append_array_String")
        .expect("the append call");
    assert!(
        retain < call,
        "expected the borrowed-value retain before the append call, got:\n{}",
        out
    );
    let Some(bin) = compile_macos_arm("append_str", src) else {
        eprintln!("no macOS toolchain; skipping");
        return;
    };
    assert_macho(&bin);
}

#[test]
fn append_float_elements_links() {
    // Same source as the native test.
    let src = "var f = [1.5]\nappend(f, 2.5)\nappend(f, 3.5)\nprint(len(f))\nprint(f[0])\nprint(f[1])\nprint(f[2])\n";
    let out = asm(src);
    assert!(
        out.contains("___nexa_append_array_Float:"),
        "expected ___nexa_append_array_Float, got:\n{}",
        out
    );
    // A Float value travels by its bits in x1.
    assert!(
        out.contains("    fmov x1, d0\n    bl ___nexa_append_array_Float"),
        "expected the float-bits move into x1, got:\n{}",
        out
    );
    let Some(bin) = compile_macos_arm("append_float", src) else {
        eprintln!("no macOS toolchain; skipping");
        return;
    };
    assert_macho(&bin);
}

#[test]
fn append_many_times_grows_past_capacity_links() {
    // Same source as the native test: 100 appends cross several
    // capacity doublings (16 -> 32 -> 64 -> 128).
    let src = "var a = [0]\nvar i = 1\nwhile i < 100 {\n    append(a, i)\n    i = i + 1\n}\nprint(len(a))\nprint(a[0])\nprint(a[1])\nprint(a[50])\nprint(a[99])\n";
    let out = asm(src);
    assert!(
        out.contains("___nexa_append_array_Int:"),
        "expected ___nexa_append_array_Int, got:\n{}",
        out
    );
    let helper = append_helper(&out, "Int");
    // Capacity doubles, with a minimum of 16.
    assert!(
        helper.contains("    lsl x24, x22, #1\n"),
        "expected the capacity doubling, got:\n{}",
        out
    );
    assert!(
        helper.contains("    cmp x24, #16\n"),
        "expected the minimum-capacity check, got:\n{}",
        out
    );
    let Some(bin) = compile_macos_arm("append_loop", src) else {
        eprintln!("no macOS toolchain; skipping");
        return;
    };
    assert_macho(&bin);
}

#[test]
fn append_shared_string_array_keeps_elements_links() {
    // Same source as the native test: a shared append reallocates; the
    // new block is an additional owner of the heap elements, so freeing
    // the old block afterwards must not disturb the new array's
    // elements.
    let src = "var a = [\"a\" + \"lpha\", \"b\" + \"eta\"]\nvar b = a\nappend(a, \"gamma\")\nb = [\"q\"]\nvar i = 0\nwhile i < 50 {\n    var s = \"Z\" + \"ZZZZ\"\n    i = i + 1\n}\nprint(a[0])\nprint(a[1])\nprint(a[2])\nprint(len(a))\nprint(len(b))\n";
    let out = asm(src);
    let helper = append_helper(&out, "String");
    assert!(
        helper.contains(".Lappend_String_retain:"),
        "expected the shared-path retain loop, got:\n{}",
        out
    );
    assert!(
        helper.contains("    ldr x0, [x9, x22, lsl #3]\n"),
        "expected the retain loop to read from the new block, got:\n{}",
        out
    );
    let Some(bin) = compile_macos_arm("append_shared_str", src) else {
        eprintln!("no macOS toolchain; skipping");
        return;
    };
    assert_macho(&bin);
}

#[test]
fn append_nested_arrays_links() {
    // Same source as the native test.
    let src = "var m = [[1, 2]]\nappend(m, [3, 4])\nprint(len(m))\nprint(m[0][1])\nprint(m[1][0])\nprint(len(m[1]))\n";
    let out = asm(src);
    // Nested arrays need both helpers: the outer one and the inner one
    // (closed under nesting, as with the release helpers).
    assert!(
        out.contains("___nexa_append_array_Array_Int:"),
        "expected ___nexa_append_array_Array_Int, got:\n{}",
        out
    );
    assert!(
        out.contains("___nexa_append_array_Int:"),
        "expected ___nexa_append_array_Int, got:\n{}",
        out
    );
    let outer = append_helper(&out, "Array_Int");
    // The outer helper's shared path retains the copied inner arrays.
    assert!(
        outer.contains(".Lappend_Array_Int_retain:"),
        "expected the outer retain loop, got:\n{}",
        out
    );
    assert!(
        outer.contains("    bl ___nexa_retain\n"),
        "expected the outer helper to retain copied arrays, got:\n{}",
        out
    );
    let Some(bin) = compile_macos_arm("append_nested", src) else {
        eprintln!("no macOS toolchain; skipping");
        return;
    };
    assert_macho(&bin);
}

/// `append` rejection cases: the first argument must be an array
/// variable, the value must match the element type, and the result is
/// Void (so it cannot be bound or used in an expression). Same cases
/// as `rejects_append_misuse` in tests/memory_test.rs.
fn rejects_append(name: &str, source: &str) {
    let err = compile_to_assembly_for_target(&format!("{}.nexa", name), source, Target::MacosArm)
        .expect_err("expected a semantic error");
    assert!(
        err.kind == "Semantic Error",
        "expected a Semantic Error, got {}: {}",
        err.kind,
        err.message
    );
}

#[test]
fn rejects_append_misuse_links() {
    rejects_append("append_non_array", "var x = 1\nappend(x, 2)\n");
    rejects_append(
        "append_wrong_element_type",
        "var a = [1, 2]\nappend(a, \"s\")\n",
    );
    rejects_append("append_non_variable", "append([1, 2], 3)\n");
    rejects_append("append_wrong_arg_count", "var a = [1, 2]\nappend(a)\n");
    rejects_append(
        "append_result_is_void",
        "var a = [1, 2]\nlet x = append(a, 3)\nprint(x)\n",
    );
}

// Action inlining (Phase 1 fix 6): same shape as
// `inlined_call_emits_no_call` in tests/inlining_test.rs, but for the
// AArch64 macOS backend — an inlined call must leave no `bl` behind
// (the action's function is still emitted, as dead code, so the
// assertions target the `bl`, not the label).

#[test]
fn inlining_shape_links() {
    let src = "action double(n) {\n    return n * 2\n}\naction add(a, b) {\n    return a + b\n}\nprint(double(21))\nprint(add(3, 4))\n";
    let out = asm(src);
    assert!(
        !out.contains("    bl ___nexa_action_double"),
        "double() call was not inlined:\n{}",
        out
    );
    assert!(
        !out.contains("    bl ___nexa_action_add"),
        "add() call was not inlined:\n{}",
        out
    );
    // A non-inlinable action (parameters used out of order) still gets
    // a real call.
    let noninlined = asm("action sub_rev(a, b) {\n    return b - a\n}\nprint(sub_rev(10, 3))\n");
    assert!(
        noninlined.contains("    bl ___nexa_action_sub_rev"),
        "sub_rev() must stay a call:\n{}",
        noninlined
    );
    let Some(bin) = compile_macos_arm("inline_shape", src) else {
        eprintln!("no macOS toolchain; skipping");
        return;
    };
    assert_macho(&bin);
}

// NEXA UI on Apple Silicon: `app {...}` programs compile to Mach-O
// instead of panicking, with the same runtime interface as the AArch64
// Linux backend but Mach-O symbols (`_nexa_ui_*`, `___nexa_ui_*`) and
// `@PAGE`/`@PAGEOFF` addressing. No runtime execution is possible here
// (no Mac, no Apple Silicon emulator); the link plus `file` check is
// the verification.

const UI_COUNTER: &str = include_str!("../examples/ui_counter.nexa");
const UI_FORM: &str = include_str!("../examples/ui_form.nexa");

fn assert_no_unprefixed_ui_calls(out: &str) {
    // Every runtime call must carry the Mach-O underscore prefix; a
    // bare `bl nexa_ui_*` would fail to link.
    assert!(
        !out.contains("bl nexa_ui_"),
        "unprefixed nexa_ui call remains:\n{}",
        out
    );
    assert!(!out.contains("svc"), "must not contain svc, got:\n{}", out);
    // Apple reserves x18; the backend never uses it.
    assert!(!out.contains("x18"), "must not use x18, got:\n{}", out);
}

#[test]
fn ui_counter_asm_shape() {
    let out = asm(UI_COUNTER);
    // Render/handler entry points and the runtime init/run calls.
    assert!(out.contains("bl _nexa_ui_init"), "expected bl _nexa_ui_init, got:\n{}", out);
    assert!(out.contains("bl _nexa_ui_run"), "expected bl _nexa_ui_run, got:\n{}", out);
    assert!(
        out.contains("___nexa_ui_render:"),
        "expected ___nexa_ui_render, got:\n{}",
        out
    );
    // Two buttons, two handlers.
    assert!(
        out.contains("___nexa_ui_handler_0:"),
        "expected ___nexa_ui_handler_0, got:\n{}",
        out
    );
    assert!(
        out.contains("___nexa_ui_handler_1:"),
        "expected ___nexa_ui_handler_1, got:\n{}",
        out
    );
    // State lives in the global bss array, emitted with .zerofill.
    assert!(
        out.contains("___nexa_ui_state"),
        "expected ___nexa_ui_state, got:\n{}",
        out
    );
    assert!(
        out.contains(".section __DATA,__bss"),
        "expected __DATA,__bss section, got:\n{}",
        out
    );
    assert!(
        out.contains(".zerofill __DATA, __bss, ___nexa_ui_state,"),
        "expected .zerofill for ___nexa_ui_state, got:\n{}",
        out
    );
    // Window/text/button runtime calls, Mach-O prefixed.
    for call in [
        "bl _nexa_ui_begin_render",
        "bl _nexa_ui_window",
        "bl _nexa_ui_text_str",
        "bl _nexa_ui_text_int",
        "bl _nexa_ui_button",
        "bl _nexa_ui_begin_layout",
        "bl _nexa_ui_end_layout",
        "bl _nexa_ui_print_nl",
    ] {
        assert!(out.contains(call), "expected {}, got:\n{}", call, out);
    }
    assert_no_unprefixed_ui_calls(&out);
}

#[test]
fn ui_form_asm_shape() {
    let out = asm(UI_FORM);
    // TextField + Checkbox handlers.
    assert!(
        out.contains("___nexa_ui_handler_0:"),
        "expected ___nexa_ui_handler_0, got:\n{}",
        out
    );
    assert!(
        out.contains("___nexa_ui_handler_1:"),
        "expected ___nexa_ui_handler_1, got:\n{}",
        out
    );
    for call in [
        "bl _nexa_ui_textfield",
        "bl _nexa_ui_checkbox",
        "bl _nexa_ui_text_float",
        "bl _nexa_ui_text_bool",
        "bl _nexa_ui_spacer",
        "bl _nexa_ui_divider",
        "bl _nexa_ui_image",
        "bl _nexa_ui_prop_str",
        "bl _nexa_ui_prop_int",
    ] {
        assert!(out.contains(call), "expected {}, got:\n{}", call, out);
    }
    assert_no_unprefixed_ui_calls(&out);
}

const UI_FOREACH_BUTTON_CTX: &str = r#"
app("List") {
    state items = [1, 2, 3]

    Window {
        title("List")
        size(300, 200)

        Column {
            ForEach(x, i in items) {
                Button("Show") {
                    on_click {
                        print(x)
                    }
                }
            }
        }
    }
}
"#;

#[test]
fn ui_foreach_button_ctx_asm_shape() {
    // A Button inside a ForEach template must call nexa_ui_button_ctx
    // (not the plain nexa_ui_button) so the runtime snapshots this
    // row's item/index slots and restores them before the handler runs.
    let out = asm(UI_FOREACH_BUTTON_CTX);
    assert!(
        out.contains("___nexa_ui_foreach_body_0:"),
        "expected ___nexa_ui_foreach_body_0, got:\n{}",
        out
    );
    assert!(
        out.contains("bl _nexa_ui_button_ctx"),
        "expected bl _nexa_ui_button_ctx, got:\n{}",
        out
    );
    assert!(
        !out.contains("bl _nexa_ui_button\n"),
        "must not call the plain nexa_ui_button inside a ForEach template, got:\n{}",
        out
    );
    assert_no_unprefixed_ui_calls(&out);
}

#[test]
fn ui_counter_links() {
    let Some(bin) = compile_macos_arm("ui_counter", UI_COUNTER) else {
        eprintln!("no macOS toolchain; skipping");
        return;
    };
    // The GTK link attempt fails on this machine (Linux .so paths) and
    // the headless fallback is the expected outcome; the check is that
    // a Mach-O binary is produced at all.
    assert_macho(&bin);
}

#[test]
fn enum_singletons_and_helpers_emitted() {
    // Assembly shape only: no macOS machine here to link or run it.
    let out = asm("enum Screen {\n    List\n    Detail\n}\nvar screen = Screen.Detail\nprint(screen)\nprint(screen == Screen.Detail)\nmatch screen {\n    List { print(\"list\") }\n    _ { print(\"other\") }\n}\n");
    for want in [
        "___nexa_enum_Screen_List:",
        "___nexa_enum_Screen_Detail:",
        "___nexa_print_enum_Screen:",
        "___nexa_release_enum_Screen_0:",
    ] {
        assert!(out.contains(want), "expected {}, got:\n{}", want, out);
    }
}

#[test]
fn enum_payload_helpers_emitted() {
    // Assembly shape only: no macOS machine here to link or run it.
    let out = asm("enum Shape {\n    Point\n    Circle(Float)\n    Label(String)\n}\nvar shape = Shape.Circle(2.0)\nprint(shape)\nprint(shape == Shape.Circle(2.0))\nmatch shape {\n    Point { print(\"point\") }\n    Circle(r) { print(r) }\n    Label(text) { print(text) }\n}\n");
    for want in [
        "___nexa_enum_Shape_Point:",
        "___nexa_print_enum_Shape:",
        "___nexa_release_enum_Shape_0:",
        "___nexa_enum_eq_Shape_0:",
    ] {
        assert!(out.contains(want), "expected {}, got:\n{}", want, out);
    }
    // Payload variants are heap blocks, not singletons.
    assert!(!out.contains("___nexa_enum_Shape_Circle:"));
}

#[test]
fn generic_option_result_helpers_emitted() {
    // Assembly shape only: no macOS machine here to link or run it.
    // Each instantiation gets its own helpers and singletons.
    let out = asm("action load(ok) {\n    if ok {\n        return Result.Ok(\"data\")\n    }\n    return Result.Err(\"missing\")\n}\nprint(load(true))\nprint(load(false))\nvar a = Option.Some(1)\na = Option.None\nprint(a)\nprint(Option.Some(Option.Some(\"x\")))\nprint(Option.Some(1) == Option.Some(1))\nmatch load(true) {\n    Ok(text) { print(text) }\n    Err(msg) { print(msg) }\n}\n");
    for want in [
        "___nexa_enum_Option_1_Int_None:",
        "___nexa_print_enum_Option_1_Int:",
        "___nexa_release_enum_Result_2_String_String:",
        "___nexa_enum_eq_Option_1_Int:",
    ] {
        assert!(out.contains(want), "expected {}, got:\n{}", want, out);
    }
    // Payload variants are heap blocks, not singletons, and an
    // unused instantiation emits nothing.
    assert!(!out.contains("___nexa_enum_Option_1_Int_Some:"));
    assert!(!out.contains("___nexa_print_enum_Option_1_Float:"));
}
