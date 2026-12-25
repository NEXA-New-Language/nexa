//! The tool is `ilico` since v2.0.0. There is no `nexa` command:
//! the old name was removed, not kept as an alias.

use std::process::Command;

fn run(arg: &str) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_ilico"))
        .arg(arg)
        .output()
        .expect("run ilico binary");
    assert!(out.status.success(), "ilico {} failed", arg);
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn version_and_help_use_ilico_only() {
    let version = run("--version");
    assert!(
        version.starts_with("ilico 2.0.0 (NEXA language,"),
        "unexpected ilico --version: {}",
        version
    );
    let help = run("--help");
    assert!(help.contains("ilico <COMMAND>"), "ilico help: {}", help);
    assert!(help.contains("ilico.toml"), "ilico help: {}", help);
    assert!(help.contains("ilico.lock"), "ilico help: {}", help);
    assert!(
        !help.contains("still works"),
        "help must not promise the removed nexa command: {}",
        help
    );
}
