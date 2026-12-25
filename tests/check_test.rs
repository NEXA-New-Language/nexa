//! `ilico check` collects every error instead of stopping at the first.
//! Build and run keep stopping at the first error (pinned here too).

use nexa::check_file;
use nexa::imports::ImportContext;
use nexa::analyze_source;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Project {
    dir: PathBuf,
}

impl Project {
    fn new(name: &str, files: &[(&str, &str)]) -> Self {
        let dir = PathBuf::from(format!(
            "target/check-tests/{}-{}-{}",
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

#[test]
fn check_reports_all_errors() {
    let project = Project::new(
        "multi_error",
        &[(
            "main.nexa",
            "print(missing_one)\nprint(missing_two)\nlet x = 5\nprint(x + \"hello\")\nprint(missing_three)\n",
        )],
    );
    let errors = check_file(&project.entry(), &ImportContext::empty());
    assert_eq!(errors.len(), 4, "errors were: {:?}", errors);
    let lines: Vec<usize> = errors.iter().map(|e| e.span.line).collect();
    assert_eq!(lines, vec![1, 2, 4, 5]);
    assert!(errors[0].message.contains("missing_one"));
    assert!(errors[1].message.contains("missing_two"));
    assert!(errors[2].message.contains("Addition requires"));
    assert!(errors[3].message.contains("missing_three"));
    assert!(errors
        .iter()
        .all(|e| e.file_name.ends_with("main.nexa") && e.kind == "Semantic Error"));
}

#[test]
fn check_reports_nothing_when_clean() {
    let project = Project::new(
        "clean",
        &[("main.nexa", "print(\"hello\")\nlet x = 5\nprint(x)\n")],
    );
    let errors = check_file(&project.entry(), &ImportContext::empty());
    assert!(errors.is_empty(), "errors were: {:?}", errors);
}

#[test]
fn check_reports_action_body_error_and_later_error() {
    // A statement that fails inside an action body must not corrupt the
    // analysis of later statements (scopes are popped only on success,
    // so the multi-error pass resets them per statement).
    let project = Project::new(
        "action_body_error",
        &[(
            "main.nexa",
            "action broken() {\n    print(nope_inside)\n}\nbroken()\nprint(also_missing)\n",
        )],
    );
    let errors = check_file(&project.entry(), &ImportContext::empty());
    assert_eq!(errors.len(), 2, "errors were: {:?}", errors);
    assert_eq!(errors[0].span.line, 2);
    assert!(errors[0].message.contains("nope_inside"));
    assert_eq!(errors[1].span.line, 5);
    assert!(errors[1].message.contains("also_missing"));
}

#[test]
fn check_reports_single_error_for_parse_failure() {
    // A syntax error aborts loading, so check still reports one error.
    let project = Project::new(
        "parse_failure",
        &[("main.nexa", "let x =\nprint(missing)\n")],
    );
    let errors = check_file(&project.entry(), &ImportContext::empty());
    assert_eq!(errors.len(), 1, "errors were: {:?}", errors);
    assert_eq!(errors[0].kind, "Syntax Error");
}

#[test]
fn analyze_still_stops_at_first_error() {
    // Build and run behavior is unchanged: the analyzer returns the
    // first error only.
    let result = analyze_source("test.nexa", "print(missing_one)\nprint(missing_two)\n");
    let err = result.unwrap_err();
    assert!(err.message.contains("missing_one"));
    assert!(!err.message.contains("missing_two"));
}
