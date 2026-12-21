//! Regression tests for the five critical bugs found in the
//! 2026-12-18 audit:
//! 1. A global String/array/struct touched inside an action
//!    segfaulted (the action read main's frame slot offset in its
//!    own frame).
//! 2. Assignment to a global inside an action was silently lost.
//! 3. An empty or comment-only file panicked the compiler.
//! 4. A long expression (5000 terms) overflowed the compiler's
//!    own stack and aborted it.
//! 5. Deep recursion segfaulted with no message.

use nexa::{analyze_source, compile_to_assembly_for_target, compile_to_binary, Target};
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn run_native(name: &str, source: &str) -> Output {
    let dir = PathBuf::from(format!(
        "target/critical-bugs-tests/{}-{}-{}",
        name,
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("program");
    compile_to_binary(&format!("{}.nexa", name), source, bin.to_str().unwrap())
        .unwrap_or_else(|e| panic!("compilation failed for {}:\n{}", name, e));
    let output = Command::new(&bin)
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

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).to_string()
}

// --- Bugs 1 and 2: globals shared between main and actions ---

#[test]
fn global_string_read_inside_action() {
    let out = run_native(
        "global-string",
        r#"
var s = "hello"
action f() { return s }
print(f())
"#,
    );
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert_eq!(stdout(&out), "hello\n");
}

#[test]
fn global_assignment_inside_action_sticks() {
    let out = run_native(
        "global-assign",
        r#"
var count = 10
action inc() { count = count + 1 }
inc()
inc()
print(count)
"#,
    );
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert_eq!(stdout(&out), "12\n");
}

#[test]
fn globals_of_every_type_mutated_inside_action() {
    let out = run_native(
        "globals-all",
        r#"
var i = 1
var x = 1.5
var b = true
var s = "hi"
var xs = [1, 2]
struct Point { px: Int, name: String }
var p = Point { px: 3, name: "pt" }
let fixed = "fixed"
action mutate() {
    i = i + 10
    x = x + 0.5
    b = false
    s = s + "!"
    append(xs, 3)
    xs[0] = 99
    p.px = p.px + 1
    p.name = "moved"
    return fixed
}
print(mutate())
print(i)
print(x)
print(b)
print(s)
print(len(xs))
print(xs[0])
print(xs[2])
print(p.px)
print(p.name)
"#,
    );
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert_eq!(
        stdout(&out),
        "fixed\n11\n2.0\nfalse\nhi!\n3\n99\n3\n4\nmoved\n"
    );
}

#[test]
fn global_heap_value_returned_from_action_survives_reassignment() {
    // The returned reference is retained, so reassigning the global
    // must not free the value the caller still holds (and the
    // caller's release at exit must not double-free).
    let out = run_native(
        "global-alias",
        r#"
var s = "a"
action get() { return s }
var t = get()
s = "b"
print(t)
print(s)
var xs = [1]
action getxs() { return xs }
var ys = getxs()
append(xs, 2)
print(len(ys))
print(len(xs))
"#,
    );
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert_eq!(stdout(&out), "a\nb\n1\n2\n");
}

#[test]
fn global_counter_across_recursive_calls() {
    let out = run_native(
        "global-recursion",
        r#"
var calls = 0
action count_down(n) {
    calls = calls + 1
    if n == 0 { return 0 }
    return count_down(n - 1) + 1
}
print(count_down(100))
print(calls)
"#,
    );
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert_eq!(stdout(&out), "100\n101\n");
}

#[test]
fn every_target_emits_global_storage_and_stack_guard() {
    let source = r#"
var s = "hello"
var count = 0
action f(n) {
    count = count + 1
    if n == 0 { return s }
    return f(n - 1)
}
print(f(3))
print(count)
"#;
    for target in [
        Target::X86_64,
        Target::Aarch64,
        Target::Win64,
        Target::Macos,
        Target::MacosArm,
    ] {
        let asm = compile_to_assembly_for_target("test.nexa", source, target)
            .unwrap_or_else(|e| panic!("{:?} should compile: {}", target, e));
        assert!(
            asm.contains("nexa_ui_state"),
            "{:?} asm has no global storage:\n{}",
            target,
            asm
        );
        assert!(
            asm.contains("nexa_stack_limit") && asm.contains("nexa_init_stack_limit"),
            "{:?} asm has no stack guard:\n{}",
            target,
            asm
        );
        assert!(
            asm.contains("stack overflow (recursion too deep)"),
            "{:?} asm has no stack-overflow message",
            target
        );
    }
}

// --- Bug 3: empty / comment-only programs ---

#[test]
fn empty_program_compiles_and_runs() {
    let out = run_native("empty", "");
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert_eq!(stdout(&out), "");
}

#[test]
fn comment_only_program_compiles_and_runs() {
    let out = run_native("comment-only", "// hello\n\n// world\n");
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert_eq!(stdout(&out), "");
    assert!(analyze_source("test.nexa", "// hello\n").is_ok());
}

// --- Bug 4: long / deeply nested expressions ---

#[test]
fn five_thousand_term_expression_compiles_and_runs() {
    let source = format!("print({})\n", vec!["1"; 5000].join(" + "));
    let out = run_native("long-expr", &source);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert_eq!(stdout(&out), "5000\n");
}

#[test]
fn excessive_nesting_is_a_diagnostic_not_an_abort() {
    let parens = format!("print({}1{})\n", "(".repeat(2000), ")".repeat(2000));
    let err = analyze_source("test.nexa", &parens).unwrap_err();
    assert!(
        err.message.contains("nested too deeply"),
        "unexpected error: {}",
        err.message
    );

    let unary = format!("print({}1)\n", "-".repeat(2000));
    let err = analyze_source("test.nexa", &unary).unwrap_err();
    assert!(
        err.message.contains("nested too deeply"),
        "unexpected error: {}",
        err.message
    );

    // A left-associative chain past the tree-depth bound is also a
    // diagnostic, not a compiler stack overflow.
    let chain = format!("print({})\n", vec!["1"; 20000].join(" + "));
    let err = analyze_source("test.nexa", &chain).unwrap_err();
    assert!(
        err.message.contains("nested too deeply"),
        "unexpected error: {}",
        err.message
    );
}

// --- Bug 5: deep recursion reports instead of segfaulting ---

#[test]
fn deep_recursion_reports_stack_overflow() {
    let out = run_native(
        "deep-recursion",
        r#"
action f(n) {
    if n == 0 { return 0 }
    return f(n - 1) + 1
}
print(f(1000000))
"#,
    );
    // A clean exit(1) with a message, not a signal (segfault).
    assert_eq!(out.status.code(), Some(1), "status: {:?}", out.status);
    assert!(
        stderr(&out).contains("stack overflow"),
        "stderr: {}",
        stderr(&out)
    );
}

#[test]
fn moderately_deep_recursion_still_works() {
    let out = run_native(
        "recursion-100k",
        r#"
action f(n) {
    if n == 0 { return 0 }
    return f(n - 1) + 1
}
print(f(100000))
"#,
    );
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert_eq!(stdout(&out), "100000\n");
}

// --- 2026-12-21 small bugs ---

#[test]
fn ui_text_enum_renders_variant_name_not_pointer() {
    // Text(enum) in the windowed backend fell into the Int arm and
    // showed the singleton pointer as a number; headless was fine.
    let source = "enum Screen {\n    List\n    Detail\n}\napp(\"Screens\") {\n    state screen = Screen.List\n    Window {\n        title(\"Screens\")\n        size(400, 300)\n        Column {\n            Text(screen)\n        }\n    }\n}\n";
    for target in [
        Target::X86_64,
        Target::Aarch64,
        Target::Win64,
        Target::MacosArm,
    ] {
        let asm = compile_to_assembly_for_target("test.nexa", source, target)
            .expect("should compile");
        // Enum Text renders piecewise (begin/append_str/end) since
        // payload variants landed; the variant name goes through the
        // string append, never an int path.
        assert!(
            asm.contains("nexa_ui_text_append_str"),
            "{:?} should render the variant name as text:\n{}",
            target,
            asm
        );
        assert!(
            !asm.contains("nexa_ui_text_int") && !asm.contains("nexa_ui_text_append_int"),
            "{:?} must not render an enum through the int path:\n{}",
            target,
            asm
        );
    }
}

#[test]
fn int_literal_beyond_i32_in_add_and_cmp() {
    // 2147483648 does not fit an x86 imm32; the self-assign and
    // compare peepholes emitted it raw and the assembler rejected it.
    let out = run_native(
        "big_literal",
        "var x = 2147483647 + 1\nprint(x)\nx = x + 2147483648\nprint(x)\nx = x - 2147483648\nif x == 2147483648 {\n    print(\"eq\")\n}\nif 2147483648 == x {\n    print(\"eq2\")\n}\nvar y = 0\ny = y - 2147483649\nprint(y)\nif y < -2147483648 {\n    print(\"lt\")\n}\n",
    );
    assert!(out.status.success(), "stderr={}", stderr(&out));
    assert_eq!(
        stdout(&out),
        "2147483648\n4294967296\neq\neq2\n-2147483649\nlt\n"
    );
}

#[test]
fn local_with_unknown_type_shadows_top_level_name() {
    // `var s = delta / maxv` has no simple-known type, so inference
    // kept the top-level `s` ([Int]) in scope and rejected the
    // clamp01(s) call as Array(Int). Found via the color package.
    let out = run_native(
        "shadow_top",
        "action clamp01(x) {\n    var v = x + 0.0\n    if v < 0.0 {\n        return 0.0\n    }\n    return v\n}\naction maxf(a, b) {\n    if a > b {\n        return a + 0.0\n    }\n    return b + 0.0\n}\naction convert(c) {\n    var maxv = maxf(c, 1.0)\n    var delta = maxv - 0.5\n    var s = delta / maxv\n    return clamp01(s)\n}\nvar s = [1]\nprint(s[0])\nprint(convert(1.0))\n",
    );
    assert!(out.status.success(), "stderr={}", stderr(&out));
    assert_eq!(stdout(&out), "1\n0.5\n");
}
