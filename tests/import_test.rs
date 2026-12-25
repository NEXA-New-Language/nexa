//! Import tests: file imports, package imports, transitive and diamond
//! imports, UI programs importing helpers, and the loader's rejections.
//! Native runs pin the behavior; loader and analyzer checks pin the errors.

use nexa::imports::{load_program, ImportContext};
use nexa::{analyze_file, analyze_source, compile_file_to_binary, lint_file};
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Project {
    dir: PathBuf,
}

impl Project {
    fn new(name: &str, files: &[(&str, &str)]) -> Self {
        let dir = PathBuf::from(format!(
            "target/import-tests/{}-{}-{}",
            name,
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        for (rel, content) in files {
            let path = dir.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, content).unwrap();
        }
        Project { dir }
    }

    fn entry(&self) -> PathBuf {
        self.dir.join("main.nexa")
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn run_native(project: &Project, ctx: &ImportContext) -> Output {
    let bin = project.dir.join("program");
    compile_file_to_binary(&project.entry(), bin.to_str().unwrap(), ctx)
        .unwrap_or_else(|e| panic!("compilation failed:\n{}", e));
    let output = Command::new(&bin)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("execute binary");
    let _ = fs::remove_file(&bin);
    output
}

fn run_headless(project: &Project, ctx: &ImportContext, stdin_input: &str) -> Output {
    let bin = project.dir.join("program");
    compile_file_to_binary(&project.entry(), bin.to_str().unwrap(), ctx)
        .unwrap_or_else(|e| panic!("UI compilation failed:\n{}", e));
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
    let _ = fs::remove_file(&bin);
    output
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).to_string()
}

#[test]
fn file_import_calls_action() {
    let project = Project::new(
        "file_import",
        &[
            (
                "main.nexa",
                "import \"math.nexa\"\ndouble(21)\n",
            ),
            (
                "math.nexa",
                "action double(x) {\n    print(x * 2)\n}\n",
            ),
        ],
    );
    let out = run_native(&project, &ImportContext::empty());
    assert!(out.status.success());
    assert_eq!(stdout(&out), "42\n");
}

#[test]
fn imported_statements_run_at_import_point() {
    let project = Project::new(
        "import_point",
        &[
            (
                "main.nexa",
                "print(\"before\")\nimport \"utils.nexa\"\nprint(greeting)\nprint(\"after\")\n",
            ),
            (
                "utils.nexa",
                "print(\"loaded\")\nlet greeting = \"hi\"\n",
            ),
        ],
    );
    let out = run_native(&project, &ImportContext::empty());
    assert!(out.status.success());
    assert_eq!(stdout(&out), "before\nloaded\nhi\nafter\n");
}

#[test]
fn nested_imports_resolve_transitively() {
    let project = Project::new(
        "nested",
        &[
            ("main.nexa", "import \"a.nexa\"\nshout()\n"),
            ("a.nexa", "import \"b.nexa\"\n"),
            ("b.nexa", "action shout() {\n    print(\"deep\")\n}\n"),
        ],
    );
    let out = run_native(&project, &ImportContext::empty());
    assert!(out.status.success());
    assert_eq!(stdout(&out), "deep\n");
}

#[test]
fn diamond_import_loads_once() {
    let project = Project::new(
        "diamond",
        &[
            (
                "main.nexa",
                "import \"a.nexa\"\nimport \"b.nexa\"\nshout()\n",
            ),
            ("a.nexa", "import \"shared.nexa\"\n"),
            ("b.nexa", "import \"shared.nexa\"\n"),
            (
                "shared.nexa",
                "print(\"shared loaded\")\naction shout() {\n    print(\"hi\")\n}\n",
            ),
        ],
    );
    let out = run_native(&project, &ImportContext::empty());
    assert!(out.status.success());
    assert_eq!(stdout(&out), "shared loaded\nhi\n");
}

#[test]
fn subdirectory_import() {
    // `answer` returns nothing (no return values on this branch), so the
    // helper prints directly and main calls it as a statement.
    let project = Project::new(
        "subdir",
        &[
            ("main.nexa", "import \"lib/helpers.nexa\"\nanswer()\n"),
            ("lib/helpers.nexa", "action answer() {\n    print(42)\n}\n"),
        ],
    );
    let out = run_native(&project, &ImportContext::empty());
    assert!(out.status.success());
    assert_eq!(stdout(&out), "42\n");
}

#[test]
fn package_import_uses_declared_dependency() {
    let project = Project::new(
        "package",
        &[
            ("main.nexa", "import mathlib\ntriple(7)\n"),
            (
                "vendor/mathlib/src/main.nexa",
                "action triple(x) {\n    print(x * 3)\n}\n",
            ),
        ],
    );
    let ctx = ImportContext {
        packages: [(
            "mathlib".to_string(),
            project.dir.join("vendor/mathlib/src/main.nexa"),
        )]
        .into_iter()
        .collect(),
    };
    let out = run_native(&project, &ctx);
    assert!(out.status.success());
    assert_eq!(stdout(&out), "21\n");
}

#[test]
fn ui_program_imports_helper_action() {
    let project = Project::new(
        "ui_import",
        &[
            (
                "main.nexa",
                "import \"helpers.nexa\"\napp(\"Counter\") {\n    state count = 0\n\n    Window {\n        title(\"Counter\")\n        size(480, 320)\n\n        Column {\n            Text(count)\n\n            Button(\"Bump\") {\n                on_click {\n                    count = count + 1\n                    announce(count)\n                }\n            }\n        }\n    }\n}\n",
            ),
            (
                "helpers.nexa",
                "action announce(n) {\n    print(n + 100)\n}\n",
            ),
        ],
    );
    let out = run_headless(
        &project,
        &ImportContext::empty(),
        "click Bump\nclick Bump\nquit\n",
    );
    assert!(out.status.success());
    assert!(
        stdout(&out).contains("101") && stdout(&out).contains("102"),
        "stdout was:\n{}",
        stdout(&out)
    );
}

#[test]
fn rejects_import_inside_action_body() {
    let result = analyze_source(
        "test.nexa",
        "action f() {\n    import \"x.nexa\"\n}\n",
    );
    assert!(result.is_err());
    assert_eq!(result.unwrap_err().kind, "Semantic Error");
}

#[test]
fn rejects_import_from_bare_source() {
    let result = analyze_source("test.nexa", "import \"x.nexa\"\nprint(1)\n");
    assert!(result.is_err());
    assert_eq!(result.unwrap_err().kind, "Semantic Error");
}

#[test]
fn rejects_missing_file() {
    let project = Project::new(
        "missing",
        &[("main.nexa", "import \"nope.nexa\"\nprint(1)\n")],
    );
    let result = load_program(&project.entry(), &ImportContext::empty());
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert_eq!(err.kind, "Import Error");
    assert!(err.message.contains("nope.nexa"), "message was: {}", err.message);
}

#[test]
fn rejects_circular_import() {
    let project = Project::new(
        "circular",
        &[
            ("main.nexa", "import \"a.nexa\"\nprint(1)\n"),
            ("a.nexa", "import \"b.nexa\"\n"),
            ("b.nexa", "import \"a.nexa\"\n"),
        ],
    );
    let result = load_program(&project.entry(), &ImportContext::empty());
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert_eq!(err.kind, "Import Error");
    assert!(
        err.message.contains("Circular import"),
        "message was: {}",
        err.message
    );
}

#[test]
fn rejects_undeclared_package() {
    let project = Project::new(
        "undeclared",
        &[("main.nexa", "import somelib\nprint(1)\n")],
    );
    let result = load_program(&project.entry(), &ImportContext::empty());
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert_eq!(err.kind, "Import Error");
    assert!(
        err.message.contains("not declared in ilico.toml"),
        "message was: {}",
        err.message
    );
}

#[test]
fn rejects_non_nexa_path() {
    let project = Project::new(
        "bad_ext",
        &[("main.nexa", "import \"utils.txt\"\nprint(1)\n")],
    );
    let result = load_program(&project.entry(), &ImportContext::empty());
    assert!(result.is_err());
    assert_eq!(result.unwrap_err().kind, "Import Error");
}

#[test]
fn rejects_duplicate_action_across_files() {
    let project = Project::new(
        "dup_action",
        &[
            (
                "main.nexa",
                "import \"utils.nexa\"\naction f() {\n    print(1)\n}\n",
            ),
            ("utils.nexa", "action f() {\n    print(2)\n}\n"),
        ],
    );
    let result = analyze_file(&project.entry(), &ImportContext::empty());
    assert!(result.is_err());
    assert_eq!(result.unwrap_err().kind, "Semantic Error");
}

#[test]
fn error_names_the_imported_file() {
    let project = Project::new(
        "error_file",
        &[
            ("main.nexa", "import \"utils.nexa\"\nprint(1)\n"),
            ("utils.nexa", "let x = \"a\" + 1\n"),
        ],
    );
    let result = analyze_file(&project.entry(), &ImportContext::empty());
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(
        err.file_name.ends_with("utils.nexa"),
        "file_name was: {}",
        err.file_name
    );
}

#[test]
fn lint_walks_imported_code() {
    let project = Project::new(
        "lint_import",
        &[
            ("main.nexa", "import \"utils.nexa\"\nprint(1)\n"),
            ("utils.nexa", "let unused = 5\n"),
        ],
    );
    let warnings = lint_file(&project.entry(), &ImportContext::empty())
        .expect("lint succeeds");
    assert!(
        warnings
            .iter()
            .any(|w| w.file_name.ends_with("utils.nexa") && w.message.contains("unused")),
        "warnings were: {:?}",
        warnings
            .iter()
            .map(|w| (w.file_name.clone(), w.message.clone()))
            .collect::<Vec<_>>()
    );
}

#[test]
fn single_file_run_resolves_imported_overloads() {
    // Regression: `ilico run main.nexa` failed with "Cannot determine
    // which overload of 'add' to call" while `ilico run` in the project
    // worked, because the single-file path parsed the entry file without
    // resolving its imports — the imported overloads were invisible to
    // inference. The single-file path now compiles through the module
    // loader, like a project build.
    let project = Project::new(
        "single_file_overloads",
        &[
            (
                "main.nexa",
                "import \"vec.nexa\"\n\nprint(add(2, 3))\nprint(add(1.5, 2.5))\nvar p = add(Point { x: 1, y: 2 }, Point { x: 10, y: 20 })\nprint(p.x)\nprint(p.y)\n",
            ),
            (
                "vec.nexa",
                "struct Point { x: Int, y: Int }\n\naction add(a, b) {\n    return Point { x: a.x + b.x, y: a.y + b.y }\n}\n\naction add(a, b) {\n    var x = a + 0\n    var y = b + 0\n    return x + y\n}\n\naction add(a, b) {\n    var x = a + 0.0\n    var y = b + 0.0\n    return x + y\n}\n",
            ),
        ],
    );
    let output = Command::new(env!("CARGO_BIN_EXE_ilico"))
        .arg("run")
        .arg(project.entry())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run the ilico CLI");
    assert!(
        output.status.success(),
        "ilico run main.nexa failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(stdout(&output), "5\n4.0\n11\n22\n");
}
