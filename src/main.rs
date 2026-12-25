use nexa::cli::CliHandler;
use nexa::Target;
use std::env;
use std::process;

/// The name this binary was invoked as: `ilico` (the tool's name since
/// v2.0.0) or `nexa` (the old name, still shipped and fully working
/// through the 2.x series). Anything else counts as ilico. Only the
/// help and version labels change; behavior is identical.
fn program_name() -> &'static str {
    let arg0 = env::args().next().unwrap_or_default();
    let base = arg0.rsplit(['/', '\\']).next().unwrap_or("");
    let stem = base.strip_suffix(".exe").unwrap_or(base);
    if stem == "nexa" {
        "nexa"
    } else {
        "ilico"
    }
}

fn print_usage() {
    let prog = program_name();
    println!("{} — build and package tool for the NEXA language", prog);
    println!("\nUSAGE:");
    println!("  {} <COMMAND> [OPTIONS]\n", prog);
    println!("COMMANDS:");
    println!("  new <name>       Create a new NEXA project in a new directory");
    println!("  init             Initialize a NEXA project in current directory");
    println!("  build            Compile NEXA project into native machine code (debug)");
    println!("  build --release  Compile with full optimizations (release)");
    println!("  build --target <triple>  Cross-compile for another target");
    println!("  build --verbose  Show everything the build does (signatures, imports,");
    println!("                   instruction counts, retain/release, link commands)");
    println!("  run              Build and execute native binary");
    println!("  run --release    Build and execute release binary");
    println!("  run --target <triple>    Build for another target (foreign binaries cannot run here)");
    println!("  run --verbose    Build with the full build log, then execute");
    println!("  check            Analyze syntax and semantics without building binary");
    println!("  lint             Report advisory warnings (unused code, shadowing)");
    println!("  test             Execute all tests in tests/");
    println!("  add <package>[@<version>]  Add a package from the index");
    println!("  add --git <url> [--tag|--branch|--rev <ref>] [--subdir <dir>]  Add a git dependency");
    println!("  add <package> --path <dir>  Add a local path dependency");
    println!("  search [query]   Search the package index");
    println!("  remove <package> Remove a dependency from nexa.toml");
    println!("  update           Update dependencies and sync nexa.lock");
    println!("  clean            Remove build artifacts");
    println!("  --version, -V    Show version information");
    println!("\nTARGETS:");
    println!("  x86_64-linux-gnu, aarch64-linux-gnu, x86_64-windows,");
    println!("  x86_64-apple-darwin, aarch64-apple-darwin");
    println!("  Example: {} build --target aarch64-apple-darwin", prog);
    println!("  Without --target, {} builds for the host target.", prog);
    if prog == "ilico" {
        println!("\nThe tool was previously called `nexa`; that name still works.");
    }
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
        } else if args[i].starts_with("--target=") || args[i] == "--verbose" {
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
                eprintln!("Error: Project name required. Example: {} new MyApp", program_name());
                process::exit(1);
            }
            CliHandler::handle_new(&args[2])
        }
        "init" => CliHandler::handle_init(),
        "build" => {
            let release = args.iter().any(|a| a == "--release");
            CliHandler::handle_build(release, target_flag(&args), args.iter().any(|a| a == "--verbose"))
        }
        "run" => {
            let release = args.iter().any(|a| a == "--release");
            if args.len() >= 3 && args[2].ends_with(".nexa") {
                run_single_file(&args[2], &args[3..], target_flag(&args));
            }
            CliHandler::handle_run(release, target_flag(&args), args.iter().any(|a| a == "--verbose"))
        }
        "check" => CliHandler::handle_check(),
        "lint" => CliHandler::handle_lint(),
        "test" => CliHandler::handle_test(),
        "add" => {
            // Options may appear in any order; at most one positional
            // (the package name, optional with --git).
            let mut name: Option<&str> = None;
            let mut path_opt: Option<&str> = None;
            let mut git_opt: Option<&str> = None;
            let mut selector: Option<(&str, &str)> = None;
            let mut version_opt: Option<&str> = None;
            let mut subdir_opt: Option<&str> = None;
            let mut i = 2;
            while i < args.len() {
                let arg = args[i].as_str();
                let flag_value = |i: &mut usize| -> &str {
                    if *i + 1 >= args.len() {
                        eprintln!("Error: {} requires a value.", arg);
                        process::exit(1);
                    }
                    *i += 1;
                    args[*i].as_str()
                };
                match arg {
                    "--path" => path_opt = Some(flag_value(&mut i)),
                    "--git" => git_opt = Some(flag_value(&mut i)),
                    "--tag" => selector = Some(("tag", flag_value(&mut i))),
                    "--branch" => selector = Some(("branch", flag_value(&mut i))),
                    "--rev" => selector = Some(("rev", flag_value(&mut i))),
                    "--version" => version_opt = Some(flag_value(&mut i)),
                    "--subdir" => subdir_opt = Some(flag_value(&mut i)),
                    _ if arg.starts_with("--") => {
                        eprintln!("Error: Unknown option '{}' for '{} add'.", arg, program_name());
                        process::exit(1);
                    }
                    _ => {
                        if name.is_some() {
                            eprintln!("Error: Unexpected extra argument '{}'.", arg);
                            process::exit(1);
                        }
                        name = Some(arg);
                    }
                }
                i += 1;
            }
            if path_opt.is_some() && git_opt.is_some() {
                eprintln!("Error: Specify either --path or --git, not both.");
                process::exit(1);
            }
            if selector.is_some() && git_opt.is_none() {
                eprintln!("Error: --tag/--branch/--rev only apply with --git.");
                process::exit(1);
            }
            if subdir_opt.is_some() && git_opt.is_none() {
                eprintln!("Error: --subdir only applies with --git.");
                process::exit(1);
            }
            CliHandler::handle_add(name, path_opt, git_opt, selector, version_opt, subdir_opt)
        }
        "search" => CliHandler::handle_search(&args[2..].join(" ")),
        "remove" => {
            if args.len() < 3 {
                eprintln!("Error: Package name required. Example: {} remove helper", program_name());
                process::exit(1);
            }
            CliHandler::handle_remove(&args[2])
        }
        "update" => CliHandler::handle_update(),
        "clean" => CliHandler::handle_clean(),
        "--help" | "-h" | "help" => {
            print_usage();
            Ok(())
        }
        "--version" | "-V" => {
            println!("{} 2.0.0 (NEXA language, project system 1.1, native x86_64-linux)", program_name());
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
