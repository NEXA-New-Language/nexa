use nexa::cli::CliHandler;
use nexa::Target;
use std::env;
use std::process;

fn print_usage() {
    println!("NEXA Project System 1.0 — High-Performance Native Systems Programming Language");
    println!("\nUSAGE:");
    println!("  nexa <COMMAND> [OPTIONS]\n");
    println!("COMMANDS:");
    println!("  new <name>       Create a new NEXA project in a new directory");
    println!("  init             Initialize a NEXA project in current directory");
    println!("  build            Compile NEXA project into native machine code (debug)");
    println!("  build --release  Compile with full optimizations (release)");
    println!("  build --target <triple>  Cross-compile for another target");
    println!("  run              Build and execute native binary");
    println!("  run --release    Build and execute release binary");
    println!("  run --target <triple>    Build for another target (foreign binaries cannot run here)");
    println!("  check            Analyze syntax and semantics without building binary");
    println!("  lint             Report advisory warnings (unused code, shadowing)");
    println!("  test             Execute all tests in tests/");
    println!("  add <package>    Add a dependency to nexa.toml");
    println!("  remove <package> Remove a dependency from nexa.toml");
    println!("  update           Update dependencies and sync nexa.lock");
    println!("  clean            Remove build artifacts");
    println!("  --version, -V    Show NEXA version information");
    println!("\nTARGETS:");
    println!("  x86_64-linux-gnu, aarch64-linux-gnu, x86_64-windows,");
    println!("  x86_64-apple-darwin, aarch64-apple-darwin");
    println!("  Example: nexa build --target aarch64-apple-darwin");
    println!("  Without --target, nexa builds for the host target.");
}

/// Resolve `--target <triple>` from the CLI args (host target when the
/// flag is absent). An invalid or valueless flag prints an error and
/// exits, since there is nothing sensible to build.
fn target_flag(args: &[String]) -> Target {
    match CliHandler::parse_target(args) {
        Ok(Some(target)) => target,
        Ok(None) => Target::host(),
        Err(msg) => {
            eprintln!("{}", msg);
            process::exit(1);
        }
    }
}

/// Drop `--target <triple>` / `--target=<triple>` from a list of args so
/// they are not passed through to the executed program.
fn strip_target_flag(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--target" {
            i += 2;
        } else if args[i].starts_with("--target=") {
            i += 1;
        } else {
            out.push(args[i].clone());
            i += 1;
        }
    }
    out
}

/// Compile a single .nexa file to a temporary binary, then run it —
/// unless the target is not the host target, in which case the binary
/// is built but refused execution.
///
/// The file is compiled through the module loader (like a project
/// build), so `import` directives resolve: a bare `parse_source` here
/// left imported overloads invisible, and overload resolution then
/// failed with "Cannot determine which overload" even though the same
/// program checked fine as a project. Package imports have no manifest
/// to resolve against in this mode, so they error with a hint.
fn run_single_file(file_path: &str, program_args: &[String], target: Target) -> ! {
    let source = std::fs::read_to_string(file_path).unwrap_or_else(|e| {
        eprintln!("Error reading '{}': {}", file_path, e);
        process::exit(1);
    });
    let temp_bin = temp_executable("run");
    if let Err(diag) = nexa::compile_file_to_binary_for_target(
        std::path::Path::new(file_path),
        temp_bin.to_str().unwrap(),
        &nexa::imports::ImportContext::empty(),
        target,
    ) {
        eprint!(
            "{}",
            nexa::render_diagnostic(&diag, &source, std::path::Path::new(file_path))
        );
        process::exit(1);
    }
    if target != Target::host() {
        let _ = std::fs::remove_file(&temp_bin);
        eprintln!("{}", CliHandler::cannot_run_message(target));
        process::exit(1);
    }
    let st = std::process::Command::new(&temp_bin)
        .args(strip_target_flag(program_args))
        .status();
    let _ = std::fs::remove_file(&temp_bin);
    match st {
        Ok(code) => process::exit(code.code().unwrap_or(1)),
        Err(e) => {
            eprintln!("Error: Failed to execute native binary: {}", e);
            process::exit(1);
        }
    }
}

fn temp_executable(tag: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "nexa-{}-{}-{}",
        tag,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ))
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        print_usage();
        process::exit(1);
    }

    let cmd = args[1].as_str();
    let result = match cmd {
        "new" => {
            if args.len() < 3 {
                eprintln!("Error: Project name required. Example: nexa new MyApp");
                process::exit(1);
            }
            CliHandler::handle_new(&args[2])
        }
        "init" => CliHandler::handle_init(),
        "build" => {
            let release = args.iter().any(|a| a == "--release");
            CliHandler::handle_build(release, target_flag(&args))
        }
        "run" => {
            let release = args.iter().any(|a| a == "--release");
            if args.len() >= 3 && args[2].ends_with(".nexa") {
                run_single_file(&args[2], &args[3..], target_flag(&args));
            }
            CliHandler::handle_run(release, target_flag(&args))
        }
        "check" => CliHandler::handle_check(),
        "lint" => CliHandler::handle_lint(),
        "test" => CliHandler::handle_test(),
        "add" => {
            if args.len() < 3 {
                eprintln!(
                    "Error: Package name required. Example: nexa add helper --path ../helper"
                );
                process::exit(1);
            }
            let name = &args[2];
            let path_opt = if args.len() >= 5 && args[3] == "--path" {
                Some(args[4].as_str())
            } else {
                None
            };
            CliHandler::handle_add(name, path_opt)
        }
        "remove" => {
            if args.len() < 3 {
                eprintln!("Error: Package name required. Example: nexa remove helper");
                process::exit(1);
            }
            CliHandler::handle_remove(&args[2])
        }
        "update" => CliHandler::handle_update(),
        "clean" => CliHandler::handle_clean(),
        "--version" | "-V" => {
            println!("nexa 1.5.0 (project system 1.1, native x86_64-linux)");
            Ok(())
        }
        other => {
            if other.ends_with(".nexa") {
                run_single_file(other, &args[2..], target_flag(&args));
            }
            eprintln!("Error: Unknown command '{}'.\n", other);
            print_usage();
            process::exit(1);
        }
    };

    if let Err(err_msg) = result {
        eprintln!("{}", err_msg);
        process::exit(1);
    }
}
