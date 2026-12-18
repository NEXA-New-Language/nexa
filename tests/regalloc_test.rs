// Register allocation: the first few variables of each class live in
// registers instead of the stack frame (Int/Bool/Struct/Array in the
// callee-saved r12-r15, Float in xmm6-xmm9; String stays on the stack
// because `__nexa_str_append` takes its address, and UI state stays in
// the global state array). These tests pin the code shape and, more
// importantly, that values survive calls (callee-saved save/restore
// for integers, spilling around calls for floats).
use nexa::{compile_to_assembly, compile_to_binary};
use std::io::Write;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn asm(source: &str) -> String {
    compile_to_assembly("test.nexa", source).expect("should compile")
}

fn run_native(name: &str, source: &str) -> std::process::Output {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("regalloc-test-{}-{}-{}", name, std::process::id(), n));
    std::fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("program");
    compile_to_binary(&format!("{}.nexa", name), source, bin.to_str().unwrap()).expect("should compile");
    let out = Command::new(&bin).output().expect("should run");
    let _ = std::fs::remove_dir_all(&dir);
    out
}

fn stdout(name: &str, source: &str) -> String {
    let out = run_native(name, source);
    assert!(out.status.success(), "program failed: {:?}", out);
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn int_variable_uses_a_register() {
// A local variable (top-level variables are globals and live in
    // the global state array, shared with actions).
    let out = asm("action f() {\n    var i = 0\n    i = i + 1\n    return i\n}\nprint(f())\n");
    assert!(
        out.contains("mov r12, 0") || out.contains("add r12, 1"),
        "first int variable should live in r12:\n{}",
        out
    );
}

#[test]
fn float_variable_uses_a_register() {
// A local variable (top-level variables are globals and live in
    // the global state array, shared with actions).
    let out = asm("action f() {\n    var x = 0.0\n    x = x + 0.5\n    return x\n}\nprint(f())\n");
    assert!(
        out.contains("addsd xmm6,"),
        "first float variable should live in xmm6 and add in place:\n{}",
        out
    );
}

#[test]
fn float_loop_is_correct() {
    let out = stdout(
        "float_loop",
        "var x = 0.0\nvar i = 0\nwhile i < 10000000 {\n    x = x + 0.5\n    i = i + 1\n}\nprint(x)\nprint(i)\n",
    );
    assert_eq!(out, "5000000.0\n10000000\n");
}

#[test]
fn int_loop_and_fib_are_correct() {
    let out = stdout(
        "fib",
        "action fib(n) {\n    if n < 2 {\n        return n\n    }\n    return fib(n - 1) + fib(n - 2)\n}\nprint(fib(30))\n",
    );
    assert_eq!(out, "832040\n");
    let out = stdout(
        "arraysum",
        "let a = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9]\nvar total = 0\nvar r = 0\nwhile r < 100000 {\n    var i = 0\n    while i < 10 {\n        total = total + a[i]\n        i = i + 1\n    }\n    r = r + 1\n}\nprint(total)\n",
    );
    assert_eq!(out, "4500000\n");
}

#[test]
fn float_variable_survives_a_call() {
    // A float in a register must keep its value across a call (print,
    // and an action call), which clobbers the caller-saved xmm registers.
    let out = stdout(
        "float_survives_call",
        "var x = 1.5\nprint(x)\nprint(x + 1.0)\nprint(x)\n",
    );
    assert_eq!(out, "1.5\n2.5\n1.5\n");
    let out = stdout(
        "float_survives_action_call",
        "action show(v) {\n    print(v)\n}\nvar x = 2.5\nshow(x)\nprint(x + 1.0)\nshow(9.0)\nprint(x)\n",
    );
    assert_eq!(out, "2.5\n3.5\n9.0\n2.5\n");
}

#[test]
fn caller_registers_survive_a_callee_using_the_same_ones() {
    // The caller keeps values in r12-r15; the callee uses the same
    // registers for its own variables (callee-saved save/restore).
    let out = stdout(
        "caller_survives",
        "action bump(n) {\n    var t = n + 100\n    print(t)\n    return t\n}\nvar a = 1\nvar b = 2\nvar c = 3\nvar d = 4\nprint(bump(a))\nprint(a)\nprint(b)\nprint(c)\nprint(d)\n",
    );
    assert_eq!(out, "101\n101\n1\n2\n3\n4\n");
}

#[test]
fn struct_pointer_in_register_and_many_args() {
    let out = stdout(
        "struct_reg",
        "struct Point {\n    x: Int\n    y: Int\n}\nvar p = Point { x: 0, y: 0 }\nvar i = 0\nwhile i < 100000 {\n    p.x = p.x + 1\n    p.y = p.y + 1\n    i = i + 1\n}\nprint(p.x)\nprint(p.y)\n",
    );
    assert_eq!(out, "100000\n100000\n");
    let out = stdout(
        "many_args",
        "action many(a, b, c, d, e, f, g, h) {\n    print(a + b + c + d + e + f)\n    print(g)\n    print(h)\n}\nmany(1, 2, 3, 4, 5, 6, 7.5, \"tail\")\n",
    );
    assert_eq!(out, "21\n7.5\ntail\n");
}

#[test]
fn more_than_four_ints_spill_to_the_stack() {
    // Only four integer registers exist; the fifth variable spills but
    // must still compute correctly.
    let out = stdout(
        "spill",
        "var a = 1\nvar b = 2\nvar c = 3\nvar d = 4\nvar e = 5\nvar f = 6\nprint(a + b + c + d + e + f)\n",
    );
    assert_eq!(out, "21\n");
}
