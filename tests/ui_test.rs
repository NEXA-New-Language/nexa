//! NEXA UI 1.0 tests: parsing, semantic analysis and native execution
//! (headless backend) of UI programs from the specification.

use nexa::{analyze_source, compile_to_binary, parse_source};
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

const COUNTER: &str = include_str!("../examples/ui_counter.nexa");
const FORM: &str = include_str!("../examples/ui_form.nexa");
const CALCULATOR: &str = include_str!("../examples/ui_calculator.nexa");

fn accepts(source: &str) {
    let result = analyze_source("test.nexa", source);
    assert!(
        result.is_ok(),
        "Expected valid UI source, got: {:?}",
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
    assert_eq!(result.unwrap_err().kind, "Semantic Error");
}

fn parse_rejects(source: &str) {
    assert!(
        parse_source("test.nexa", source).is_err(),
        "Expected parse error, but source was accepted:\n{}",
        source
    );
}

fn run_headless(name: &str, source: &str, stdin_input: &str) -> Output {
    let dir = PathBuf::from(format!(
        "target/ui-tests/{}-{}-{}",
        name,
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("program");
    compile_to_binary(&format!("{}.nexa", name), source, bin.to_str().unwrap())
        .unwrap_or_else(|e| panic!("UI compilation failed for {}:\n{}", name, e));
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
    let _ = fs::remove_dir_all(&dir);
    output
}

#[test]
fn parses_spec_counter_example() {
    accepts(COUNTER);
    let program = parse_source("counter.nexa", COUNTER).unwrap();
    assert_eq!(program.statements.len(), 1);
    match &program.statements[0] {
        nexa::syntax::ast::Stmt::UiApp { app, .. } => {
            assert_eq!(app.name, "Counter");
            assert_eq!(app.states.len(), 1);
            assert_eq!(app.states[0].name.name, "count");
            assert!(app.window.is_some());
        }
        other => panic!("Expected Stmt::UiApp, got {:?}", other),
    }
}

#[test]
fn accepts_full_component_surface() {
    accepts(FORM);
}

#[test]
fn accepts_all_layouts_and_properties() {
    accepts(
        r##"
app("Layouts") {
    state label = "Hi"
    state on = true

    Window {
        title("Layouts")
        size(800, 600)
        width(800)
        height(600)
        padding(4)
        margin(2)
        background("#FFFFFF")
        align("center")
        visible(true)

        Row {
            spacing(6)
            padding(10)
            Container {
                Text(label)
                Text(1)
                Text(2.5)
                Text(on)
                Spacer
                Divider
                Image("a.png")
            }
        }
    }
}
"##,
    );
}

#[test]
fn accepts_button_without_handler_and_textfield_without_handler() {
    accepts(
        r#"
app("Plain") {
    state name = "x"
    state ok = false

    Window {
        Column {
            Button("No-op") {
            }
            TextField(name) {
            }
            Checkbox(ok) {
            }
        }
    }
}
"#,
    );
}

#[test]
fn rejects_missing_window() {
    rejects(
        r#"
app("NoWindow") {
    state count = 0
}
"#,
    );
}

#[test]
fn rejects_two_windows() {
    parse_rejects(
        r#"
app("Two") {
    Window {
    }
    Window {
    }
}
"#,
    );
}

#[test]
fn rejects_app_mixed_with_plain_statements() {
    rejects(
        r#"
let x = 1
app("Mixed") {
    Window {
    }
}
"#,
    );
}

#[test]
fn rejects_unknown_component() {
    parse_rejects(
        r#"
app("Bad") {
    Window {
        Column {
            Slider(50)
        }
    }
}
"#,
    );
}

#[test]
fn rejects_unknown_property() {
    parse_rejects(
        r##"
app("Bad") {
    Window {
        Column {
            colour("#FFFFFF")
            Text("x")
        }
    }
}
"##,
    );
}

#[test]
fn rejects_duplicate_property() {
    rejects(
        r#"
app("Bad") {
    Window {
        Column {
            spacing(4)
            spacing(8)
            Text("x")
        }
    }
}
"#,
    );
}

#[test]
fn rejects_window_only_property_on_layout() {
    rejects(
        r#"
app("Bad") {
    Window {
        Column {
            title("Nope")
            Text("x")
        }
    }
}
"#,
    );
}

#[test]
fn rejects_bad_background_color() {
    rejects(
        r#"
app("Bad") {
    Window {
        Column {
            background("red")
            Text("x")
        }
    }
}
"#,
    );
}

#[test]
fn rejects_size_with_wrong_arity_or_type() {
    rejects(
        r#"
app("Bad") {
    Window {
        size(480)
    }
}
"#,
    );
    rejects(
        r#"
app("Bad") {
    Window {
        size(480.5, 320)
    }
}
"#,
    );
}

#[test]
fn rejects_textfield_bound_to_non_state() {
    rejects(
        r#"
app("Bad") {
    state name = "x"

    Window {
        Column {
            TextField("literal") {
                on_change(value) {
                    name = value
                }
            }
        }
    }
}
"#,
    );
}

#[test]
fn rejects_textfield_bound_to_wrong_type() {
    rejects(
        r#"
app("Bad") {
    state count = 0

    Window {
        Column {
            TextField(count) {
                on_change(value) {
                    print(value)
                }
            }
        }
    }
}
"#,
    );
}

#[test]
fn rejects_checkbox_bound_to_wrong_type() {
    rejects(
        r#"
app("Bad") {
    state name = "x"

    Window {
        Column {
            Checkbox(name) {
                on_change(value) {
                    print(value)
                }
            }
        }
    }
}
"#,
    );
}

#[test]
fn accepts_checkbox_with_label() {
    // Literal label, String state label, and a computed label; the
    // one-argument form keeps working alongside them.
    accepts(
        r#"
app("Labels") {
    state caption = "同意する"
    state agree = false
    state mail = false
    state plain = true

    Window {
        Column {
            Checkbox("Agree to terms", agree) {
                on_change(value) {
                    agree = value
                }
            }
            Checkbox(caption, mail) {
                on_change(value) {
                    mail = value
                }
            }
            Checkbox("Mail: " + caption, mail) {
            }
            Checkbox(plain) {
            }
        }
    }
}
"#,
    );
}

#[test]
fn rejects_checkbox_label_of_wrong_type() {
    rejects(
        r#"
app("Bad") {
    state checked = false

    Window {
        Column {
            Checkbox(42, checked) {
                on_change(value) {
                    checked = value
                }
            }
        }
    }
}
"#,
    );
}

#[test]
fn rejects_labeled_checkbox_bound_to_wrong_type() {
    rejects(
        r#"
app("Bad") {
    state name = "x"

    Window {
        Column {
            Checkbox("Agree", name) {
                on_change(value) {
                    print(value)
                }
            }
        }
    }
}
"#,
    );
}

#[test]
fn rejects_checkbox_label_without_state() {
    rejects(
        r#"
app("Bad") {
    state checked = false

    Window {
        Column {
            Checkbox("Agree") {
                on_change(value) {
                    checked = value
                }
            }
        }
    }
}
"#,
    );
}

#[test]
fn parse_rejects_checkbox_with_too_many_arguments() {
    parse_rejects(
        r#"
app("Bad") {
    state checked = false

    Window {
        Column {
            Checkbox("Agree", checked, checked) {
            }
        }
    }
}
"#,
    );
}

#[test]
fn labeled_checkbox_snapshot_and_toggle_by_state_key() {
    // The snapshot shows the label; the headless toggle key stays the
    // bound variable's name, not the label.
    let out = run_headless(
        "checkbox_label",
        r#"
app("Labels") {
    state caption = "同意する"
    state agree = false

    Window {
        title("Labels")
        size(300, 200)

        Column {
            Checkbox(caption, agree) {
                on_change(value) {
                    agree = value
                    caption = "同意済み"
                }
            }
            Checkbox(agree) {
            }
        }
    }
}
"#,
        "toggle agree\nquit\n",
    );
    assert!(
        out.status.success(),
        "checkbox label program exited with {:?}, stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        stdout.contains("Checkbox 同意する false"),
        "initial snapshot:\n{}",
        stdout
    );
    // After the toggle the label re-evaluates and the plain form still
    // shows just the value.
    assert!(
        stdout.contains("Checkbox 同意済み true"),
        "after toggle:\n{}",
        stdout
    );
    assert!(stdout.contains("Checkbox true"), "plain form:\n{}", stdout);
}

#[test]
fn labeled_checkbox_inside_foreach() {
    // Exercises the ForEach (ctx) runtime call, whose seventh argument
    // goes on the stack on x86-64.
    let out = run_headless(
        "checkbox_label_foreach",
        r#"
app("Rows") {
    state names = ["Alpha", "Beta"]
    state picked = false

    Window {
        title("Rows")
        size(300, 200)

        Column {
            ForEach(name, i in names) {
                Checkbox(name, picked) {
                    on_change(value) {
                        picked = value
                    }
                }
            }
            Text(picked)
        }
    }
}
"#,
        "toggle picked\nquit\n",
    );
    assert!(
        out.status.success(),
        "foreach checkbox program exited with {:?}, stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("Checkbox Alpha false"), "rows:\n{}", stdout);
    assert!(stdout.contains("Checkbox Beta true"), "after toggle:\n{}", stdout);
}

#[test]
fn rejects_on_click_on_textfield() {
    parse_rejects(
        r#"
app("Bad") {
    state name = "x"

    Window {
        Column {
            TextField(name) {
                on_click {
                    print("nope")
                }
            }
        }
    }
}
"#,
    );
}

#[test]
fn rejects_on_change_on_button() {
    parse_rejects(
        r#"
app("Bad") {
    Window {
        Column {
            Button("B") {
                on_change(value) {
                    print(value)
                }
            }
        }
    }
}
"#,
    );
}

#[test]
fn rejects_state_type_mismatch_on_assign() {
    rejects(
        r#"
app("Bad") {
    state count = 0

    Window {
        Column {
            Button("B") {
                on_click {
                    count = "text"
                }
            }
        }
    }
}
"#,
    );
}

#[test]
fn rejects_duplicate_state() {
    rejects(
        r#"
app("Bad") {
    state count = 0
    state count = 1

    Window {
    }
}
"#,
    );
}

#[test]
fn rejects_text_of_void_value() {
    rejects(
        r#"
app("Bad") {
    Window {
        Column {
            Text(print("x"))
        }
    }
}
"#,
    );
}

#[test]
fn counter_clicks_update_state_and_rerender() {
    let out = run_headless(
        "counter",
        COUNTER,
        "click Increment\nclick Increment\nclick Reset\nquit\n",
    );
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
fn form_typing_and_toggle_update_state() {
    let out = run_headless(
        "form",
        FORM,
        "type name Alice\ntoggle checked\nquit\n",
    );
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

#[test]
fn headless_eof_exits_cleanly() {
    let out = run_headless("counter_eof", COUNTER, "");
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("Window Counter size=480x320"));
    assert!(stdout.contains("Button Increment"));
}

#[test]
fn accepts_calculator_example() {
    accepts(CALCULATOR);
}

#[test]
fn calculator_computes_and_guards_division_by_zero() {
    let out = run_headless(
        "calculator",
        CALCULATOR,
        "click 7\nclick +\nclick 8\nclick =\nclick C\nclick 9\nclick *\nclick 6\nclick =\nclick 8\nclick /\nclick 2\nclick =\nclick 5\nclick /\nclick 0\nclick =\nquit\n",
    );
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

#[test]
fn calculator_chains_operations() {
    let out = run_headless(
        "calculator_chain",
        CALCULATOR,
        "click 2\nclick +\nclick 3\nclick +\nclick 4\nclick =\nquit\n",
    );
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    let snapshots: Vec<&str> = stdout.split("Window Calculator size=320x420").collect();
    assert_eq!(snapshots.len(), 8, "expected 7 snapshots, got:\n{}", stdout);
    assert!(snapshots[7].contains("Text 9"), "2 + 3 + 4:\n{}", stdout);
}

// ---- UI 1.6 slice 1: ForEach list rendering ----

const TODOS: &str = r#"
struct Todo {
    title: String,
    done: Bool,
}

app("Todos") {
    state todos = [Todo { title: "Buy milk", done: false }, Todo { title: "Write code", done: true }]

    Window {
        title("Todos")
        size(400, 300)

        Column {
            spacing(8)
            padding(16)

            Button("Add") {
                on_click {
                    append(todos, Todo { title: "New task", done: false })
                }
            }

            ForEach(todo, i in todos) {
                Row {
                    Text(todo.title)
                    Text(todo.done)
                    Button("Toggle " + todo.title) {
                        on_click {
                            todo.done = todo.done == false
                        }
                    }
                    Button("Delete " + todo.title) {
                        on_click {
                            remove_at(todos, i)
                        }
                    }
                }
            }
        }
    }
}
"#;

#[test]
fn accepts_foreach_over_array_state() {
    accepts(TODOS);
}

#[test]
fn rejects_foreach_over_non_array() {
    rejects(
        r#"
app("Bad") {
    state n = 3

    Window {
        title("Bad")
        size(200, 200)

        ForEach(x, i in n) {
            Text(x)
        }
    }
}
"#,
    );
}

#[test]
fn rejects_foreach_over_missing_variable() {
    rejects(
        r#"
app("Bad") {
    state todos = [1, 2, 3]

    Window {
        title("Bad")
        size(200, 200)

        ForEach(x, i in nope) {
            Text(x)
        }
    }
}
"#,
    );
}

#[test]
fn parse_rejects_foreach_without_in() {
    parse_rejects(
        r#"
app("Bad") {
    state todos = [1, 2, 3]

    Window {
        title("Bad")
        size(200, 200)

        ForEach(x, i todos) {
            Text(x)
        }
    }
}
"#,
    );
}

#[test]
fn parse_rejects_foreach_without_index() {
    parse_rejects(
        r#"
app("Bad") {
    state todos = [1, 2, 3]

    Window {
        title("Bad")
        size(200, 200)

        ForEach(x in todos) {
            Text(x)
        }
    }
}
"#,
    );
}

#[test]
fn rejects_property_inside_foreach_template() {
    rejects(
        r#"
app("Bad") {
    state todos = [1, 2, 3]

    Window {
        title("Bad")
        size(200, 200)

        ForEach(x, i in todos) {
            spacing(8)
        }
    }
}
"#,
    );
}

#[test]
fn foreach_renders_add_toggle_and_delete() {
    let out = run_headless(
        "todos",
        TODOS,
        "click Toggle Buy milk\nclick Delete Write code\nclick Add\nquit\n",
    );
    assert!(
        out.status.success(),
        "todos exited with {:?}, stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    // Initial snapshot, then one snapshot per click.
    let snapshots: Vec<&str> = stdout.split("Window Todos size=400x300").collect();
    assert_eq!(snapshots.len(), 5, "expected 4 snapshots, got:\n{}", stdout);
    // Initial: two items, one done and one not.
    assert!(snapshots[1].contains("ForEach"), "initial:\n{}", stdout);
    assert!(snapshots[1].contains("Text Buy milk"), "initial:\n{}", stdout);
    assert!(snapshots[1].contains("Text Write code"), "initial:\n{}", stdout);
    assert_eq!(snapshots[1].matches("Text false").count(), 1, "initial:\n{}", stdout);
    assert_eq!(snapshots[1].matches("Text true").count(), 1, "initial:\n{}", stdout);
    // After toggling "Buy milk": both done.
    assert_eq!(snapshots[2].matches("Text false").count(), 0, "after toggle:\n{}", stdout);
    assert_eq!(snapshots[2].matches("Text true").count(), 2, "after toggle:\n{}", stdout);
    // After deleting "Write code": only "Buy milk" remains.
    assert!(snapshots[3].contains("Text Buy milk"), "after delete:\n{}", stdout);
    assert!(!snapshots[3].contains("Text Write code"), "after delete:\n{}", stdout);
    // After adding: "New task" appears next to "Buy milk".
    assert!(snapshots[4].contains("Text Buy milk"), "after add:\n{}", stdout);
    assert!(snapshots[4].contains("Text New task"), "after add:\n{}", stdout);
    assert!(!snapshots[4].contains("Text Write code"), "after add:\n{}", stdout);
}

#[test]
fn computed_button_label_clicks_the_right_button() {
    // Bug A (slice 1): a computed (owned) button label used to dangle
    // in the headless registry — the key pointed at a released string,
    // so `click` could miss or hit the wrong handler. The label here
    // is a concatenation on a plain button, outside any ForEach.
    let out = run_headless(
        "computed_label",
        r#"
app("Labels") {
    state word = "Go"
    state pressed = false

    Window {
        title("Labels")
        size(200, 200)

        Column {
            Button("Press " + word) {
                on_click {
                    pressed = true
                }
            }
            Text(pressed)
        }
    }
}
"#,
        "click Press Go\nquit\n",
    );
    assert!(
        out.status.success(),
        "labels exited with {:?}, stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let snapshots: Vec<&str> = stdout.split("Window Labels size=200x200").collect();
    assert_eq!(snapshots.len(), 3, "expected 2 snapshots, got:\n{}", stdout);
    assert!(snapshots[1].contains("Text false"), "initial:\n{}", stdout);
    assert!(snapshots[2].contains("Text true"), "after click:\n{}", stdout);
}

// ---- UI 1.6 slice 2: file save/load in a UI program ----

const NOTE_APP: &str = r#"
app("Note") {
    state note = load_text("note.txt")

    Window {
        title("Note")
        size(300, 200)

        Column {
            Text(note)
            Button("Save") {
                on_click {
                    save_text("note.txt", "saved note")
                    note = load_text("note.txt")
                }
            }
        }
    }
}
"#;

#[test]
fn ui_note_persists_across_restarts() {
    // Same directory for both runs: first launch has no note.txt
    // (load_text is ""), clicking Save writes it, and the second
    // launch restores it into state at startup.
    let dir = PathBuf::from(format!(
        "target/ui-tests/note-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("program");
    compile_to_binary("note.nexa", NOTE_APP, bin.to_str().unwrap())
        .unwrap_or_else(|e| panic!("UI compilation failed:\n{}", e));
    let bin = fs::canonicalize(&bin).unwrap();

    let run = |input: &str| -> String {
        let mut child = Command::new(&bin)
            .current_dir(&dir)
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
            .write_all(input.as_bytes())
            .unwrap();
        let out = child.wait_with_output().expect("wait for UI binary");
        assert!(
            out.status.success(),
            "note exited with {:?}, stderr={}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };

    let first = run("click Save\nquit\n");
    let snapshots: Vec<&str> = first.split("Window Note size=300x200").collect();
    assert_eq!(snapshots.len(), 3, "expected 2 snapshots, got:\n{}", first);
    assert!(
        !snapshots[1].contains("saved note"),
        "first launch starts empty:\n{}",
        first
    );
    assert!(snapshots[2].contains("Text saved note"), "after save:\n{}", first);
    assert_eq!(
        fs::read_to_string(dir.join("note.txt")).unwrap(),
        "saved note"
    );

    let second = run("quit\n");
    assert!(
        second.contains("Text saved note"),
        "second launch restores:\n{}",
        second
    );
    let _ = fs::remove_dir_all(&dir);
}

// ---- UI 1.6 slice 3: conditional rendering ----

const SCREENS: &str = r#"
app("Screens") {
    state screen = "list"
    state count = 0

    Window {
        title("Screens")
        size(400, 300)

        Column {
            Row {
                Button("List") {
                    on_click { screen = "list" }
                }
                Button("Stats") {
                    on_click { screen = "stats" }
                }
                Button("Bump") {
                    on_click { count = count + 1 }
                }
            }
            if screen == "list" {
                Text("List screen")
                if count == 0 {
                    Text("Nothing yet")
                } else {
                    Text(count)
                }
            } else if screen == "stats" {
                Text("Stats screen")
                Text(count)
            } else {
                Text("Unknown screen")
            }
        }
    }
}
"#;

#[test]
fn accepts_if_else_if_in_ui_tree() {
    accepts(SCREENS);
}

#[test]
fn rejects_non_bool_if_condition() {
    rejects(
        r#"
app("Bad") {
    state n = 3
    Window {
        title("Bad")
        size(200, 200)
        if n {
            Text("x")
        }
    }
}
"#,
    );
}

#[test]
fn rejects_property_directly_in_if_branch() {
    rejects(
        r#"
app("Bad") {
    state flag = true
    Window {
        title("Bad")
        size(200, 200)
        if flag {
            spacing(8)
            Text("x")
        }
    }
}
"#,
    );
}

#[test]
fn if_branches_render_and_switch() {
    let out = run_headless(
        "screens",
        SCREENS,
        "click Bump\nclick Stats\nclick List\nquit\n",
    );
    assert!(
        out.status.success(),
        "screens exited with {:?}, stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let snapshots: Vec<&str> = stdout.split("Window Screens size=400x300").collect();
    assert_eq!(snapshots.len(), 5, "expected 4 snapshots, got:\n{}", stdout);
    // Initial: list screen, empty state.
    assert!(snapshots[1].contains("Text List screen"), "initial:\n{}", stdout);
    assert!(snapshots[1].contains("Text Nothing yet"), "initial:\n{}", stdout);
    assert!(!snapshots[1].contains("Stats screen"), "initial:\n{}", stdout);
    // After Bump: nested else shows the count.
    assert!(snapshots[2].contains("Text List screen"), "bump:\n{}", stdout);
    assert!(!snapshots[2].contains("Nothing yet"), "bump:\n{}", stdout);
    assert!(snapshots[2].contains("Text 1"), "bump:\n{}", stdout);
    // Stats screen via else-if.
    assert!(snapshots[3].contains("Text Stats screen"), "stats:\n{}", stdout);
    assert!(!snapshots[3].contains("List screen"), "stats:\n{}", stdout);
    assert!(snapshots[3].contains("Text 1"), "stats:\n{}", stdout);
    // Back to list.
    assert!(snapshots[4].contains("Text List screen"), "back:\n{}", stdout);
    assert!(!snapshots[4].contains("Stats screen"), "back:\n{}", stdout);
}

// ---- UI 1.6 slice 4: Tabs navigation ----

const TABBED: &str = r#"
app("Tabbed") {
    state screen = "List"

    Window {
        title("Tabbed")
        size(400, 300)

        Column {
            Tabs(screen, ["List", "Stats"])
            if screen == "List" {
                Text("List screen")
            } else if screen == "Stats" {
                Text("Stats screen")
            }
        }
    }
}
"#;

#[test]
fn accepts_tabs_bound_to_string_state() {
    accepts(TABBED);
}

#[test]
fn rejects_tabs_misuse() {
    // Bound must be a String state.
    rejects(
        r#"
app("Bad") {
    state screen = 0
    Window {
        title("Bad")
        size(200, 200)
        Tabs(screen, ["List"])
    }
}
"#,
    );
    // Labels must be [String].
    rejects(
        r#"
app("Bad") {
    state screen = "List"
    Window {
        title("Bad")
        size(200, 200)
        Tabs(screen, [1, 2])
    }
}
"#,
    );
    // Bound must be a state variable, not a literal.
    rejects(
        r#"
app("Bad") {
    Window {
        title("Bad")
        size(200, 200)
        Tabs("List", ["List", "Stats"])
    }
}
"#,
    );
}

#[test]
fn tabs_switch_screens_headless() {
    let out = run_headless("tabbed", TABBED, "click Stats\nclick List\nquit\n");
    assert!(
        out.status.success(),
        "tabbed exited with {:?}, stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let snapshots: Vec<&str> = stdout.split("Window Tabbed size=400x300").collect();
    assert_eq!(snapshots.len(), 4, "expected 3 snapshots, got:\n{}", stdout);
    assert!(snapshots[1].contains("Tabs selected=List"), "initial:\n{}", stdout);
    assert!(snapshots[1].contains("Text List screen"), "initial:\n{}", stdout);
    assert!(snapshots[2].contains("Tabs selected=Stats"), "stats:\n{}", stdout);
    assert!(snapshots[2].contains("Text Stats screen"), "stats:\n{}", stdout);
    assert!(!snapshots[2].contains("List screen"), "stats:\n{}", stdout);
    assert!(snapshots[3].contains("Tabs selected=List"), "back:\n{}", stdout);
    assert!(snapshots[3].contains("Text List screen"), "back:\n{}", stdout);
}

// ---- UI 1.6 slice 5: Scroll container ----

#[test]
fn scroll_renders_children_headless() {
    let out = run_headless(
        "scroll",
        r#"
app("ScrollDemo") {
    state items = ["one", "two", "three"]

    Window {
        title("ScrollDemo")
        size(300, 200)

        Column {
            Text("Header")
            Scroll {
                height(120)
                Column {
                    ForEach(item, i in items) {
                        Text(item)
                    }
                }
            }
        }
    }
}
"#,
        "quit\n",
    );
    assert!(
        out.status.success(),
        "scroll exited with {:?}, stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("Scroll height=120"), "snapshot:\n{}", stdout);
    assert!(stdout.contains("Text one"), "snapshot:\n{}", stdout);
    assert!(stdout.contains("Text three"), "snapshot:\n{}", stdout);
}

// ---- UI 1.6 slice 6: styling props ----

#[test]
fn styling_props_render_headless() {
    let out = run_headless(
        "styled",
        r##"
app("Styled") {
    state count = 0

    Window {
        title("Styled")
        size(300, 200)

        Column {
            Text("Title") {
                color("#1E90FF")
                font_size(24)
                bold(true)
            }
            Text(count) {
                font_size(18)
            }
            Button("Bump") {
                background("#222222")
                color("#FFFFFF")
                on_click { count = count + 1 }
            }
        }
    }
}
"##,
        "click Bump\nquit\n",
    );
    assert!(
        out.status.success(),
        "styled exited with {:?}, stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        stdout.contains("Text Title color=#1E90FF font_size=24 bold=true"),
        "snapshot:\n{}",
        stdout
    );
    assert!(stdout.contains("Text 0 font_size=18"), "snapshot:\n{}", stdout);
    assert!(
        stdout.contains("Button Bump background=#222222 color=#FFFFFF"),
        "snapshot:\n{}",
        stdout
    );
    assert!(stdout.contains("Text 1 font_size=18"), "after click:\n{}", stdout);
}

#[test]
fn rejects_bad_styling_props() {
    // Invalid color literal.
    rejects(
        r#"
app("Bad") {
    Window {
        title("Bad")
        size(200, 200)
        Text("x") { color("blue") }
    }
}
"#,
    );
    // font_size must be numeric, bold must be Bool.
    rejects(
        r#"
app("Bad") {
    Window {
        title("Bad")
        size(200, 200)
        Text("x") { font_size("big") }
    }
}
"#,
    );
    rejects(
        r#"
app("Bad") {
    Window {
        title("Bad")
        size(200, 200)
        Text("x") { bold(1) }
    }
}
"#,
    );
    // Duplicate prop.
    rejects(
        r#"
app("Bad") {
    Window {
        title("Bad")
        size(200, 200)
        Text("x") { bold(true) bold(false) }
    }
}
"#,
    );
}

#[test]
fn state_from_action_call_pins_array_param() {
    // `state todos = load_todos()` must seed inference so that
    // save_todos(todos) pins the [Todo] element type (08-todo demo).
    accepts(
        r#"
struct Todo {
    title: String,
    done: Bool,
}

action load_todos() {
    var todos = [Todo { title: "", done: false }]
    remove_at(todos, 0)
    return todos
}

action save_todos(todos) {
    var i = 0
    while i < len(todos) {
        print(todos[i].title)
        i = i + 1
    }
}

app("Todos") {
    state todos = load_todos()

    Window {
        title("Todos")
        size(300, 200)
        Button("Save") {
            on_click { save_todos(todos) }
        }
    }
}
"#,
    );
}

#[test]
fn empty_state_list_grows_from_handler_append() {
    // The dynamic-list shape: state starts empty, ForEach renders it
    // (before the Button in the tree, so the item type is still
    // unknown when the template is analyzed), and the handler's
    // append pins the element type.
    let out = run_headless(
        "empty_todos",
        r#"
struct Todo {
    title: String,
    done: Bool,
}

app("Todos") {
    state todos = []

    Window {
        title("Todos")
        size(400, 300)

        Column {
            spacing(8)
            padding(16)

            ForEach(todo, i in todos) {
                Row {
                    Text(todo.title)
                    Text(todo.done)
                    Button("Toggle " + todo.title) {
                        on_click {
                            todo.done = todo.done == false
                        }
                    }
                    Button("Delete " + todo.title) {
                        on_click {
                            remove_at(todos, i)
                        }
                    }
                }
            }

            Button("Add") {
                on_click {
                    append(todos, Todo { title: "New task", done: false })
                }
            }
        }
    }
}
"#,
        "click Add\nclick Toggle New task\nquit\n",
    );
    assert!(
        out.status.success(),
        "empty todos exited with {:?}, stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let snapshots: Vec<&str> = stdout.split("Window Todos size=400x300").collect();
    assert_eq!(snapshots.len(), 4, "expected 3 snapshots, got:\n{}", stdout);
    // Initial: empty list, no items.
    assert!(!snapshots[1].contains("New task"), "initial:\n{}", stdout);
    // After Add: the appended item renders.
    assert!(
        snapshots[2].contains("Text New task"),
        "after add:\n{}",
        stdout
    );
    assert!(
        snapshots[2].contains("Text false"),
        "after add:\n{}",
        stdout
    );
    // After Toggle: done flips.
    assert!(
        snapshots[3].contains("Text true"),
        "after toggle:\n{}",
        stdout
    );
}

#[test]
fn rejects_empty_state_list_never_appended() {
    rejects(
        r#"
app("Bad") {
    state items = []

    Window {
        title("Bad")
        size(200, 200)

        ForEach(item, i in items) {
            Text(item)
        }
    }
}
"#,
    );
}

#[test]
#[cfg(target_arch = "x86_64")]
fn owned_text_and_button_labels_keep_stack_aligned() {
    // Regression: Text("hi " + name) / Button("hi " + name) segfaulted
    // in the real GTK window. The owned temporary was saved with a lone
    // push across the runtime call, misaligning rsp by 8; GTK's aligned
    // SSE moves then faulted. Headless rendering never crashed.
    let asm = nexa::compile_to_assembly(
        "test.nexa",
        r#"
app("Align") {
    state name = "world"
    state count = 0
    Window {
        title("Align")
        size(400, 300)
        Column {
            Text("hello " + name)
            Button("hi " + name) {
                on_click {
                    count = count + 1
                }
            }
        }
    }
}
"#,
    )
    .expect("compiles");
    assert!(
        asm.contains("push rax\n    sub rsp, 8\n    mov rdi, [rsp + 8]\n    call nexa_ui_text_str\n    add rsp, 8\n    pop rdi"),
        "Text temporary must stay 16-byte aligned across the call:\n{}",
        asm
    );
    assert!(
        asm.contains("push rax\n    sub rsp, 8\n    mov rdi, rax"),
        "Button label temporary must stay 16-byte aligned across the call:\n{}",
        asm
    );
}
