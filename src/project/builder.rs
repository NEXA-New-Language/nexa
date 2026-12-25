use crate::project::build_log::{
    action_signatures, asm_stats, codegen_detail, retain_release_line, target_arch_name, BuildLog,
};
use crate::syntax::ast::Stmt;
use crate::Target;
use crate::imports::ImportContext;
use crate::project::dependency::DependencyManager;
use crate::project::lockfile::{LockedPackage, Lockfile};
use crate::project::manifest::{current_lock_path, Manifest};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildMode {
    Debug,
    Release,
}

#[derive(Debug)]
pub struct BuildResult {
    pub binary_path: PathBuf,
    pub mode: BuildMode,
    pub target: Target,
    pub duration: std::time::Duration,
    pub binary_size: u64,
    /// The build log lines (header + one per stage), whether or not
    /// they were printed. The CLI prints them live; tests assert on
    /// them here.
    pub log_lines: Vec<String>,
}

/// How the build log behaves: `verbose` shows everything behind the
/// scenes (see `build_log`), `print` emits each line as its stage
/// completes so a failure leaves the stages visible above the error.
#[derive(Debug, Clone, Copy, Default)]
pub struct BuildOptions {
    pub verbose: bool,
    pub print_log: bool,
}

pub struct NativeBuilder;

impl NativeBuilder {
    /// Build for the host target (today's behavior).
    pub fn build(project_dir: &Path, mode: BuildMode) -> Result<BuildResult, String> {
        Self::build_with_target(project_dir, mode, Target::host())
    }

    /// Build for an explicit target. Cross-target binaries go under
    /// `build/<mode>/<triple>/` so they never clobber the host binary
    /// in `build/<mode>/`.
    pub fn build_with_target(
        project_dir: &Path,
        mode: BuildMode,
        target: Target,
    ) -> Result<BuildResult, String> {
        Self::build_with_options(project_dir, mode, target, BuildOptions::default())
    }

    pub fn build_with_options(
        project_dir: &Path,
        mode: BuildMode,
        target: Target,
        options: BuildOptions,
    ) -> Result<BuildResult, String> {
        let start_time = Instant::now();

        let (manifest, _) = Manifest::load_from_dir(project_dir)?;
        let entry_path = project_dir.join(&manifest.build.entry);
        if !entry_path.exists() {
            return Err(format!(
                "Error: Entry point '{}' does not exist.\nHint: Create '{}' or specify a valid entry in ilico.toml [build.entry].",
                entry_path.display(),
                manifest.build.entry
            ));
        }

        let source = fs::read_to_string(&entry_path).map_err(|e| {
            format!(
                "Failed to read source file '{}': {}",
                entry_path.display(),
                e
            )
        })?;

        let resolved = DependencyManager::resolve_all(&manifest, project_dir)?;
        let lock_path = current_lock_path(project_dir)?;
        let mut lockfile = Lockfile::load(&lock_path)?.unwrap_or_else(Lockfile::new);
        let expected_deps = locked_dependencies(&resolved)?;
        if lockfile.packages.is_empty() {
            lockfile.packages.extend(expected_deps.clone());
        } else {
            lockfile.verify(&expected_deps)?;
        }

        let mode_subdir = match mode {
            BuildMode::Debug => "debug",
            BuildMode::Release => "release",
        };
        let out_dir = if target == Target::host() {
            project_dir.join(&manifest.build.output).join(mode_subdir)
        } else {
            project_dir
                .join(&manifest.build.output)
                .join(mode_subdir)
                .join(target.triple())
        };
        fs::create_dir_all(&out_dir).map_err(|e| {
            format!(
                "Failed to create output directory '{}': {}",
                out_dir.display(),
                e
            )
        })?;

        let binary_path = out_dir.join(&manifest.project.name);
        let temp_asm_path = out_dir.join(format!("{}.s", manifest.project.name));

        // Package imports resolve through the declared dependencies; the
        // module loader then resolves file imports relative to each file.
        let ctx = ImportContext {
            packages: resolved
                .iter()
                .map(|d| (d.name.clone(), d.entry.clone()))
                .collect::<HashMap<_, _>>(),
        };
        // Build log: header, then one line per stage as it completes.
        // A failed stage prints FAILED in place of its line and the
        // error propagates unchanged.
        let mut log = BuildLog::new(options.verbose, options.print_log);
        log.header(
            &manifest.project.name,
            mode == BuildMode::Release,
            target,
        );
        let entry_rel = entry_path
            .strip_prefix(project_dir)
            .unwrap_or(&entry_path)
            .display()
            .to_string();
        let program = match crate::imports::load_program(&entry_path, &ctx) {
            Ok(program) => program,
            Err(diag) => {
                log.stage_failed("Parse");
                return Err(crate::render_diagnostic(&diag, &source, &entry_path));
            }
        };
        let action_count = program
            .statements
            .iter()
            .filter(|stmt| matches!(stmt, Stmt::Action { .. }))
            .count();
        log.stage(
            "Parse",
            &entry_rel,
            &format!(
                "{} ({} lines, {} action{})",
                entry_rel,
                source.lines().count(),
                action_count,
                if action_count == 1 { "" } else { "s" }
            ),
            &[],
        );
        if log.verbose() {
            // Files spliced in by the loader, in first-appearance
            // order, excluding the entry file itself.
            let entry_display = entry_path.display().to_string();
            let mut imported: Vec<String> = Vec::new();
            for source_file in &program.sources {
                if *source_file != entry_display && !imported.contains(source_file) {
                    imported.push(source_file.clone());
                }
            }
            let detail = if imported.is_empty() {
                "none".to_string()
            } else {
                imported
                    .iter()
                    .map(|path| {
                        Path::new(path)
                            .strip_prefix(project_dir)
                            .unwrap_or_else(|_| Path::new(path))
                            .display()
                            .to_string()
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            log.stage("Imports", "", &detail, &[]);
        }
        let analyzed = match crate::analyze_program(&program, entry_path.to_str().unwrap()) {
            Ok(analyzed) => analyzed,
            Err(diag) => {
                log.stage_failed("Check");
                return Err(crate::render_diagnostic(&diag, &source, &entry_path));
            }
        };
        log.stage(
            "Check",
            &format!(
                "{} action{}",
                action_count,
                if action_count == 1 { "" } else { "s" }
            ),
            &action_signatures(&analyzed),
            &[],
        );
        let ui = crate::ui::is_ui_program(&program);
        let asm_code = crate::generate_assembly(&analyzed, target);
        let stats = asm_stats(&asm_code);
        log.stage(
            "Codegen",
            &format!("{} assembly", target_arch_name(target)),
            &codegen_detail(&stats),
            &[retain_release_line(&stats)],
        );

        if let Err(e) = fs::write(&temp_asm_path, &asm_code) {
            log.stage_failed("Assemble");
            return Err(format!(
                "Failed to write assembly to '{}': {}",
                temp_asm_path.display(),
                e
            ));
        }

        let extra_cc_args: &[&str] = match mode {
            BuildMode::Debug => &["-g", "-O0"],
            BuildMode::Release => &["-O3", "-s"],
        };
        let asm_name = temp_asm_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let object_name = format!("{}.o", asm_name);
        let binary_name = binary_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let mut assemble_printed = false;
        let link_result = crate::link_native_binary_staged(
            &temp_asm_path,
            &binary_path,
            ui,
            extra_cc_args,
            target,
            &mut |commands| {
                assemble_printed = true;
                log.stage(
                    "Assemble",
                    &object_name,
                    &format!("{} -> {}", asm_name, object_name),
                    commands,
                );
            },
        );
        let _ = fs::remove_file(&temp_asm_path);
        let report = match link_result {
            Ok(report) => report,
            Err(failure) => {
                if !assemble_printed {
                    // Assembly itself failed (or a GTK fallback
                    // recompile did, after the Assemble line).
                    log.stage_failed("Assemble");
                } else if failure.stage == crate::LinkStage::Link {
                    log.extra_lines(&failure.report.link_commands);
                    log.stage_failed("Link");
                } else {
                    log.extra_lines(
                        &failure.report.assemble_commands
                            [failure.report.assemble_commands.len().saturating_sub(1)..],
                    );
                    log.stage_failed_again("Assemble");
                }
                return Err(format!("Linker Error: {}", failure.message));
            }
        };
        log.stage(
            "Link",
            &binary_name,
            report
                .link_commands
                .first()
                .map(|command| command.as_str())
                .unwrap_or(&binary_name),
            &report.link_commands[1.min(report.link_commands.len())..],
        );

        let checksum = Lockfile::compute_checksum(source.as_bytes());

        lockfile
            .packages
            .retain(|p| p.name != manifest.project.name);
        lockfile.packages.push(LockedPackage {
            name: manifest.project.name.clone(),
            version: manifest.project.version.clone(),
            source: "root".to_string(),
            checksum,
            dependencies: manifest.dependencies.keys().cloned().collect(),
        });
        lockfile.packages.sort_by(|a, b| a.name.cmp(&b.name));
        lockfile.save(&lock_path)?;

        let metadata = fs::metadata(&binary_path).map_err(|e| e.to_string())?;
        let duration = start_time.elapsed();

        Ok(BuildResult {
            binary_path,
            mode,
            target,
            duration,
            binary_size: metadata.len(),
            log_lines: log.lines,
        })
    }
}

pub(crate) fn locked_dependencies(
    resolved: &[crate::project::dependency::ResolvedDependency],
) -> Result<Vec<LockedPackage>, String> {
    let mut packages = Vec::new();
    for dep in resolved {
        let content = fs::read(&dep.entry).map_err(|e| {
            format!(
                "Failed to read dependency entry '{}': {}",
                dep.entry.display(),
                e
            )
        })?;
        packages.push(LockedPackage {
            name: dep.name.clone(),
            version: dep.version.clone(),
            source: dep.source_desc.clone(),
            checksum: Lockfile::compute_checksum(&content),
            dependencies: dep.dependencies.clone(),
        });
    }
    Ok(packages)
}
