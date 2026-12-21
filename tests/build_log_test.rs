//! Build progress log: summary stages with percents by default,
//! everything behind the scenes with `--verbose`. All numbers are
//! counted from the real build.

use nexa::project::build_log::{asm_stats, retain_release_line};
use nexa::project::builder::{BuildMode, BuildOptions, NativeBuilder};
use nexa::project::template::ProjectTemplate;
use nexa::Target;
use std::fs;
use std::path::{Path, PathBuf};

fn make_project(dir: &Path, name: &str, main: &str, helper: Option<&str>) {
    let _ = fs::remove_dir_all(dir);
    ProjectTemplate::create_project(dir, name).expect("create_project should succeed");
    fs::write(dir.join("src/main.nexa"), main).unwrap();
    if let Some(helper) = helper {
        fs::write(dir.join("src/helper.nexa"), helper).unwrap();
    }
}

fn build(dir: &Path, verbose: bool) -> Vec<String> {
    NativeBuilder::build_with_options(
        dir,
        BuildMode::Release,
        Target::host(),
        BuildOptions {
            verbose,
            print_log: false,
        },
    )
    .expect("build should succeed")
    .log_lines
}

#[test]
fn summary_log_has_five_stages_with_percents() {
    let dir = PathBuf::from("target/build-log-summary");
    make_project(
        &dir,
        "summary_app",
        "action is_prime(n) {\n    return n > 1\n}\nprint(is_prime(7))\n",
        None,
    );
    let lines = build(&dir, false);
    assert_eq!(lines[0], "   Compiling summary_app (release)");
    assert_eq!(lines.len(), 6, "header + 5 stages: {:?}", lines);
    assert!(lines[1].starts_with("   [1/5] Parse"), "{:?}", lines);
    assert!(lines[1].contains("src/main.nexa"), "{:?}", lines);
    assert!(lines[1].trim_end().ends_with("20%"), "{:?}", lines);
    assert!(lines[2].contains("[2/5] Check"), "{:?}", lines);
    assert!(lines[2].contains("1 action"), "{:?}", lines);
    assert!(lines[2].trim_end().ends_with("40%"), "{:?}", lines);
    assert!(lines[3].contains("[3/5] Codegen"), "{:?}", lines);
    assert!(lines[3].trim_end().ends_with("60%"), "{:?}", lines);
    assert!(lines[4].contains("[4/5] Assemble"), "{:?}", lines);
    assert!(lines[4].trim_end().ends_with("80%"), "{:?}", lines);
    assert!(lines[5].contains("[5/5] Link"), "{:?}", lines);
    assert!(lines[5].trim_end().ends_with("100%"), "{:?}", lines);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn verbose_log_shows_signatures_imports_counts_and_commands() {
    let dir = PathBuf::from("target/build-log-verbose");
    make_project(
        &dir,
        "verbose_app",
        "import \"helper.nexa\"\nvar names = [\"nexa\"]\nprint(greet(names[0]))\n",
        Some("action greet(name) {\n    return \"hello, \" + name\n}\n"),
    );
    let lines = build(&dir, true);
    let text = lines.join("\n");
    assert_eq!(
        lines[0],
        format!(
            "   Compiling verbose_app (release, {})",
            match Target::host() {
                Target::X86_64 => "x86_64-linux",
                Target::Aarch64 => "aarch64-linux",
                Target::Win64 => "x86_64-windows",
                Target::Macos => "x86_64-macos",
                Target::MacosArm => "aarch64-macos",
            }
        )
    );
    assert!(text.contains("[1/6] Parse"), "{}", text);
    assert!(text.contains("(3 lines, 1 action)"), "{}", text);
    assert!(text.contains("[2/6] Imports"), "{}", text);
    assert!(text.contains("src/helper.nexa"), "{}", text);
    assert!(text.contains("[3/6] Check"), "{}", text);
    assert!(text.contains("greet: String -> String"), "{}", text);
    assert!(text.contains("[4/6] Codegen"), "{}", text);
    assert!(text.contains("greet ("), "{}", text);
    assert!(text.contains("instructions)"), "{}", text);
    assert!(text.contains("retain/release:"), "{}", text);
    assert!(text.contains("inserted ("), "{}", text);
    assert!(text.contains("[5/6] Assemble"), "{}", text);
    assert!(
        text.contains("verbose_app.s -> verbose_app.s.o"),
        "{}",
        text
    );
    assert!(text.contains(" -c "), "assemble commands: {}", text);
    assert!(text.contains("[6/6] Link"), "{}", text);
    assert!(text.contains(" -o "), "link command: {}", text);
    assert!(text.contains("-lm"), "link command: {}", text);
    // Verbose lines carry no percents.
    assert!(!text.contains('%'), "{}", text);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn verbose_log_without_imports_or_heap_values() {
    let dir = PathBuf::from("target/build-log-plain");
    make_project(
        &dir,
        "plain_app",
        "action is_prime(n) {\n    return n > 1\n}\nprint(is_prime(7))\n",
        None,
    );
    let lines = build(&dir, true);
    let text = lines.join("\n");
    assert!(text.contains("Imports      none"), "{}", text);
    assert!(text.contains("is_prime: Int -> Bool"), "{}", text);
    assert!(
        text.contains("retain/release: 0 inserted (no heap values)"),
        "{}",
        text
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn asm_stats_counts_instructions_and_rc_calls_in_user_code_only() {
    // x86_64 shape, with a runtime helper whose internal release
    // call must not be counted as inserted user-code RC.
    let asm = "\
    .text
    .globl main
main:
    push rbp
    mov rbp, rsp
    call __nexa_action_greet
    mov rdi, rax
    call __nexa_release
    leave
    ret
__nexa_action_greet:
    push rbp
    call __nexa_retain
    pop rbp
    ret
__nexa_action_greet_ret:
    ret
__nexa_str_append:
    call __nexa_release
    ret
__nexa_release:
    ret
";
    let stats = asm_stats(asm);
    assert_eq!(stats.actions, vec![("greet".to_string(), 5)]);
    assert_eq!(stats.main_instructions, Some(7));
    assert_eq!(stats.retain_calls, 1);
    assert_eq!(stats.release_calls, 1);
    assert_eq!(
        retain_release_line(&stats),
        "retain/release: 2 inserted (1 retain, 1 release)"
    );
}

#[test]
fn asm_stats_handles_aarch64_and_macos_labels() {
    let asm = "\
_main:
    stp x29, x30, [sp, #-16]!
    bl ___nexa_action_f
    bl ___nexa_release
    ret
___nexa_action_f:
    bl ___nexa_retain
    ret
";
    let stats = asm_stats(asm);
    assert_eq!(stats.actions, vec![("f".to_string(), 2)]);
    assert_eq!(stats.main_instructions, Some(4));
    assert_eq!(stats.retain_calls, 1);
    assert_eq!(stats.release_calls, 1);
}
