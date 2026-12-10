//! Action inlining tests (Phase 1, fix 6): a call to a tiny action — a
//! single valued `return` of a call-free expression over its parameters
//! only, each parameter used at most once and in definition order — is
//! replaced by the action's own return expression. Everything else
//! stays a call. Both the runtime output and the generated assembly
//! shape are checked: an inlined call must leave no `call` instruction
//! behind (the action's function is still emitted, as dead code, so the
//! assertions target the `call`, not the label).

use nexa::{compile_to_assembly, compile_to_binary};
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn run_native(name: &str, source: &str) -> Output {
    let dir = PathBuf::from(format!(
        "target/inlining-tests/{}-{}-{}",
        name,
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("program");
    compile_to_binary(&format!("{}.nexa", name), source, bin.to_str().unwrap())
        .unwrap_or_else(|e| panic!("compilation failed for {}:\n{}", name, e));
    let output = Command::new(&bin).output().expect("execute native binary");
    let _ = fs::remove_dir_all(&dir);
    output
}

fn stdout(name: &str, source: &str) -> String {
    let out = run_native(name, source);
    assert!(
        out.status.success(),
        "{} failed: status={:?} stderr={}",
        name,
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn asm(name: &str, source: &str) -> String {
    compile_to_assembly(&format!("{}.nexa", name), source)
        .unwrap_or_else(|e| panic!("compilation failed for {}:\n{}", name, e))
}

const DOUBLE_ADD: &str = "action double(n) {\n    return n * 2\n}\naction add(a, b) {\n    return a + b\n}\n";

#[test]
fn inlines_single_expression_actions() {
    let out = stdout(
        "inline_basic",
        &format!(
            "{}var x = double(21)\nprint(x)\nprint(add(3, 4))\nprint(double(add(1, 2)))\n",
            DOUBLE_ADD
        ),
    );
    assert_eq!(out, "42\n7\n6\n");
}

#[test]
fn inlined_call_emits_no_call() {
    let asm = asm(
        "inline_shape",
        &format!("{}print(double(21))\nprint(add(3, 4))\n", DOUBLE_ADD),
    );
    assert!(
        !asm.contains("call __nexa_action_double"),
        "double() call was not inlined:\n{}",
        asm
    );
    assert!(
        !asm.contains("call __nexa_action_add"),
        "add() call was not inlined:\n{}",
        asm
    );
}

#[test]
fn inlines_same_action_at_many_call_sites() {
    // The inlined body is cloned from one definition span at several
    // call sites; the span-keyed type/binding maps must stay correct.
    let out = stdout(
        "inline_many_sites",
        &format!(
            "{}print(double(1))\nprint(double(2))\nprint(double(3))\nprint(double(10))\n",
            DOUBLE_ADD
        ),
    );
    assert_eq!(out, "2\n4\n6\n20\n");
}

#[test]
fn inlines_zero_param_action() {
    let out = stdout(
        "inline_zero_param",
        "action one() {\n    return 1\n}\nprint(one())\nprint(one() + one())\n",
    );
    assert_eq!(out, "1\n2\n");
    let asm = asm(
        "inline_zero_param_shape",
        "action one() {\n    return 1\n}\nprint(one())\n",
    );
    assert!(!asm.contains("call __nexa_action_one"), "one() not inlined");
}

#[test]
fn inlines_float_and_string_actions() {
    let out = stdout(
        "inline_float_str",
        "action half(x) {\n    return x / 2.0\n}\naction greet(name) {\n    return \"hi \" + name\n}\nprint(half(5.0))\nprint(greet(\"bob\"))\n",
    );
    assert_eq!(out, "2.5\nhi bob\n");
}

#[test]
fn inlines_calls_inside_action_bodies() {
    // `quad` itself is not eligible at first (its body calls `double`),
    // but the calls to `double` inside it are inlined — and then
    // `quad`'s body is a single call-free return, so the next pass
    // inlines `quad` too (the cascade). Either way no `double` call
    // remains, and the answer is right.
    let out = stdout(
        "inline_in_body",
        &format!(
            "{}action quad(n) {{\n    return double(double(n))\n}}\nprint(quad(3))\n",
            DOUBLE_ADD
        ),
    );
    assert_eq!(out, "12\n");
    let asm = asm(
        "inline_in_body_shape",
        &format!(
            "{}action quad(n) {{\n    return double(double(n))\n}}\nprint(quad(3))\n",
            DOUBLE_ADD
        ),
    );
    assert!(
        !asm.contains("call __nexa_action_double"),
        "double() inside quad() was not inlined:\n{}",
        asm
    );
    assert!(
        !asm.contains("call __nexa_action_quad"),
        "quad() should be inlined by the cascade once its body is call-free:\n{}",
        asm
    );
}

#[test]
fn does_not_inline_reversed_or_reused_params() {
    // `b - a` uses the parameters out of order and `a + a` reuses one:
    // inlining either could evaluate an argument twice or in the wrong
    // order, so both stay calls — and still compute the right answer.
    let out = stdout(
        "inline_reject_order",
        "action sub_rev(a, b) {\n    return b - a\n}\naction twice(a) {\n    return a + a\n}\nprint(sub_rev(10, 3))\nprint(twice(21))\n",
    );
    assert_eq!(out, "-7\n42\n");
    let asm = asm(
        "inline_reject_order_shape",
        "action sub_rev(a, b) {\n    return b - a\n}\naction twice(a) {\n    return a + a\n}\nprint(sub_rev(10, 3))\nprint(twice(21))\n",
    );
    assert!(
        asm.contains("call __nexa_action_sub_rev"),
        "sub_rev() must stay a call:\n{}",
        asm
    );
    assert!(
        asm.contains("call __nexa_action_twice"),
        "twice() must stay a call:\n{}",
        asm
    );
}

#[test]
fn does_not_inline_recursive_action() {
    let out = stdout(
        "inline_reject_recursion",
        "action fib(n) {\n    if n < 2 {\n        return n\n    }\n    return fib(n - 1) + fib(n - 2)\n}\nprint(fib(10))\n",
    );
    assert_eq!(out, "55\n");
    let asm = asm(
        "inline_reject_recursion_shape",
        "action fib(n) {\n    if n < 2 {\n        return n\n    }\n    return fib(n - 1) + fib(n - 2)\n}\nprint(fib(10))\n",
    );
    assert!(
        asm.contains("call __nexa_action_fib"),
        "fib() must stay a call:\n{}",
        asm
    );
}

#[test]
fn does_not_inline_action_reading_a_global() {
    // The body reads a top-level variable, not just its parameters, so
    // inlining could capture a same-named variable at the call site.
    let out = stdout(
        "inline_reject_global",
        "var g = 10\naction addg(x) {\n    return x + g\n}\nprint(addg(5))\n",
    );
    assert_eq!(out, "15\n");
    let asm = asm(
        "inline_reject_global_shape",
        "var g = 10\naction addg(x) {\n    return x + g\n}\nprint(addg(5))\n",
    );
    assert!(
        asm.contains("call __nexa_action_addg"),
        "addg() must stay a call:\n{}",
        asm
    );
}

#[test]
fn does_not_inline_multi_statement_action() {
    let out = stdout(
        "inline_reject_multi",
        "action f(n) {\n    var t = n * 2\n    return t\n}\nprint(f(21))\n",
    );
    assert_eq!(out, "42\n");
    let asm = asm(
        "inline_reject_multi_shape",
        "action f(n) {\n    var t = n * 2\n    return t\n}\nprint(f(21))\n",
    );
    assert!(
        asm.contains("call __nexa_action_f"),
        "f() must stay a call:\n{}",
        asm
    );
}

#[test]
fn inlining_cascades_through_action_bodies() {
    // `f` calls `double`, so `f` itself is not eligible at first — but
    // the call to `double` inside `f` is inlined, which makes `f`'s body
    // a single call-free return, so the next pass inlines `f` too.
    let out = stdout(
        "inline_reject_nested",
        &format!(
            "{}action f(n) {{\n    return double(n) + 1\n}}\nprint(f(5))\n",
            DOUBLE_ADD
        ),
    );
    assert_eq!(out, "11\n");
    let asm = asm(
        "inline_reject_nested_shape",
        &format!(
            "{}action f(n) {{\n    return double(n) + 1\n}}\nprint(f(5))\n",
            DOUBLE_ADD
        ),
    );
    assert!(
        !asm.contains("call __nexa_action_double"),
        "double() inside f() was not inlined:\n{}",
        asm
    );
    assert!(
        !asm.contains("call __nexa_action_f"),
        "f() should be inlined by the cascade once its body is call-free:\n{}",
        asm
    );
}

#[test]
fn inlines_the_resolved_overload_only() {
    // The Int overload is eligible; the Float overload reuses its
    // parameter, so only the Int call is inlined.
    let out = stdout(
        "inline_overload",
        "action f(n) {\n    return n * 2\n}\naction f(x) {\n    return x + x\n}\nprint(f(21))\nprint(f(2.5))\n",
    );
    assert_eq!(out, "42\n5.0\n");
    let asm = asm(
        "inline_overload_shape",
        "action f(n) {\n    return n * 2\n}\naction f(x) {\n    return x + x\n}\nprint(f(21))\nprint(f(2.5))\n",
    );
    // The Int overload (index 0) is inlined and the Float overload
    // (index 1) is not, so exactly one call to an `f` overload remains.
    assert_eq!(
        asm.matches("call __nexa_action_f_").count(),
        1,
        "exactly one f() call should remain:\n{}",
        asm
    );
}

#[test]
fn inlining_preserves_argument_evaluation_order() {
    // `trace` prints its argument, so the order the arguments are
    // evaluated in is observable. The eligible `sub` uses its parameters
    // in order, so the inlined form must still print 10 before 3.
    let out = stdout(
        "inline_arg_order",
        "action trace(n) {\n    print(n)\n    return n\n}\naction sub(a, b) {\n    return a - b\n}\nprint(sub(trace(10), trace(3)))\n",
    );
    assert_eq!(out, "10\n3\n7\n");
}
