//! The tool is `ilico` since v2.0.0; the same binary also ships as
//! `nexa` (the old name) through the 2.x series. Both names must work,
//! and each labels its own help/version with the name it was called by.

use std::process::Command;

fn run(bin: &str, arg: &str) -> String {
    let out = Command::new(bin)
        .arg(arg)
        .output()
        .expect("run tool binary");
    assert!(out.status.success(), "{} {} failed", bin, arg);
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn ilico_and_nexa_both_report_version_under_their_own_name() {
    let ilico = run(env!("CARGO_BIN_EXE_ilico"), "--version");
    assert!(
        ilico.starts_with("ilico 2.0.0 (NEXA language,"),
        "unexpected ilico --version: {}",
        ilico
    );
    let nexa = run(env!("CARGO_BIN_EXE_nexa"), "--version");
    assert!(
        nexa.starts_with("nexa 2.0.0 (NEXA language,"),
        "unexpected nexa --version: {}",
        nexa
    );
}

#[test]
fn help_uses_the_invoked_name() {
    let ilico = run(env!("CARGO_BIN_EXE_ilico"), "--help");
    assert!(ilico.contains("ilico <COMMAND>"), "ilico help: {}", ilico);
    assert!(
        ilico.contains("previously called `nexa`"),
        "ilico help should mention the old name: {}",
        ilico
    );
    let nexa = run(env!("CARGO_BIN_EXE_nexa"), "--help");
    assert!(nexa.contains("nexa <COMMAND>"), "nexa help: {}", nexa);
}
