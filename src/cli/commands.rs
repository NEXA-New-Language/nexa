use crate::project::builder::{BuildMode, BuildOptions, NativeBuilder};
use crate::project::dependency::{join_subdir, DependencyManager};
use crate::project::git::{checkout_git, GitSelector};
use crate::project::index::{find_package, load_index, search as index_search, IndexOptions};
use crate::project::manifest::{
    current_lock_path, DependencyConfig, LEGACY_MANIFEST_FILE, MANIFEST_FILE,
};
use crate::project::lockfile::Lockfile;
use crate::project::manifest::Manifest;
use crate::project::template::ProjectTemplate;
use crate::Target;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

pub struct CliHandler;

impl CliHandler {
    pub fn handle_new(name: &str) -> Result<(), String> {
        let target_dir = Path::new(name);
        if target_dir.exists() {
            return Err(format!(
                "Error: Destination directory '{}' already exists.",
                name
            ));
        }
        ProjectTemplate::create_project(target_dir, name)?;
        println!("     Created binary (native) `{}` project", name);
        println!("      To run: cd {} && ilico run", name);
        Ok(())
    }

    pub fn handle_init() -> Result<(), String> {
        let current_dir = env::current_dir().map_err(|e| e.to_string())?;
        let name = current_dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("app");

        if current_dir.join(LEGACY_MANIFEST_FILE).exists()
            && !current_dir.join(MANIFEST_FILE).exists()
        {
            return Err(
                "Error: Found 'nexa.toml' in current directory. Since v2.0.0 the project file is named 'ilico.toml'.\nHint: Rename 'nexa.toml' to 'ilico.toml' (and 'nexa.lock' to 'ilico.lock' if present), then run ilico again."
                    .to_string(),
            );
        }
        if current_dir.join(MANIFEST_FILE).exists() {
            return Err("Error: 'ilico.toml' already exists in current directory.".to_string());
        }
        ProjectTemplate::create_project(&current_dir, name)?;
        println!(
            " Initialized binary (native) `{}` in current directory",
            name
        );
        Ok(())
    }

    /// Parse `--target <triple>` / `--target=<triple>` out of the CLI
    /// args. Returns `Ok(None)` when no `--target` flag is present (the
    /// caller then uses the host target). An unknown triple or a missing
    /// value is an error listing the valid targets.
    pub fn parse_target(args: &[String]) -> Result<Option<Target>, String> {
        let mut i = 0;
        while i < args.len() {
            let arg = &args[i];
            let value: Option<String> = if arg == "--target" {
                if i + 1 >= args.len() {
                    return Err(format!(
                        "Error: --target requires a value. Example: ilico build --target aarch64-apple-darwin\nValid targets: {}",
                        Target::VALID_TRIPLES.join(", ")
                    ));
                }
                i += 1;
                Some(args[i].clone())
            } else if let Some(v) = arg.strip_prefix("--target=") {
                Some(v.to_string())
            } else {
                None
            };
            if let Some(value) = value {
                return match Target::from_str(&value) {
                    Some(target) => Ok(Some(target)),
                    None => Err(format!(
                        "Error: Unknown target '{}'.\nValid targets: {}",
                        value,
                        Target::VALID_TRIPLES.join(", ")
                    )),
                };
            }
            i += 1;
        }
        Ok(None)
    }

    /// Refusal message for executing a binary built for another target.
    pub fn cannot_run_message(target: Target) -> String {
        format!(
            "Error: Cannot run a binary built for '{}' on this '{}' machine.\nA cross-compiled binary cannot be executed here — build only, no execute.",
            target.triple(),
            Target::host().triple()
        )
    }

    pub fn handle_build(release: bool, target: Target, verbose: bool) -> Result<(), String> {
        let project_dir = Self::find_project_root()?;
        let mode = if release {
            BuildMode::Release
        } else {
            BuildMode::Debug
        };

        // The builder prints the Compiling header and one line per
        // stage as it completes; only the Finished line is ours.
        let result = NativeBuilder::build_with_options(
            &project_dir,
            mode,
            target,
            BuildOptions {
                verbose,
                print_log: true,
            },
        )?;

        println!(
            "    Finished {} in {:.2}s (Binary size: {} KB)",
            match result.mode {
                BuildMode::Debug => "debug",
                BuildMode::Release => "release",
            },
            result.duration.as_secs_f64(),
            result.binary_size / 1024
        );
        println!("      Executable: {}", result.binary_path.display());
        Ok(())
    }

    pub fn handle_run(release: bool, target: Target, verbose: bool) -> Result<(), String> {
        let project_dir = Self::find_project_root()?;
        let mode = if release {
            BuildMode::Release
        } else {
            BuildMode::Debug
        };

        // Same build log as `ilico build`: run builds through the
        // same pipeline, so it shows the same stages.
        let result = NativeBuilder::build_with_options(
            &project_dir,
            mode,
            target,
            BuildOptions {
                verbose,
                print_log: true,
            },
        )?;

        // A binary built for another target cannot run on this machine.
        if target != Target::host() {
            return Err(Self::cannot_run_message(target));
        }

        println!("     Running `{}`", result.binary_path.display());

        let status: ExitStatus = Command::new(&result.binary_path).status().map_err(|e| {
            format!(
                "Failed to execute '{}': {}",
                result.binary_path.display(),
                e
            )
        })?;

        if !status.success() {
            std::process::exit(status.code().unwrap_or(1));
        }
        Ok(())
    }

    pub fn handle_check() -> Result<(), String> {
        let project_dir = Self::find_project_root()?;
        let (manifest, _) = Manifest::load_from_dir(&project_dir)?;
        let entry_path = project_dir.join(&manifest.build.entry);

        if !entry_path.exists() {
            return Err(format!("Entry point '{}' not found.", entry_path.display()));
        }

        let source = fs::read_to_string(&entry_path).map_err(|e| e.to_string())?;
        let ctx = Self::import_context(&project_dir, &manifest);

        println!(
            "    Checking `{}` v{}",
            manifest.project.name, manifest.project.version
        );
        let errors = crate::check_file(&entry_path, &ctx);
        if errors.is_empty() {
            println!("    Finished check: no syntax or semantic errors found.");
            Ok(())
        } else {
            // One rendered diagnostic per error, blank line between them.
            // Each render keeps exactly the single-error shape, so tools
            // parsing `ilico check` output (e.g. the VS Code extension)
            // keep working.
            let rendered: Vec<String> = errors
                .iter()
                .map(|diag| crate::render_diagnostic(diag, &source, &entry_path))
                .collect();
            Err(rendered.join("\n"))
        }
    }

    pub fn handle_lint() -> Result<(), String> {
        let project_dir = Self::find_project_root()?;
        let (manifest, _) = Manifest::load_from_dir(&project_dir)?;
        let entry_path = project_dir.join(&manifest.build.entry);

        if !entry_path.exists() {
            return Err(format!("Entry point '{}' not found.", entry_path.display()));
        }

        let source = fs::read_to_string(&entry_path).map_err(|e| e.to_string())?;
        let ctx = Self::import_context(&project_dir, &manifest);

        println!(
            "    Linting `{}` v{}",
            manifest.project.name, manifest.project.version
        );
        match crate::lint_file(&entry_path, &ctx) {
            Ok(warnings) => {
                if warnings.is_empty() {
                    println!("    Finished lint: no issues found.");
                } else {
                    for warning in &warnings {
                        println!(
                            "{}",
                            crate::render_diagnostic(warning, &source, &entry_path)
                        );
                    }
                    println!("    Finished lint: {} warning(s).", warnings.len());
                }
                Ok(())
            }
            Err(diag) => Err(crate::render_diagnostic(&diag, &source, &entry_path)),
        }
    }

    pub fn handle_test() -> Result<(), String> {
        let project_dir = Self::find_project_root()?;
        let tests_dir = project_dir.join("tests");

        if !tests_dir.exists() {
            println!("No 'tests/' directory found.");
            return Ok(());
        }

        let mut test_files = Vec::new();
        for entry in fs::read_dir(&tests_dir).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) == Some("nexa") {
                test_files.push(path);
            }
        }

        if test_files.is_empty() {
            println!("No test files (*.nexa) found in 'tests/'.");
            return Ok(());
        }

        println!("    Running {} test(s)", test_files.len());
        let temp_bin = project_dir.join("build").join("__ilico_test_bin");
        let (manifest, _) = Manifest::load_from_dir(&project_dir)?;
        let ctx = Self::import_context(&project_dir, &manifest);

        let mut passed = 0;
        let mut failed = 0;

        for test_path in test_files {
            let test_name = test_path.file_name().unwrap().to_string_lossy();
            let source = fs::read_to_string(&test_path).map_err(|e| e.to_string())?;

            match crate::compile_file_to_binary(
                &test_path,
                temp_bin.to_str().unwrap(),
                &ctx,
            ) {
                Ok(_) => {
                    let output = Command::new(&temp_bin).output();
                    let _ = fs::remove_file(&temp_bin);

                    match output {
                        Ok(out) if out.status.success() => {
                            println!("test {} ... ok", test_name);
                            passed += 1;
                        }
                        Ok(out) => {
                            println!(
                                "test {} ... FAILED (Exit code: {:?})",
                                test_name,
                                out.status.code()
                            );
                            failed += 1;
                        }
                        Err(e) => {
                            println!("test {} ... FAILED to execute: {}", test_name, e);
                            failed += 1;
                        }
                    }
                }
                Err(diag) => {
                    println!(
                        "test {} ... COMPILATION FAILED:\n{}",
                        test_name,
                        crate::render_diagnostic(&diag, &source, &test_path)
                    );
                    failed += 1;
                }
            }
        }

        println!(
            "\ntest result: {}. {} passed; {} failed",
            if failed == 0 { "ok" } else { "FAILED" },
            passed,
            failed
        );
        if failed > 0 {
            std::process::exit(1);
        }
        Ok(())
    }

    pub fn handle_clean() -> Result<(), String> {
        let project_dir = Self::find_project_root()?;
        let (manifest, _) = Manifest::load_from_dir(&project_dir)?;
        let build_dir = project_dir.join(&manifest.build.output);

        if build_dir.exists() {
            fs::remove_dir_all(&build_dir).map_err(|e| e.to_string())?;
            println!("     Removed build directory: {}", build_dir.display());
        } else {
            println!("     Build directory is already clean.");
        }
        Ok(())
    }

    /// `ilico add` has three forms:
    ///   ilico add <name>[@<version>]      from the package index
    ///   ilico add --git <url> [--tag|--branch|--rev <ref>] [--subdir <dir>]
    ///   ilico add <name> --path <dir>     local path dependency
    /// `--subdir` names the folder inside a git repository that
    /// holds the package (monorepo layout); index entries may carry
    /// it too, in which case `ilico add <name>` just works.
    /// The dependency is fetched and validated before ilico.toml is
    /// touched, so a bad name/URL never leaves a broken manifest.
    pub fn handle_add(
        name: Option<&str>,
        path_opt: Option<&str>,
        git_opt: Option<&str>,
        selector: Option<(&str, &str)>,
        version_opt: Option<&str>,
        subdir_opt: Option<&str>,
    ) -> Result<(), String> {
        let project_dir = Self::find_project_root()?;
        let (mut manifest, manifest_path) = Manifest::load_from_dir(&project_dir)?;
        let options = IndexOptions::default();

        let (dep_name, dep) = if let Some(path) = path_opt {
            if subdir_opt.is_some() {
                return Err(
                    "Error: --subdir only applies with --git (it names a folder inside a git repository)."
                        .to_string(),
                );
            }
            let name = name.ok_or(
                "Error: Package name required with --path. Example: ilico add helper --path ../helper",
            )?;
            let dep_dir = project_dir.join(path);
            let (dep_manifest, _) = Manifest::load_package_from_dir(&dep_dir)
                .map_err(|e| format!("Error adding dependency '{}':\n{}", name, e))?;
            if dep_manifest.project.name != name {
                return Err(format!(
                    "Error: '{}' is a project named '{}', not '{}'.",
                    path, dep_manifest.project.name, name
                ));
            }
            (
                name.to_string(),
                DependencyConfig::Detailed {
                    version: None,
                    path: Some(path.to_string()),
                    git: None,
                    subdir: None,
                    rev: None,
                    tag: None,
                    branch: None,
                },
            )
        } else if let Some(url) = git_opt {
            let (kind, value) = selector.unwrap_or(("head", ""));
            let git_selector = match kind {
                "tag" => GitSelector::Tag(value.to_string()),
                "branch" => GitSelector::Branch(value.to_string()),
                "rev" => GitSelector::Rev(value.to_string()),
                _ => GitSelector::Head,
            };
            let checkout = checkout_git(
                &options.cache_dir,
                url,
                &git_selector,
                None,
                true,
                options.offline,
            )?;
            let dep_dir = join_subdir(
                &checkout.path,
                subdir_opt,
                name.unwrap_or("package"),
            )?;
            let (dep_manifest, _) = Manifest::load_package_from_dir(&dep_dir).map_err(|e| {
                format!(
                    "Error: '{}' does not look like a NEXA package:\n{}",
                    url, e
                )
            })?;
            if let Some(expected) = name {
                if expected != dep_manifest.project.name {
                    return Err(format!(
                        "Error: '{}' is a project named '{}', not '{}'.",
                        url, dep_manifest.project.name, expected
                    ));
                }
            }
            let (rev, tag, branch) = match kind {
                "tag" => (None, Some(value.to_string()), None),
                "branch" => (None, None, Some(value.to_string())),
                "rev" => (Some(value.to_string()), None, None),
                _ => (None, None, None),
            };
            (
                dep_manifest.project.name.clone(),
                DependencyConfig::Detailed {
                    version: None,
                    path: None,
                    git: Some(url.to_string()),
                    subdir: subdir_opt.map(|s| s.to_string()),
                    rev,
                    tag,
                    branch,
                },
            )
        } else {
            if subdir_opt.is_some() {
                return Err(
                    "Error: --subdir only applies with --git; index packages carry their own subdir."
                        .to_string(),
                );
            }
            let raw = name.ok_or(
                "Error: Package name required. Examples: ilico add math | ilico add --git <url> | ilico add helper --path ../helper",
            )?;
            let (pkg_name, at_version) = match raw.split_once('@') {
                Some((n, v)) => (n, Some(v)),
                None => (raw, None),
            };
            if at_version.is_some() && version_opt.is_some() {
                return Err(
                    "Error: Specify the version once, either as name@version or --version."
                        .to_string(),
                );
            }
            let entries = load_index(&options)?;
            let entry = find_package(&entries, pkg_name).ok_or_else(|| {
                format!(
                    "Error: Package '{}' was not found in the package index.\nHint: Run 'ilico search {}' to look for similar names, or add it by git URL: ilico add --git <url>",
                    pkg_name, pkg_name
                )
            })?;
            let want = at_version.or(version_opt);
            let version = match want {
                Some(v) => entry.version(v).ok_or_else(|| {
                    let available: Vec<&str> =
                        entry.versions.iter().map(|x| x.version.as_str()).collect();
                    format!(
                        "Error: Package '{}' has no version '{}' in the index (available: {}).",
                        pkg_name,
                        v,
                        available.join(", ")
                    )
                })?,
                None => entry.latest().ok_or_else(|| {
                    format!("Error: Package '{}' has no versions in the index.", pkg_name)
                })?,
            };
            let dep = entry.dependency_for(version);
            // Fetch + validate before writing the manifest.
            let checkout = checkout_git(
                &options.cache_dir,
                &entry.git,
                &GitSelector::Rev(version.rev.clone()),
                Some(&version.rev),
                false,
                options.offline,
            )?;
            let dep_dir = join_subdir(&checkout.path, entry.subdir.as_deref(), pkg_name)?;
            let (dep_manifest, _) = Manifest::load_package_from_dir(&dep_dir).map_err(|e| {
                format!(
                    "Error: Index package '{}' does not look like a NEXA package:\n{}",
                    pkg_name, e
                )
            })?;
            if dep_manifest.project.name != pkg_name
                || dep_manifest.project.version != version.version
            {
                return Err(format!(
                    "Error: Index entry '{}' {} resolves to project '{}' {}. Refusing to add a mismatched package.",
                    pkg_name,
                    version.version,
                    dep_manifest.project.name,
                    dep_manifest.project.version
                ));
            }
            (pkg_name.to_string(), dep)
        };

        manifest.dependencies.insert(dep_name.clone(), dep);
        manifest.save(&manifest_path)?;
        println!("      Adding `{}` to dependencies in ilico.toml", dep_name);
        Self::handle_update_inner(false)?;
        Ok(())
    }

    /// `ilico search [query]` — list index packages whose name or
    /// description contains the query (all of them with no query).
    pub fn handle_search(query: &str) -> Result<(), String> {
        let options = IndexOptions::default();
        let entries = load_index(&options)?;
        let hits = index_search(&entries, query);
        if hits.is_empty() {
            println!("No packages found for '{}'.", query);
            return Ok(());
        }
        for entry in hits {
            let version = entry
                .latest()
                .map(|v| v.version.as_str())
                .unwrap_or("-");
            if entry.description.is_empty() {
                println!("{} {}", entry.name, version);
            } else {
                println!("{} {} — {}", entry.name, version, entry.description);
            }
        }
        Ok(())
    }

    pub fn handle_remove(name: &str) -> Result<(), String> {
        let project_dir = Self::find_project_root()?;
        let (mut manifest, manifest_path) = Manifest::load_from_dir(&project_dir)?;

        if DependencyManager::remove_dependency(&mut manifest, name) {
            manifest.save(&manifest_path)?;
            println!("    Removing `{}` from dependencies in ilico.toml", name);
            Self::handle_update_inner(false)?;
        } else {
            println!("   Dependency `{}` was not found in ilico.toml", name);
        }
        Ok(())
    }

    /// `ilico update` fetches: branch dependencies and the index move
    /// to their latest state, then ilico.lock is rewritten with the
    /// new pinned commits.
    pub fn handle_update() -> Result<(), String> {
        Self::handle_update_inner(true)
    }

    fn handle_update_inner(refresh: bool) -> Result<(), String> {
        let project_dir = Self::find_project_root()?;
        let (manifest, _) = Manifest::load_from_dir(&project_dir)?;
        let lock_path = current_lock_path(&project_dir)?;

        let resolved = if refresh {
            DependencyManager::resolve_all_for_update(&manifest, &project_dir)?
        } else {
            DependencyManager::resolve_all(&manifest, &project_dir)?
        };
        let mut lockfile = Lockfile::new();
        lockfile
            .packages
            .extend(crate::project::builder::locked_dependencies(&resolved)?);

        let entry_path = project_dir.join(&manifest.build.entry);
        if entry_path.exists() {
            let content = fs::read(&entry_path).map_err(|e| e.to_string())?;
            lockfile
                .packages
                .push(crate::project::lockfile::LockedPackage {
                    name: manifest.project.name.clone(),
                    version: manifest.project.version.clone(),
                    source: "root".to_string(),
                    checksum: Lockfile::compute_checksum(&content),
                    dependencies: manifest.dependencies.keys().cloned().collect(),
                });
        }
        lockfile.packages.sort_by(|a, b| a.name.cmp(&b.name));
        lockfile.save(&lock_path)?;
        println!("     Updated ilico.lock");
        Ok(())
    }

    /// The import context for this project: package name -> entry file,
    /// from ilico.toml `[dependencies]`. Resolution failures fall back to an
    /// empty context (file imports still work; a package import then errors
    /// with a hint to declare the package).
    fn import_context(
        project_dir: &Path,
        manifest: &Manifest,
    ) -> crate::imports::ImportContext {
        match DependencyManager::resolve_all(manifest, project_dir) {
            Ok(resolved) => crate::imports::ImportContext {
                packages: resolved
                    .iter()
                    .map(|d| (d.name.clone(), d.entry.clone()))
                    .collect(),
            },
            Err(_) => crate::imports::ImportContext::empty(),
        }
    }

    fn find_project_root() -> Result<PathBuf, String> {
        let mut curr = env::current_dir().map_err(|e| e.to_string())?;
        loop {
            // Either marker ends the search: a legacy project must
            // produce the rename guidance for *that* directory, not
            // silently bind to a parent project.
            if curr.join(MANIFEST_FILE).exists() || curr.join(LEGACY_MANIFEST_FILE).exists() {
                return Ok(curr);
            }
            if !curr.pop() {
                break;
            }
        }
        Err("Error: Could not find 'ilico.toml' in current directory or any parent directory.\nHint: Run 'ilico init' to create a project here.".to_string())
    }
}
