//! Enum tests. Slice 1: payload-less enums — declaration, qualified
//! construction, singletons, equality, print, exhaustive match, and
//! the namespace/error rules. Slice 2: payload variants —
//! construction, match bindings, recursive enums, heap payload
//! reference counting. Generics and Option/Result are the next
//! slice and must reject cleanly for now.

use nexa::imports::ImportContext;
use nexa::{analyze_source, compile_file_to_binary, compile_to_binary};
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn build(name: &str, source: &str) -> PathBuf {
    let dir = PathBuf::from(format!(
        "target/enum-tests/{}-{}-{}",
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

/// The source must be rejected, with `needle` in the message or hint.
fn rejects(source: &str, needle: &str) {
    let err = analyze_source("test.nexa", source)
        .expect_err("expected the program to be rejected");
    let text = format!("{} {:?}", err.message, err.hint);
    assert!(
        text.contains(needle),
        "expected error containing {:?}, got {}: {}",
        needle,
        err.kind,
        text
    );
}

fn accepts(source: &str) {
    analyze_source("test.nexa", source)
        .unwrap_or_else(|e| panic!("expected acceptance, got {}: {}", e.kind, e.message));
}

const SCREEN: &str = "enum Screen {\n    List\n    Detail\n    Settings\n}\n";

#[test]
fn print_and_equality() {
    let out = run_native(
        "print_eq",
        &format!(
            "{}var screen = Screen.List\nprint(screen)\nprint(screen == Screen.List)\nprint(screen == Screen.Detail)\nprint(screen != Screen.Detail)\nscreen = Screen.Settings\nprint(screen)\nprint(Screen.Detail)\n",
            SCREEN
        ),
    );
    assert!(out.status.success());
    assert_eq!(
        stdout(&out),
        "Screen.List\ntrue\nfalse\ntrue\nScreen.Settings\nScreen.Detail\n"
    );
}

#[test]
fn decl_forms() {
    // Commas optional, trailing comma and blank lines fine, one-line
    // with commas fine.
    let out = run_native(
        "decl_forms",
        "enum A { X, Y, }\nenum B {\n    P,\n\n    Q\n}\nprint(A.Y)\nprint(B.P)\n",
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "A.Y\nB.P\n");
}

#[test]
fn match_exhaustive_and_wildcard() {
    let out = run_native(
        "match_basic",
        &format!(
            "{}var screen = Screen.Detail\nmatch screen {{\n    List {{ print(\"list\") }}\n    Detail {{ print(\"detail\") }}\n    Settings {{ print(\"settings\") }}\n}}\nscreen = Screen.List\nmatch screen {{\n    Detail {{ print(\"detail\") }}\n    _ {{ print(\"other\") }}\n}}\n",
            SCREEN
        ),
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "detail\nother\n");
}

#[test]
fn match_qualified_patterns_and_call_target() {
    // The target is an action return value (owned): it is evaluated
    // once and released after the tag is read.
    let out = run_native(
        "match_qualified",
        &format!(
            "{}action current() {{\n    return Screen.Settings\n}}\nmatch current() {{\n    Screen.List {{ print(\"list\") }}\n    Screen.Detail {{ print(\"detail\") }}\n    Screen.Settings {{ print(\"settings\") }}\n}}\n",
            SCREEN
        ),
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "settings\n");
}

#[test]
fn match_in_loop_and_nested() {
    let out = run_native(
        "match_loop",
        &format!(
            "{}var screen = Screen.List\nvar i = 0\nwhile i < 3 {{\n    match screen {{\n        List {{\n            print(\"list\")\n            screen = Screen.Detail\n        }}\n        Detail {{\n            match screen {{\n                Detail {{ print(\"nested detail\") }}\n                _ {{ print(\"nested other\") }}\n            }}\n            screen = Screen.Settings\n        }}\n        Settings {{ print(\"settings\") }}\n    }}\n    i = i + 1\n}}\n",
            SCREEN
        ),
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out), "list\nnested detail\nsettings\n");
}

#[test]
fn action_param_return_and_overload() {
    let out = run_native(
        "action_enum",
        &format!(
            "{}action describe(screen) {{\n    match screen {{\n        List {{ return \"the list\" }}\n        Detail {{ return \"the detail\" }}\n        Settings {{ return \"the settings\" }}\n    }}\n}}\naction next(screen) {{\n    if screen == Screen.List {{\n        return Screen.Detail\n    }}\n    return Screen.List\n}}\naction show(screen) {{\n    print(\"enum\")\n}}\naction show(n) {{\n    print(n + 1)\n}}\nprint(describe(Screen.Detail))\nprint(next(Screen.List))\nprint(next(Screen.Settings))\nshow(Screen.List)\nshow(41)\n",
            SCREEN
        ),
    );
    assert!(out.status.success());
    assert_eq!(
        stdout(&out),
        "the detail\nScreen.Detail\nScreen.List\nenum\n42\n"
    );
}

#[test]
fn array_of_enums() {
    let out = run_native(
        "array_enum",
        &format!(
            "{}var screens = [Screen.List, Screen.Detail]\nappend(screens, Screen.Settings)\nprint(len(screens))\nprint(screens[0])\nprint(screens[2])\nprint(screens[1] == Screen.Detail)\nvar empty = []\nappend(empty, Screen.Detail)\nprint(empty[0])\n",
            SCREEN
        ),
    );
    assert!(out.status.success());
    assert_eq!(
        stdout(&out),
        "3\nScreen.List\nScreen.Settings\ntrue\nScreen.Detail\n"
    );
}

#[test]
fn struct_field_enum_print_and_eq() {
    let out = run_native(
        "struct_enum",
        &format!(
            "{}struct Page {{\n    title: String\n    screen: Screen\n}}\nlet a = Page {{ title: \"home\", screen: Screen.List }}\nlet b = Page {{ title: \"home\", screen: Screen.List }}\nlet c = Page {{ title: \"home\", screen: Screen.Detail }}\nprint(a)\nprint(a == b)\nprint(a == c)\nprint(a.screen)\n",
            SCREEN
        ),
    );
    assert!(out.status.success());
    assert_eq!(
        stdout(&out),
        "Page{title: home, screen: Screen.List}\ntrue\nfalse\nScreen.List\n"
    );
}

#[test]
fn ui_state_enum_switches_screens() {
    let out = run_headless(
        "ui_state",
        &format!(
            "{}app(\"Screens\") {{\n    state screen = Screen.List\n    Window {{\n        title(\"Screens\")\n        size(400, 300)\n        Column {{\n            Button(\"Detail\") {{\n                on_click {{ screen = Screen.Detail }}\n            }}\n            if screen == Screen.List {{\n                Text(\"List screen\")\n            }} else {{\n                Text(\"Detail screen\")\n            }}\n            Text(screen)\n        }}\n    }}\n}}\n",
            SCREEN
        ),
        "click Detail\nquit\n",
    );
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = stdout(&out);
    assert!(text.contains("Text List screen"), "initial:\n{}", text);
    assert!(text.contains("Text Screen.List"), "initial:\n{}", text);
    assert!(text.contains("Text Detail screen"), "after click:\n{}", text);
    assert!(text.contains("Text Screen.Detail"), "after click:\n{}", text);
}

#[test]
fn import_enum_from_another_file() {
    let dir = PathBuf::from(format!(
        "target/enum-tests/import-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("screens.nexa"),
        "enum Screen {\n    List\n    Detail\n}\n",
    )
    .unwrap();
    fs::write(
        dir.join("main.nexa"),
        "import \"screens.nexa\"\nvar screen = Screen.Detail\nprint(screen)\nmatch screen {\n    List { print(\"list\") }\n    Detail { print(\"detail\") }\n}\n",
    )
    .unwrap();
    let bin = dir.join("program");
    compile_file_to_binary(
        &dir.join("main.nexa"),
        bin.to_str().unwrap(),
        &ImportContext::empty(),
    )
    .unwrap_or_else(|e| panic!("compilation failed:\n{}", e));
    let output = Command::new(&bin)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("execute binary");
    let _ = fs::remove_dir_all(&dir);
    assert!(output.status.success());
    assert_eq!(stdout(&output), "Screen.Detail\ndetail\n");
}

#[test]
fn rejects_same_name_enum_in_two_files() {
    let dir = PathBuf::from(format!(
        "target/enum-tests/import-dup-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("a.nexa"), "enum Screen {\n    List\n}\n").unwrap();
    fs::write(
        dir.join("main.nexa"),
        "import \"a.nexa\"\nenum Screen {\n    Detail\n}\nprint(Screen.List)\n",
    )
    .unwrap();
    let bin = dir.join("program");
    let err = compile_file_to_binary(
        &dir.join("main.nexa"),
        bin.to_str().unwrap(),
        &ImportContext::empty(),
    )
    .expect_err("expected a duplicate-declaration error");
    let _ = fs::remove_dir_all(&dir);
    assert!(
        err.message.contains("already declared"),
        "got: {}",
        err.message
    );
}

#[test]
fn rejects_unknown_variant_with_variant_list() {
    rejects(
        &format!("{}print(Screen.Lsit)\n", SCREEN),
        "has no variant 'Lsit'",
    );
    rejects(
        &format!("{}print(Screen.Lsit)\n", SCREEN),
        "List, Detail, Settings",
    );
}

#[test]
fn rejects_non_exhaustive_match() {
    rejects(
        &format!(
            "{}var screen = Screen.List\nmatch screen {{\n    List {{ print(1) }}\n}}\n",
            SCREEN
        ),
        "not exhaustive",
    );
    rejects(
        &format!(
            "{}var screen = Screen.List\nmatch screen {{\n    List {{ print(1) }}\n}}\n",
            SCREEN
        ),
        "Detail, Settings",
    );
}

#[test]
fn rejects_duplicate_and_unreachable_arms() {
    rejects(
        &format!(
            "{}var screen = Screen.List\nmatch screen {{\n    List {{ print(1) }}\n    List {{ print(2) }}\n    _ {{ print(3) }}\n}}\n",
            SCREEN
        ),
        "Duplicate match arm",
    );
    rejects(
        &format!(
            "{}var screen = Screen.List\nmatch screen {{\n    _ {{ print(1) }}\n    List {{ print(2) }}\n}}\n",
            SCREEN
        ),
        "This match arm is unreachable",
    );
    rejects(
        &format!(
            "{}var screen = Screen.List\nmatch screen {{\n    List {{ print(1) }}\n    Detail {{ print(2) }}\n    Settings {{ print(3) }}\n    _ {{ print(4) }}\n}}\n",
            SCREEN
        ),
        "unreachable",
    );
}

#[test]
fn rejects_empty_match_and_non_enum_target() {
    rejects(
        &format!("{}var screen = Screen.List\nmatch screen {{}}\n", SCREEN),
        "not exhaustive",
    );
    rejects("match 42 {\n    _ { print(1) }\n}\n", "match requires an enum");
}

#[test]
fn rejects_empty_parens_forms() {
    rejects(
        "enum Shape {\n    Point()\n    Circle\n}\nprint(Shape.Circle)\n",
        "without parentheses",
    );
    rejects(
        &format!("{}print(Screen.List())\n", SCREEN),
        "without parentheses",
    );
    rejects(
        &format!(
            "{}var screen = Screen.List\nmatch screen {{\n    List() {{ print(1) }}\n    _ {{ print(2) }}\n}}\n",
            SCREEN
        ),
        "without parentheses",
    );
}

#[test]
fn generic_declarations_accepted() {
    // Generics and Option/Result landed in slice 3.
    accepts("enum Shape {\n    Point\n    Circle(Float)\n}\nprint(Shape.Point)\n");
    accepts("enum Box<T> {\n    Full(T)\n    Empty\n}\nprint(Box.Full(1))\n");
    accepts("print(Option.Some(1))\n");
}

#[test]
fn rejects_namespace_collisions() {
    // struct vs enum, both orders
    rejects(
        "struct Screen {\n    x: Int\n}\nenum Screen {\n    List\n}\nprint(1)\n",
        "already used by a struct",
    );
    rejects(
        "enum Screen {\n    List\n}\nstruct Screen {\n    x: Int\n}\nprint(1)\n",
        "already used by an enum",
    );
    // builtin type name, reserved Option/Result, builtin action name
    rejects("enum Int {\n    A\n}\nprint(1)\n", "type name 'Int' is reserved");
    rejects("enum Option {\n    A\n}\nprint(1)\n", "reserved");
    rejects("enum Result {\n    A\n}\nprint(1)\n", "reserved");
    rejects("enum print {\n    A\n}\nprint(1)\n", "built-in action");
    // duplicate enum, duplicate variant, empty enum, wildcard variant
    rejects(
        "enum A {\n    X\n}\nenum A {\n    Y\n}\nprint(1)\n",
        "already declared",
    );
    rejects("enum A {\n    X\n    X\n}\nprint(1)\n", "two variants named 'X'");
    rejects("enum A {\n}\nprint(1)\n", "no variants");
    rejects("enum A {\n    _\n}\nprint(1)\n", "cannot be named '_'");
}

#[test]
fn rejects_enum_name_as_variable() {
    rejects(
        &format!("{}var Screen = 1\nprint(Screen)\n", SCREEN),
        "it is an enum name",
    );
    rejects(
        &format!(
            "{}action show(Screen) {{\n    print(Screen)\n}}\nshow(1)\n",
            SCREEN
        ),
        "it is an enum name",
    );
    rejects(&format!("{}print(Screen)\n", SCREEN), "not a value");
}

#[test]
fn rejects_variant_assignment_and_field_access() {
    rejects(
        &format!("{}Screen.List = Screen.Detail\n", SCREEN),
        "an enum value is not a variable",
    );
    rejects(
        &format!("{}var screen = Screen.List\nprint(screen.List)\n", SCREEN),
        "have no fields",
    );
}

#[test]
fn rejects_wrong_qualifier_and_unknown_names() {
    rejects(
        &format!(
            "{}enum Mode {{\n    On\n    Off\n}}\nvar screen = Screen.List\nmatch screen {{\n    Mode.On {{ print(1) }}\n    _ {{ print(2) }}\n}}\n",
            SCREEN
        ),
        "qualified with 'Mode'",
    );
    rejects("print(Nope.List)\n", "Undefined variable 'Nope'");
    rejects(
        "struct Point {\n    x: Int\n}\nprint(Point.x)\n",
        "is a struct, not a value",
    );
    rejects(
        &format!("{}let p = Screen {{}}\nprint(p)\n", SCREEN),
        "is an enum, not a struct",
    );
}

#[test]
fn rejects_type_mismatch_and_ordering() {
    rejects(
        &format!("{}var screen = Screen.List\nscreen = 42\n", SCREEN),
        "Type mismatch",
    );
    rejects(
        &format!("{}print(Screen.List < Screen.Detail)\n", SCREEN),
        "Comparison requires matching numeric types",
    );
    rejects(
        &format!("{}print(Screen.List + Screen.Detail)\n", SCREEN),
        "Addition requires",
    );
}

#[test]
fn rejects_same_line_space_separated_variants() {
    rejects(
        "enum A {\n    X Y\n}\nprint(A.X)\n",
        "Expected a comma or newline between enum variants",
    );
}

#[test]
fn accepts_action_named_like_enum() {
    // An action may share an enum's name; only value names are banned.
    accepts(&format!(
        "{}action Screen() {{\n    print(\"action\")\n}}\nScreen()\nprint(Screen.List)\n",
        SCREEN
    ));
}

// ---- Slice 2: payload variants ----

const SHAPE: &str =
    "enum Shape {\n    Point\n    Circle(Float)\n    Rect(Float, Float)\n    Label(String)\n}\n";

#[test]
fn payload_construction_print_and_match() {
    let out = run_native(
        "payload_basic",
        &format!(
            "{}var shape = Shape.Circle(2.0)\nprint(shape)\nprint(Shape.Point)\nprint(Shape.Rect(3.0, 4.5))\nprint(Shape.Label(\"hi\"))\nmatch shape {{\n    Point {{ print(\"point\") }}\n    Circle(r) {{ print(r) }}\n    Rect(w, h) {{ print(w + h) }}\n    Label(text) {{ print(text) }}\n}}\nshape = Shape.Rect(1.5, 2.5)\nmatch shape {{\n    Shape.Circle(_) {{ print(\"circle\") }}\n    Shape.Rect(w, _) {{ print(w) }}\n    _ {{ print(\"other\") }}\n}}\n",
            SHAPE
        ),
    );
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        stdout(&out),
        "Shape.Circle(2.0)\nShape.Point\nShape.Rect(3.0, 4.5)\nShape.Label(hi)\n2.0\n1.5\n"
    );
}

#[test]
fn payload_equality() {
    let out = run_native(
        "payload_eq",
        &format!(
            "{}print(Shape.Circle(2.0) == Shape.Circle(2.0))\nprint(Shape.Circle(2.0) == Shape.Circle(3.0))\nprint(Shape.Circle(2.0) == Shape.Point)\nprint(Shape.Label(\"a\") == Shape.Label(\"a\"))\nprint(Shape.Label(\"a\") != Shape.Label(\"b\"))\nvar zero = 0.0\nprint(Shape.Circle(zero / zero) == Shape.Circle(zero / zero))\nenum Wrap {{\n    Some(Shape)\n    None\n}}\nprint(Wrap.Some(Shape.Circle(1.0)) == Wrap.Some(Shape.Circle(1.0)))\nprint(Wrap.Some(Shape.Circle(1.0)) == Wrap.None)\nprint(Wrap.Some(Shape.Label(\"x\")))\nstruct Page {{\n    shape: Shape\n}}\nlet a = Page {{ shape: Shape.Circle(2.0) }}\nlet b = Page {{ shape: Shape.Circle(2.0) }}\nlet c = Page {{ shape: Shape.Circle(3.0) }}\nprint(a)\nprint(a == b)\nprint(a == c)\n",
            SHAPE
        ),
    );
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        stdout(&out),
        "true\nfalse\nfalse\ntrue\ntrue\nfalse\ntrue\nfalse\nWrap.Some(Shape.Label(x))\nPage{shape: Shape.Circle(2.0)}\ntrue\nfalse\n"
    );
}

#[test]
fn match_bindings_heap_owned_target_and_return() {
    // Heap payload binding from an owned target (action return): the
    // binding retains the payload, the target is released, and a
    // return from the arm releases the binding at function exit.
    let out = run_native(
        "payload_binding",
        &format!(
            "{}action make() {{\n    return Shape.Label(\"made\" + \"!\")\n}}\naction describe(shape) {{\n    match shape {{\n        Label(text) {{ return text }}\n        Circle(r) {{ return \"circle\" }}\n        _ {{ return \"other\" }}\n    }}\n}}\nprint(describe(make()))\nprint(describe(Shape.Circle(1.0)))\nmatch make() {{\n    Label(text) {{ print(text) }}\n    _ {{ print(\"other\") }}\n}}\nvar i = 0\nvar total = 0\nwhile i < 1000 {{\n    match Shape.Label(\"x\") {{\n        Label(text) {{ total = total + len(text) }}\n        _ {{ total = total + 100 }}\n    }}\n    i = i + 1\n}}\nprint(total)\n",
            SHAPE
        ),
    );
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(stdout(&out), "made!\ncircle\nmade!\n1000\n");
}

#[test]
fn match_binding_survives_target_reassign() {
    // The binding is an owned slot: reassigning the target variable
    // inside the arm must not dangle it.
    let out = run_native(
        "payload_binding_alias",
        &format!(
            "{}var shape = Shape.Label(\"keep\" + \"me\")\nmatch shape {{\n    Label(text) {{\n        shape = Shape.Point\n        print(text)\n    }}\n    _ {{ print(\"other\") }}\n}}\nprint(shape)\n",
            SHAPE
        ),
    );
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(stdout(&out), "keepme\nShape.Point\n");
}

#[test]
fn recursive_list_deep_release_and_equality() {
    // A million-deep Cons chain: release tail-loops through the last
    // heap payload, so dropping it does not overflow the stack.
    // Equality tail-compares the same way.
    let out = run_native(
        "payload_list",
        "enum List {\n    Cons(Int, List)\n    Nil\n}\naction build(n) {\n    var list = List.Nil\n    var i = 0\n    while i < n {\n        list = List.Cons(i, list)\n        i = i + 1\n    }\n    return list\n}\nvar deep = build(1000000)\nmatch deep {\n    Cons(head, _) { print(head) }\n    Nil { print(\"empty\") }\n}\ndeep = List.Nil\nprint(deep)\nlet a = build(100000)\nlet b = build(100000)\nprint(a == b)\n",
    );
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(stdout(&out), "999999\nList.Nil\ntrue\n");
}

#[test]
fn payload_enum_in_array_and_action_overload() {
    let out = run_native(
        "payload_array",
        &format!(
            "{}var shapes = [Shape.Point, Shape.Circle(1.0)]\nappend(shapes, Shape.Label(\"end\"))\nprint(len(shapes))\nprint(shapes[1])\nprint(shapes[2])\nshapes[0] = Shape.Circle(9.0)\nprint(shapes[0])\nvar empty = []\nappend(empty, Shape.Circle(0.5))\nprint(empty[0])\naction show(shape) {{\n    print(\"shape\")\n}}\naction show(n) {{\n    print(n + 1)\n}}\nshow(Shape.Point)\nshow(41)\n",
            SHAPE
        ),
    );
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        stdout(&out),
        "3\nShape.Circle(1.0)\nShape.Label(end)\nShape.Circle(9.0)\nShape.Circle(0.5)\nshape\n42\n"
    );
}

#[test]
fn array_payload_enum_match() {
    // An enum may carry an array payload; it just cannot be printed
    // or compared as a whole (see rejects_payload_shapes).
    let out = run_native(
        "payload_array_carrier",
        "enum Bag {\n    Items([Int])\n    Empty\n}\nvar bag = Bag.Items([1, 2, 3])\nmatch bag {\n    Items(items) { print(len(items)) }\n    Empty { print(0) }\n}\nbag = Bag.Empty\nmatch bag {\n    Items(items) { print(len(items)) }\n    Empty { print(0) }\n}\n",
    );
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(stdout(&out), "3\n0\n");
}

#[test]
fn ui_state_payload_enum() {
    let out = run_headless(
        "ui_payload",
        &format!(
            "{}app(\"Shapes\") {{\n    state shape = Shape.Point\n    Window {{\n        title(\"Shapes\")\n        size(400, 300)\n        Column {{\n            Button(\"Circle\") {{\n                on_click {{ shape = Shape.Circle(2.0) }}\n            }}\n            if shape == Shape.Point {{\n                Text(\"point\")\n            }} else {{\n                Text(\"not point\")\n            }}\n            Text(shape)\n        }}\n    }}\n}}\n",
            SHAPE
        ),
        "click Circle\nquit\n",
    );
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    let text = stdout(&out);
    assert!(text.contains("Text point"), "initial:\n{}", text);
    assert!(text.contains("Text Shape.Point"), "initial:\n{}", text);
    assert!(text.contains("Text not point"), "after click:\n{}", text);
    assert!(text.contains("Text Shape.Circle(2.0)"), "after click:\n{}", text);
}

#[test]
fn import_payload_enum_from_another_file() {
    let dir = PathBuf::from(format!(
        "target/enum-tests/import-payload-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("shapes.nexa"),
        "enum Shape {\n    Point\n    Circle(Float)\n}\n",
    )
    .unwrap();
    fs::write(
        dir.join("main.nexa"),
        "import \"shapes.nexa\"\nvar shape = Shape.Circle(2.0)\nprint(shape)\nmatch shape {\n    Point { print(\"point\") }\n    Circle(r) { print(r) }\n}\n",
    )
    .unwrap();
    let bin = dir.join("program");
    compile_file_to_binary(
        &dir.join("main.nexa"),
        bin.to_str().unwrap(),
        &ImportContext::empty(),
    )
    .unwrap_or_else(|e| panic!("compilation failed:\n{}", e));
    let output = Command::new(&bin)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("execute binary");
    let _ = fs::remove_dir_all(&dir);
    assert!(output.status.success());
    assert_eq!(stdout(&output), "Shape.Circle(2.0)\n2.0\n");
}

#[test]
fn rc_cycle_leaks_but_does_not_crash() {
    // Reference cycles are a documented leak-only limit: building
    // one must not crash or double-free at exit.
    let out = run_native(
        "payload_cycle",
        "enum Wrap {\n    Some(Node)\n    None\n}\nstruct Node {\n    next: Wrap\n}\nvar wrap = Wrap.None\nvar node = Node { next: wrap }\nwrap = Wrap.Some(node)\nnode.next = wrap\nprint(\"done\")\n",
    );
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(stdout(&out), "done\n");
}

#[test]
fn rejects_payload_shapes() {
    // Construction shape errors.
    rejects(
        &format!("{}print(Shape.Circle)\n", SHAPE),
        "carries a payload; give it 1 argument(s)",
    );
    rejects(
        &format!("{}print(Shape.Circle(1.0, 2.0))\n", SHAPE),
        "expects 1 argument(s), but received 2",
    );
    rejects(
        &format!("{}print(Shape.Point(1))\n", SHAPE),
        "carries no payload, but 1 argument(s) were given",
    );
    rejects(
        &format!("{}print(Shape.Circle(\"big\"))\n", SHAPE),
        "Type mismatch",
    );
    // Pattern shape errors.
    rejects(
        &format!(
            "{}var shape = Shape.Point\nmatch shape {{\n    Circle {{ print(1) }}\n    _ {{ print(2) }}\n}}\n",
            SHAPE
        ),
        "carries a payload; bind it in the pattern",
    );
    rejects(
        &format!(
            "{}var shape = Shape.Point\nmatch shape {{\n    Rect(w) {{ print(w) }}\n    _ {{ print(2) }}\n}}\n",
            SHAPE
        ),
        "carries 2 payload value(s), but the pattern binds 1",
    );
    rejects(
        &format!(
            "{}var shape = Shape.Point\nmatch shape {{\n    Rect(w, w) {{ print(w) }}\n    _ {{ print(2) }}\n}}\n",
            SHAPE
        ),
        "Duplicate binding 'w'",
    );
    rejects(
        &format!(
            "{}var shape = Shape.Point\nmatch shape {{\n    Point {{ print(1) }}\n    Circle(r) {{ print(r) }}\n}}\n",
            SHAPE
        ),
        "not exhaustive",
    );
    // Array-carrying enums cannot be printed or compared; the error
    // names the offending variant.
    rejects(
        "enum Bag {\n    Items([Int])\n    Empty\n}\nprint(Bag.Empty)\n",
        "variant 'Items' of enum 'Bag' carries an array",
    );
    rejects(
        "enum Bag {\n    Items([Int])\n    Empty\n}\nprint(Bag.Empty == Bag.Empty)\n",
        "variant 'Items' of enum 'Bag' carries an array",
    );
    // Struct array fields stay rejected (separate decision).
    rejects(
        "struct Bag {\n    items: [Int]\n}\nprint(1)\n",
        "Array field types are not supported yet",
    );
}

// ---------------------------------------------------------------------------
// Slice 3: generic enums and the Option/Result prelude.
// ---------------------------------------------------------------------------

#[test]
fn option_and_result_construction_print_match() {
    let out = run_native(
        "option_result",
        "var a = Option.Some(1)\nprint(a)\nprint(Option.Some(\"x\"))\nprint(Option.Some(Option.Some(2)))\nmatch a {\n    Some(n) { print(n + 1) }\n    None { print(\"none\") }\n}\nvar r = Result.Ok(\"data\")\nr = Result.Err(\"oops\")\nr = Result.Ok(\"data\")\nprint(r)\nmatch r {\n    Ok(text) { print(text) }\n    Err(msg) { print(msg) }\n}\nprint(Option.Some(1) == Option.Some(1))\nprint(Option.Some(1) == Option.None)\nprint(Result.Err(\"e\") != Result.Ok(\"e\"))\n",
    );
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        stdout(&out),
        "Option.Some(1)\nOption.Some(x)\nOption.Some(Option.Some(2))\n2\nResult.Ok(data)\ndata\ntrue\nfalse\ntrue\n"
    );
}

#[test]
fn result_both_paths_merge_partial_types() {
    // Ok on one path, Err on the other: the return type merges
    // Result<String, ?> with Result<?, String>.
    let out = run_native(
        "result_both_paths",
        "action load(ok) {\n    if ok {\n        return Result.Ok(\"data\")\n    }\n    return Result.Err(\"missing\")\n}\nprint(load(true))\nprint(load(false))\nmatch load(false) {\n    Ok(text) { print(text) }\n    Err(msg) { print(msg) }\n}\n",
    );
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(stdout(&out), "Result.Ok(data)\nResult.Err(missing)\nmissing\n");
}

#[test]
fn partial_types_pinned_by_context() {
    // Assignment, array element, append, struct field, equality,
    // argument and match contexts all pin a bare None/Ok.
    let out = run_native(
        "partial_contexts",
        "var a = Option.Some(1)\na = Option.None\nprint(a)\nvar xs = [Option.Some(1), Option.None]\nappend(xs, Option.None)\nprint(xs[1])\nprint(xs[2])\nstruct Holder {\n    value: Option<Int>\n}\nvar h = Holder { value: Option.None }\nprint(h)\nprint(a == Option.None)\naction show(x) {\n    print(x)\n}\nshow(Option.Some(1))\nshow(Option.None)\nmatch a {\n    Some(n) { print(n) }\n    None { print(\"matched none\") }\n}\n",
    );
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        stdout(&out),
        "Option.None\nOption.None\nOption.None\nHolder{value: Option.None}\ntrue\nOption.Some(1)\nOption.None\nmatched none\n"
    );
}

#[test]
fn explicit_type_arguments() {
    let out = run_native(
        "explicit_type_args",
        "print(Option<Int>.None)\nprint(Result<String, String>.Err(\"bad\"))\nvar a = Option<[Int]>.Some([1, 2])\nmatch a {\n    Some(xs) { print(len(xs)) }\n    None { print(0) }\n}\n",
    );
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(stdout(&out), "Option.None\nResult.Err(bad)\n2\n");
    rejects("print(Option<Int, Int>.None)\n", "takes 1 type argument(s), got 2");
    rejects("print(Option<Int>.Some(\"x\"))\n", "Type mismatch");
    rejects(
        "enum Screen {\n    List\n}\nprint(Screen<Int>.List)\n",
        "takes 0 type argument(s), got 1",
    );
}

#[test]
fn user_generic_enum() {
    let out = run_native(
        "user_generic",
        "enum Pair<A, B> {\n    Both(A, B)\n    OnlyA(A)\n    Neither\n}\nvar p = Pair.Both(1, \"x\")\nprint(p)\nmatch p {\n    Both(n, s) { print(s) }\n    OnlyA(n) { print(n) }\n    Neither { print(\"neither\") }\n}\nvar q = Pair.Both(2, \"y\")\nq = Pair.OnlyA(2)\nq = Pair.Neither\nprint(q)\nprint(Pair.Both(1, \"x\") == Pair.Both(1, \"x\"))\n",
    );
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(stdout(&out), "Pair.Both(1, x)\nx\nPair.Neither\ntrue\n");
}

#[test]
fn generic_recursive_and_mutual() {
    // Equal-size recursion, a parameter swap, and mutual recursion
    // are all fine; only expanding recursion is rejected.
    accepts(
        "enum Chain<T> {\n    Link(T, Chain<T>)\n    End\n}\nvar c = Chain.Link(1, Chain.Link(2, Chain.End))\nprint(c)\n",
    );
    accepts(
        "enum Flip<A, B> {\n    F(A, Flip<B, A>)\n    Done\n}\nvar f = Flip.F(1, Flip.F(\"x\", Flip.Done))\nprint(f)\n",
    );
    accepts(
        "enum Ping<T> {\n    P(T, Pong<T>)\n    Stop\n}\nenum Pong<T> {\n    Q(T, Ping<T>)\n    Halt\n}\nvar p = Ping.P(1, Pong.Q(2, Ping.Stop))\nprint(p)\n",
    );
    rejects(
        "enum Bad<T> {\n    Wrap(Bad<Option<T>>)\n    Leaf(T)\n}\nprint(1)\n",
        "larger instantiation of itself",
    );
    rejects(
        "enum A<T> {\n    Wrap(B<Option<T>>)\n    Leaf(T)\n}\nenum B<T> {\n    Wrap(A<T>)\n    Leaf(T)\n}\nprint(1)\n",
        "larger instantiation of itself",
    );
}

#[test]
fn rejects_generic_declaration_errors() {
    rejects(
        "enum Phantom<T> {\n    A(Int)\n}\nprint(1)\n",
        "never used in a variant payload",
    );
    rejects(
        "enum Dup<T, T> {\n    A(T)\n}\nprint(1)\n",
        "declares the type parameter 'T' twice",
    );
    rejects(
        "enum Many<A, B, C, D, E> {\n    V(A, B, C, D, E)\n}\nprint(1)\n",
        "at most 4 are supported",
    );
    rejects(
        "enum Collide<Int> {\n    A(Int)\n}\nprint(1)\n",
        "same name as a type",
    );
    rejects(
        "enum Collide<Option> {\n    A(Option)\n}\nprint(1)\n",
        "same name as a type",
    );
    rejects(
        "struct Thing {\n    x: Int\n}\nenum Collide<Thing> {\n    A(Thing)\n}\nprint(1)\n",
        "same name as a type",
    );
    // Wrong type-argument counts in declarations.
    rejects(
        "struct Holder {\n    value: Option\n}\nprint(1)\n",
        "needs 1 type argument(s), got 0",
    );
    rejects(
        "struct Holder {\n    value: Option<Int, Int>\n}\nprint(1)\n",
        "needs 1 type argument(s), got 2",
    );
    rejects(
        "struct Holder {\n    value: Int<String>\n}\nprint(1)\n",
        "does not take type arguments",
    );
    // A struct field may not hide an array inside type arguments.
    rejects(
        "struct Holder {\n    value: Option<[Int]>\n}\nprint(1)\n",
        "Array field types are not supported yet",
    );
    // But an enum payload may.
    accepts(
        "enum Holder {\n    Value(Option<[Int]>)\n    Empty\n}\nvar h = Holder.Value(Option.Some([1]))\nmatch h {\n    Value(v) { print(1) }\n    Empty { print(0) }\n}\n",
    );
}

#[test]
fn rejects_unpinned_generic_values() {
    rejects(
        "let a = Option.None\nprint(a)\n",
        "Cannot infer the type argument of this Option value",
    );
    rejects(
        "print(Option.None)\n",
        "Cannot infer the type argument of this Option value",
    );
    rejects(
        "action only_ok() {\n    return Result.Ok(1)\n}\nprint(only_ok())\n",
        "Cannot infer the type argument",
    );
    rejects(
        "action describe(x) {\n    if x == Option.Some(1) { print(1) }\n}\naction describe(x) {\n    if x == Option.Some(\"a\") { print(2) }\n}\ndescribe(Option.None)\n",
        "Cannot determine which overload",
    );
    // The same action is fine when the caller pins the error type.
    accepts(
        "action only_ok() {\n    return Result.Ok(1)\n}\nvar r = Result.Err(\"e\")\nr = only_ok()\nprint(r)\n",
    );
}

#[test]
fn generic_in_array_struct_global_and_overload() {
    let out = run_native(
        "generic_containers",
        "var current = Option.Some(\"ready\")\nstruct Holder {\n    value: Result<Int, String>\n}\nvar h = Holder { value: Result.Ok(3) }\nprint(h)\nvar xs = [Option.Some(1), Option.Some(2)]\nprint(xs[0])\naction describe(x) {\n    if x == Option.Some(1) {\n        print(\"int one\")\n    } else {\n        print(\"int other\")\n    }\n}\naction describe(x) {\n    if x == Option.Some(\"a\") {\n        print(\"string a\")\n    } else {\n        print(\"string other\")\n    }\n}\ndescribe(Option.Some(1))\ndescribe(Option.Some(\"a\"))\nprint(current)\n",
    );
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        stdout(&out),
        "Holder{value: Result.Ok(3)}\nOption.Some(1)\nint one\nstring a\nOption.Some(ready)\n"
    );
}

#[test]
fn generic_heap_payload_rc() {
    // Heap payloads through generic instantiations: strings and
    // nested options retained/released without leak or double-free
    // (a crash or corrupted output would show here).
    let out = run_native(
        "generic_rc",
        "var i = 0\nvar total = 0\nwhile i < 200000 {\n    var r = Result<String, String>.Ok(\"value\")\n    match r {\n        Ok(text) { total = total + len(text) }\n        Err(msg) { total = total + len(msg) }\n    }\n    var n = Option.Some(Option.Some(\"x\"))\n    match n {\n        Some(inner) {\n            match inner {\n                Some(s) { total = total + len(s) }\n                None { total = total + 100 }\n            }\n        }\n        None { total = total + 100 }\n    }\n    i = i + 1\n}\nprint(total)\n",
    );
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(stdout(&out), "1200000\n");
}

#[test]
fn ui_state_generic_enum() {
    let out = run_headless(
        "ui_generic",
        "app(\"Loader\") {\n    state result = Result.Err(\"not loaded\")\n    Window {\n        title(\"Loader\")\n        size(400, 300)\n        Column {\n            Button(\"Load\") {\n                on_click { result = Result.Ok(\"data\") }\n            }\n            Text(result)\n        }\n    }\n}\n",
        "click Load\nquit\n",
    );
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    let text = stdout(&out);
    assert!(text.contains("Text Result.Err(not loaded)"), "initial:\n{}", text);
    assert!(text.contains("Text Result.Ok(data)"), "after click:\n{}", text);
}

#[test]
fn import_generic_enum_from_another_file() {
    let dir = PathBuf::from(format!(
        "target/enum-tests/import-generic-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("box.nexa"),
        "enum Box<T> {\n    Full(T)\n    Empty\n}\n",
    )
    .unwrap();
    fs::write(
        dir.join("main.nexa"),
        "import \"box.nexa\"\nvar b = Box.Full(\"gift\")\nprint(b)\nmatch b {\n    Full(v) { print(v) }\n    Empty { print(\"empty\") }\n}\nprint(Option.Some(1))\n",
    )
    .unwrap();
    let bin = dir.join("program");
    compile_file_to_binary(
        &dir.join("main.nexa"),
        bin.to_str().unwrap(),
        &ImportContext::empty(),
    )
    .unwrap_or_else(|e| panic!("compilation failed:\n{}", e));
    let output = Command::new(&bin)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("execute binary");
    let _ = fs::remove_dir_all(&dir);
    assert!(output.status.success());
    assert_eq!(stdout(&output), "Box.Full(gift)\ngift\nOption.Some(1)\n");
}
