//! Runtime-error location tests: every trap (divide by zero, index out
//! of bounds, assertion, integer overflow, stack overflow, save_text
//! failure) reports `file:line:col:` in front of the message, matching
//! the compile-time diagnostic style. Also pins the undefined-action
//! diagnostic (name, suggestion, real file) that used to be reported
//! as a misleading overload ambiguity in `<inference>`.
//!
//! Native runs pin the messages on the host; assembly checks pin the
//! location plumbing on all five targets.

use nexa::imports::ImportContext;
use nexa::{analyze_source, compile_file_to_binary, compile_to_assembly_for_target, compile_to_binary, Target};
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn temp_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(format!(
        "target/runtime-error-tests/{}-{}-{}",
        name,
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_native(name: &str, source: &str) -> Output {
    let dir = temp_dir(name);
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

/// Compile and run `source`, asserting exit code 1 and exact stderr.
fn traps(name: &str, source: &str, expected_stderr: &str) {
    let output = run_native(name, source);
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}: expected exit 1, stdout: {}",
        name,
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        expected_stderr,
        "{}",
        name
    );
}

#[test]
fn arithmetic_traps_report_location() {
    traps(
        "div_zero",
        "var a = 10\nvar b = 0\nprint(a / b)\n",
        "div_zero.nexa:3:7: integer divide by zero\n",
    );
    traps(
        "mod_zero",
        "var a = 10\nvar b = 0\nprint(a % b)\n",
        "mod_zero.nexa:3:7: integer divide by zero\n",
    );
    traps(
        "div_overflow",
        "var a = -9223372036854775807 - 1\nvar b = -1\nprint(a / b)\n",
        "div_overflow.nexa:3:7: integer division overflow\n",
    );
    // Constant divisor -1 takes the inline trap path.
    traps(
        "const_div_overflow",
        "var a = -9223372036854775807 - 1\nprint(a / -1)\n",
        "const_div_overflow.nexa:2:7: integer division overflow\n",
    );
    traps(
        "int_overflow_add",
        "var a = 9223372036854775807\nprint(a + 1)\n",
        "int_overflow_add.nexa:2:7: integer overflow\n",
    );
    traps(
        "int_overflow_mul",
        "var a = 3037000500\nprint(a * a)\n",
        "int_overflow_mul.nexa:2:7: integer overflow\n",
    );
    traps(
        "int_overflow_neg",
        "var a = -9223372036854775807 - 1\nprint(-a)\n",
        "int_overflow_neg.nexa:2:8: integer overflow\n",
    );
    traps(
        "int_overflow_self_assign",
        "var x = 9223372036854775807\nx = x + 1\nprint(x)\n",
        "int_overflow_self_assign.nexa:2:5: integer overflow\n",
    );
}

#[test]
fn bounds_and_assert_traps_report_location() {
    traps(
        "index_load",
        "var xs = [1, 2, 3]\nprint(xs[5])\n",
        "index_load.nexa:2:7: index out of bounds\n",
    );
    traps(
        "index_assign",
        "var xs = [1, 2, 3]\nxs[5] = 9\n",
        "index_assign.nexa:2:1: index out of bounds\n",
    );
    traps(
        "remove_at",
        "var xs = [1, 2, 3]\nremove_at(xs, 5)\n",
        "remove_at.nexa:2:1: index out of bounds\n",
    );
    traps(
        "assert_fail",
        "print(\"before\")\nassert(1 == 2)\n",
        "assert_fail.nexa:2:1: assertion failed\n",
    );
    // The failing iteration's line, inside a loop.
    traps(
        "loop_index",
        "var xs = [1, 2]\nvar i = 0\nwhile true {\n    print(xs[i])\n    i = i + 1\n}\n",
        "loop_index.nexa:4:11: index out of bounds\n",
    );
}

#[test]
fn action_traps_report_body_or_call_site() {
    // A non-inlined action reports the line inside its body.
    traps(
        "in_action",
        "action compute(n) {\n    var xs = [1, 2, 3]\n    return xs[n]\n}\nprint(compute(9))\n",
        "in_action.nexa:3:12: index out of bounds\n",
    );
    // A tiny action is inlined, so there is no frame to blame: the
    // trap reports the call site instead of the definition.
    traps(
        "inlined_action",
        "action ratio(a, b) {\n    return a / b\n}\nprint(ratio(10, 0))\n",
        "inlined_action.nexa:4:7: integer divide by zero\n",
    );
    // The stack guard runs in the callee and does not know the call
    // site, so it reports the action's declaration.
    traps(
        "stack_overflow",
        "action f(n) {\n    if n == 0 { return 0 }\n    return f(n - 1) + 1\n}\nprint(f(1000000))\n",
        "stack_overflow.nexa:1:8: stack overflow (recursion too deep)\n",
    );
}

#[test]
fn save_text_failure_reports_location() {
    traps(
        "save_fail",
        "save_text(\"/nonexistent-dir-xyz/out.txt\", \"hi\")\n",
        "save_fail.nexa:1:1: runtime error: cannot save file '/nonexistent-dir-xyz/out.txt'\n",
    );
}

#[test]
fn imported_file_trap_reports_that_file() {
    let dir = temp_dir("imported");
    fs::write(
        dir.join("helper.nexa"),
        "action compute(n) {\n    var xs = [1, 2, 3]\n    return xs[n]\n}\n",
    )
    .unwrap();
    fs::write(
        dir.join("main.nexa"),
        "import \"helper.nexa\"\nprint(compute(9))\n",
    )
    .unwrap();
    let bin = dir.join("program");
    compile_file_to_binary(&dir.join("main.nexa"), bin.to_str().unwrap(), &ImportContext::default())
        .unwrap_or_else(|e| panic!("compilation failed:\n{}", e));
    let output = Command::new(&bin)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("execute binary");
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "helper.nexa:3:12: index out of bounds\n"
    );
}

#[test]
fn undefined_action_names_it_and_suggests() {
    let err = analyze_source(
        "undef.nexa",
        "action greet(name) {\n    print(name)\n}\ngret(\"hi\")\n",
    )
    .expect_err("undefined action must be rejected");
    assert_eq!(err.file_name, "undef.nexa");
    assert_eq!(err.span.line, 4);
    assert_eq!(err.message, "Undefined action 'gret'.");
    assert_eq!(err.hint.as_deref(), Some("Did you mean 'greet'?"));

    // Builtins are suggested too.
    let err = analyze_source("undef.nexa", "prnt(42)\n").expect_err("rejected");
    assert_eq!(err.file_name, "undef.nexa");
    assert_eq!(err.span.line, 1);
    assert_eq!(err.message, "Undefined action 'prnt'.");
    assert_eq!(err.hint.as_deref(), Some("Did you mean 'print'?"));

    // No close name: hint at defining it.
    let err = analyze_source("undef.nexa", "missing()\n").expect_err("rejected");
    assert_eq!(err.message, "Undefined action 'missing'.");
    assert_eq!(
        err.hint.as_deref(),
        Some("Define it first, e.g. action missing() { ... }.")
    );

    // Inside an action body, with the body's line.
    let err = analyze_source(
        "undef.nexa",
        "action f() {\n    return missing() + 1\n}\nprint(f())\n",
    )
    .expect_err("rejected");
    assert_eq!(err.file_name, "undef.nexa");
    assert_eq!(err.span.line, 2);
    assert_eq!(err.message, "Undefined action 'missing'.");
}

#[test]
fn calling_a_non_action_says_what_it_is() {
    let err = analyze_source(
        "call.nexa",
        "enum Screen {\n    List,\n    Detail\n}\nprint(Screen())\n",
    )
    .expect_err("rejected");
    assert_eq!(err.file_name, "call.nexa");
    assert_eq!(err.span.line, 5);
    assert_eq!(err.message, "'Screen' is an enum, not an action.");
    assert_eq!(
        err.hint.as_deref(),
        Some("Write a variant, e.g. Screen.List.")
    );

    let err = analyze_source("call.nexa", "var x = 42\nx()\n").expect_err("rejected");
    assert_eq!(err.span.line, 2);
    assert_eq!(err.message, "'x' is a variable, not an action.");
}

#[test]
fn overload_errors_name_the_real_file() {
    // Wrong arity used to be reported in a fake `<inference>` file.
    let err = analyze_source(
        "arity.nexa",
        "action greet(name) {\n    print(name)\n}\ngreet()\n",
    )
    .expect_err("rejected");
    assert_eq!(err.file_name, "arity.nexa");
    assert_eq!(err.span.line, 4);
    assert_eq!(
        err.message,
        "Action 'greet' has no overload taking 0 argument(s)."
    );

    // A genuinely ambiguous overload keeps the ambiguity message, now
    // with the real file.
    let err = analyze_source(
        "ambig.nexa",
        "action log(a) {\n    print(a)\n}\naction log(b) {\n    print(b)\n}\nlog(\"hi\")\n",
    )
    .expect_err("rejected");
    assert_eq!(err.file_name, "ambig.nexa");
    assert_eq!(err.span.line, 7);
    assert!(
        err.message.contains("Cannot determine which overload of 'log'"),
        "{}",
        err.message
    );
}

/// The location prefix is emitted as `.byte` numbers; find that form.
fn byte_form(text: &str) -> String {
    text.bytes()
        .map(|b| b.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

#[test]
fn all_targets_carry_trap_locations() {
    // One of each trap family: div (helper), index (inline), assert
    // (inline), overflow (inline branch), append/concat/save_text
    // (location passed to the helper).
    let source = "var a = 10\nvar b = 0\nprint(a / b)\nvar xs = [1]\nprint(xs[3])\nassert(a == b)\nprint(a + 9223372036854775807)\nappend(xs, 2)\nprint(\"x\" + \"y\")\nsave_text(\"out.txt\", \"hi\")\n";
    for target in [
        Target::X86_64,
        Target::Aarch64,
        Target::Macos,
        Target::MacosArm,
        Target::Win64,
    ] {
        let asm = compile_to_assembly_for_target("trap.nexa", source, target)
            .unwrap_or_else(|e| panic!("{:?} compilation failed:\n{}", target, e));
        // The divide is on line 3, column 7.
        assert!(
            asm.contains(&byte_form("trap.nexa:3:7: ")),
            "{:?}: div location missing",
            target
        );
        // The index load is on line 5, column 7.
        assert!(
            asm.contains(&byte_form("trap.nexa:5:7: ")),
            "{:?}: index location missing",
            target
        );
        assert!(asm.contains("nexa_runtime_error"), "{:?}", target);
        assert!(asm.contains(".Lerr_div_zero"), "{:?}", target);
        // Overflow traps are inline now; the shared helper is gone.
        assert!(
            !asm.contains("nexa_int_overflow"),
            "{:?}: stale overflow helper",
            target
        );
    }
}
