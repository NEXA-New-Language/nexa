//! Array tests: literals, indexing, element assignment, `len`, nested
//! arrays, bounds traps and the semantic rejections. Assembly assertions
//! pin the emitted instructions; native runs pin the behavior.

use nexa::{analyze_source, compile_to_assembly, compile_to_binary};
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn asm(source: &str) -> String {
    compile_to_assembly("test.nexa", source).expect("compiles")
}

fn accepts(source: &str) {
    let result = analyze_source("test.nexa", source);
    assert!(
        result.is_ok(),
        "Expected valid source, got: {:?}",
        result.err()
    );
}

fn rejects(source: &str) {
    let result = analyze_source("test.nexa", source);
    assert!(
        result.is_err(),
        "Expected semantic error, but source was accepted:\n{}",
        source
    );
    let error = result.unwrap_err();
    assert_eq!(error.kind, "Semantic Error");
}

fn run_native(name: &str, source: &str) -> Output {
    let dir = PathBuf::from(format!(
        "target/array-tests/{}-{}-{}",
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

#[test]
fn reads_elements_and_len() {
    let out = run_native(
        "reads",
        r#"
let scores = [90, 80, 70]
print(scores[0])
print(scores[1])
print(scores[2])
print(len(scores))
"#,
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "90\n80\n70\n3\n");
}

#[test]
fn assigns_elements_in_place() {
    let out = run_native(
        "assign",
        r#"
var scores = [1, 2, 3]
scores[1] = 20
scores[2] = scores[0] + scores[1]
print(scores[0])
print(scores[1])
print(scores[2])
"#,
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "1\n20\n21\n");
}

#[test]
fn sums_an_array_in_a_loop() {
    let out = run_native(
        "sum_loop",
        r#"
let scores = [10, 20, 30, 40]
var total = 0
var i = 0
while i < len(scores) {
    total = total + scores[i]
    i = i + 1
}
print(total)
"#,
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "100\n");
}

#[test]
fn works_with_strings_and_floats() {
    let out = run_native(
        "other_types",
        r#"
let words = ["a", "b", "c"]
print(words[1])
print(len(words))
let temps = [1.5, 2.5]
print(temps[0] + temps[1])
print(len(temps))
"#,
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "b\n3\n4.0\n2\n");
}

#[test]
fn nested_arrays_index_twice() {
    let out = run_native(
        "nested",
        r#"
let grid = [[1, 2], [3, 4]]
print(grid[0][1])
print(grid[1][0])
grid[1][1] = 9
print(grid[1][1])
print(len(grid))
print(len(grid[0]))
"#,
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "2\n3\n9\n2\n2\n");
}

#[test]
fn array_parameter_inferred_from_literal_call() {
    let out = run_native(
        "param_literal",
        r#"
action sum(arr) {
    var total = 0
    var i = 0
    while i < len(arr) {
        total = total + arr[i]
        i = i + 1
    }
    print(total)
}
sum([5, 6, 7])
"#,
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "18\n");
}

#[test]
fn array_parameter_inferred_from_variable_call() {
    let out = run_native(
        "param_variable",
        r#"
action first(arr) {
    print(arr[0])
}
let scores = [42, 43]
first(scores)
"#,
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "42\n");
}

#[test]
fn array_parameter_inferred_from_element_write() {
    let out = run_native(
        "param_write",
        r#"
action set_first(arr) {
    arr[0] = 99
}
let scores = [1, 2, 3]
set_first(scores)
print(scores[0])
"#,
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "99\n");
}

#[test]
fn len_works_on_strings_too() {
    let out = run_native(
        "len_string",
        r#"
print(len("hello"))
print(len(""))
"#,
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "5\n0\n");
}

#[test]
fn out_of_bounds_traps() {
    let out = run_native(
        "oob",
        r#"
let a = [1, 2, 3]
print(a[3])
"#,
    );
    assert!(!out.status.success());
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("index out of bounds"),
        "stderr was: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn negative_index_traps() {
    let out = run_native(
        "negative",
        r#"
let a = [1, 2, 3]
print(a[0 - 1])
"#,
    );
    assert!(!out.status.success());
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("index out of bounds"),
        "stderr was: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn out_of_bounds_store_traps() {
    let out = run_native(
        "oob_store",
        r#"
var a = [1, 2, 3]
a[3] = 9
print(a[0])
"#,
    );
    assert!(!out.status.success());
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("index out of bounds"),
        "stderr was: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn rejects_mixed_element_types() {
    rejects(
        r#"
let a = [1, "x"]
print(a[0])
"#,
    );
}

#[test]
fn rejects_empty_array_literal() {
    rejects(
        r#"
let a = []
print(len(a))
"#,
    );
}

#[test]
fn rejects_indexing_a_non_array() {
    rejects(
        r#"
let x = 5
print(x[0])
"#,
    );
}

#[test]
fn rejects_non_int_index() {
    rejects(
        r#"
let a = [1, 2]
print(a["x"])
"#,
    );
}

#[test]
fn rejects_wrong_element_type_on_assign() {
    rejects(
        r#"
var a = [1, 2]
a[0] = "x"
"#,
    );
}

#[test]
fn rejects_printing_an_array() {
    rejects(
        r#"
let a = [1, 2]
print(a)
"#,
    );
}

#[test]
fn rejects_comparing_arrays() {
    rejects(
        r#"
let a = [1, 2]
let b = [1, 2]
print(a == b)
"#,
    );
}

#[test]
fn rejects_uninferrable_array_parameter() {
    // The parameter is indexed, but no call site pins down its element
    // type, so the compiler must say so instead of guessing.
    rejects(
        r#"
action first(arr) {
    print(arr[0])
}
"#,
    );
}

#[test]
fn accepts_len_on_string_parameter() {
    accepts(
        r#"
action shout(msg) {
    print(len(msg))
}
shout("hi")
"#,
    );
}

#[test]
fn index_load_uses_bounds_checked_load() {
    let out = asm(
        r#"
let a = [1, 2, 3]
print(a[1])
"#,
    );
    assert!(
        out.contains("cmp rax, [rbx - 24]"),
        "index load compares against the header length"
    );
    assert!(
        out.contains("lea rdi, [rip + .Lerr_index]"),
        "index load traps on out-of-bounds"
    );
    assert!(
        out.contains("mov rax, [rbx + rax * 8]"),
        "index load reads the element slot"
    );
}

#[test]
fn array_literal_allocates_header_and_data() {
    let out = asm(
        r#"
let a = [10, 20]
print(a[0])
"#,
    );
    assert!(out.contains("call malloc"), "array literal allocates");
    assert!(
        out.contains("mov qword ptr [rax], 2"),
        "array literal stores its length in the header"
    );
    assert!(
        out.contains("lea rax, [rax + 24]"),
        "array value is the data pointer past the header"
    );
}

#[test]
fn remove_at_deletes_middle_and_shifts() {
    let out = run_native(
        "remove_at_middle",
        r#"
var a = [10, 20, 30, 40]
remove_at(a, 1)
print(len(a))
print(a[0])
print(a[1])
print(a[2])
"#,
    );
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(stdout(&out), "3\n10\n30\n40\n");
}

#[test]
fn remove_at_first_and_last() {
    let out = run_native(
        "remove_at_ends",
        r#"
var a = [10, 20, 30]
remove_at(a, 0)
print(a[0])
print(a[1])
remove_at(a, 1)
print(len(a))
print(a[0])
"#,
    );
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(stdout(&out), "20\n30\n1\n20\n");
}

#[test]
fn remove_at_string_and_struct_elements() {
    let out = run_native(
        "remove_at_owned",
        r#"
struct Todo { title: String, done: Bool }
var names = ["alpha", "beta", "gamma"]
remove_at(names, 1)
print(len(names))
print(names[0])
print(names[1])
var todos = [Todo { title: "one", done: false }, Todo { title: "two", done: true }, Todo { title: "three", done: false }]
remove_at(todos, 0)
print(len(todos))
print(todos[0].title)
print(todos[1].done)
"#,
    );
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(stdout(&out), "2\nalpha\ngamma\n2\ntwo\nfalse\n");
}

#[test]
fn remove_at_out_of_range_traps() {
    let out = run_native(
        "remove_at_oob",
        r#"
var a = [1, 2, 3]
remove_at(a, 3)
print(a[0])
"#,
    );
    assert!(!out.status.success());
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("index out of bounds"),
        "stderr was: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn remove_at_negative_index_traps() {
    let out = run_native(
        "remove_at_negative",
        r#"
var a = [1, 2, 3]
remove_at(a, 0 - 1)
print(a[0])
"#,
    );
    assert!(!out.status.success());
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("index out of bounds"),
        "stderr was: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn rejects_remove_at_misuse() {
    rejects(
        r#"
var a = [1, 2, 3]
remove_at(a)
"#,
    );
    rejects(
        r#"
var a = [1, 2, 3]
remove_at(a, 0, 1)
"#,
    );
    rejects(
        r#"
var a = [1, 2, 3]
remove_at([1, 2, 3], 0)
"#,
    );
    rejects(
        r#"
var n = 5
remove_at(n, 0)
"#,
    );
    rejects(
        r#"
var a = [1, 2, 3]
remove_at(a, "zero")
"#,
    );
    rejects(
        r#"
var a = [1, 2, 3]
remove_at(a, 0.5)
"#,
    );
    rejects(
        r#"
var a = [1, 2, 3]
let x = remove_at(a, 0)
"#,
    );
    // NOTE: `let a = [...]; remove_at(a, 0)` is ACCEPTED, matching the
    // pre-existing `append` behavior: `let` prevents rebinding the
    // variable, not mutating the array's contents in place. Tightening
    // that is a language-wide change, out of scope for UI 1.6.
}

#[test]
fn empty_array_grows_by_append() {
    let out = run_native(
        "empty_append",
        r#"
var xs = []
print(len(xs))
append(xs, 1)
append(xs, 2)
print(xs[0])
print(xs[1])
print(len(xs))
"#,
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(stdout(&out), "0\n1\n2\n2\n");
}

#[test]
fn empty_array_of_strings_and_floats() {
    let out = run_native(
        "empty_types",
        r#"
var words = []
append(words, "a")
append(words, "b")
print(words[1])
var nums = []
append(nums, 1.5)
print(nums[0] + 1.5)
"#,
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(stdout(&out), "b\n3.0\n");
}

#[test]
fn empty_array_element_type_from_assignment() {
    let out = run_native(
        "empty_assign",
        r#"
var xs = []
xs = [1, 2, 3]
print(xs[2])
var ys = []
var zs = [10, 20]
ys = zs
print(ys[0])
"#,
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(stdout(&out), "3\n10\n");
}

#[test]
fn empty_arrays_infer_independently() {
    let out = run_native(
        "empty_two",
        r#"
var a = []
var b = []
append(a, 1)
append(b, "x")
print(a[0])
print(b[0])
"#,
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(stdout(&out), "1\nx\n");
}

#[test]
fn nested_empty_arrays() {
    let out = run_native(
        "empty_nested",
        r#"
var xss = []
append(xss, [1])
append(xss, [])
print(len(xss))
print(xss[0][0])
var yss = [[]]
append(yss, [2, 3])
print(yss[1][1])
"#,
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(stdout(&out), "2\n1\n3\n");
}

#[test]
fn empty_array_of_structs() {
    let out = run_native(
        "empty_structs",
        r#"
struct Todo {
    title: String,
    done: Bool,
}
var todos = []
append(todos, Todo { title: "x", done: false })
print(todos[0].title)
print(todos[0].done)
"#,
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(stdout(&out), "x\nfalse\n");
}

#[test]
fn empty_array_returned_beside_typed_return() {
    let out = run_native(
        "empty_return",
        r#"
action make(n) {
    if n > 0 {
        return [1]
    }
    return []
}
print(len(make(0)))
print(make(1)[0])
"#,
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(stdout(&out), "0\n1\n");
}

#[test]
fn rejects_empty_array_with_unpinned_element_type() {
    // Nothing ever pins the element type: a clear error at the
    // literal, not a guess.
    let result = analyze_source(
        "test.nexa",
        r#"
var xs = []
print(len(xs))
"#,
    );
    let error = result.expect_err("unpinned empty array must be rejected");
    assert_eq!(error.kind, "Semantic Error");
    assert!(
        error.message.contains("Cannot infer the element type"),
        "message: {}",
        error.message
    );
    rejects(
        r#"
var xs = []
var ys = []
append(xs, ys)
"#,
    );
}

#[test]
fn rejects_conflicting_appends_to_empty_array() {
    rejects(
        r#"
var xs = []
append(xs, 1)
append(xs, "a")
"#,
    );
    // An array cannot be its own element type.
    rejects(
        r#"
var xs = []
append(xs, xs)
"#,
    );
    // Arithmetic on a still-unknown element does not let a later
    // String append slip through.
    rejects(
        r#"
var xs = []
var y = xs[0] - xs[0]
append(xs, "a")
print(y)
"#,
    );
}
