//! Enum slice 1 tests: payload-less enums — declaration, qualified
//! construction, singletons, equality, print, exhaustive match, and
//! the namespace/error rules. Payloads, generics and Option/Result
//! are later slices and must reject cleanly for now.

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
fn rejects_payload_and_generic_declarations_for_now() {
    rejects(
        "enum Shape {\n    Point\n    Circle(Float)\n}\nprint(Shape.Point)\n",
        "not supported yet",
    );
    rejects(
        "enum Box<T> {\n    Full\n    Empty\n}\nprint(Box.Full)\n",
        "not supported yet",
    );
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
