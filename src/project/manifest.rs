use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Manifest {
    pub project: ProjectConfig,
    pub language: LanguageConfig,
    #[serde(default)]
    pub build: BuildConfig,
    #[serde(default)]
    pub dependencies: BTreeMap<String, DependencyConfig>,
    #[serde(default, rename = "dev-dependencies")]
    pub dev_dependencies: BTreeMap<String, DependencyConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProjectConfig {
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub authors: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LanguageConfig {
    pub version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BuildConfig {
    #[serde(default = "default_entry")]
    pub entry: String,
    #[serde(default = "default_target")]
    pub target: String,
    #[serde(default = "default_optimization")]
    pub optimization: String,
    #[serde(default = "default_output")]
    pub output: String,
}

fn default_entry() -> String {
    "src/main.nexa".to_string()
}
fn default_target() -> String {
    "native".to_string()
}
fn default_optimization() -> String {
    "release".to_string()
}
fn default_output() -> String {
    "build".to_string()
}

impl Default for BuildConfig {
    fn default() -> Self {
        Self {
            entry: default_entry(),
            target: default_target(),
            optimization: default_optimization(),
            output: default_output(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum DependencyConfig {
    Simple(String),
    Detailed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        git: Option<String>,
        /// Folder inside the git repository that holds this package
        /// (monorepo layout, e.g. `packages/csv`). Only valid with
        /// `git`; absent means the package is at the repository root.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subdir: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rev: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tag: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
    },
}

pub const MANIFEST_FILE: &str = "ilico.toml";
pub const LEGACY_MANIFEST_FILE: &str = "nexa.toml";
pub const LOCK_FILE: &str = "ilico.lock";
pub const LEGACY_LOCK_FILE: &str = "nexa.lock";

/// The one current lockfile path for a project. A leftover
/// `nexa.lock` is not read: v2.0.0 renamed the tool's files, and
/// silently keeping two names would preserve exactly the ambiguity
/// the rename removes. The error tells the user the one-step fix.
pub fn current_lock_path(dir: &Path) -> Result<PathBuf, String> {
    let legacy = dir.join(LEGACY_LOCK_FILE);
    if legacy.exists() {
        if dir.join(LOCK_FILE).exists() {
            return Err(format!(
                "Error: Found both 'ilico.lock' and the old 'nexa.lock' in '{}'.\nHint: Delete 'nexa.lock'; ilico only uses 'ilico.lock' since v2.0.0.",
                dir.display()
            ));
        }
        return Err(format!(
            "Error: Found 'nexa.lock' in '{}'. Since v2.0.0 the lockfile is named 'ilico.lock'.\nHint: Rename 'nexa.lock' to 'ilico.lock', or delete it and run 'ilico update'.",
            dir.display()
        ));
    }
    Ok(dir.join(LOCK_FILE))
}

impl Manifest {
    pub fn load_from_dir(dir: &Path) -> Result<(Self, PathBuf), String> {
        let manifest_path = dir.join(MANIFEST_FILE);
        let legacy_path = dir.join(LEGACY_MANIFEST_FILE);
        if manifest_path.exists() && legacy_path.exists() {
            return Err(format!(
                "Error: Found both 'ilico.toml' and the old 'nexa.toml' in '{}'.\nHint: Delete or rename 'nexa.toml'; ilico only reads 'ilico.toml' since v2.0.0.",
                dir.display()
            ));
        }
        if !manifest_path.exists() {
            if legacy_path.exists() {
                return Err(format!(
                    "Error: Found 'nexa.toml' in '{}'. Since v2.0.0 the project file is named 'ilico.toml'.\nHint: Rename 'nexa.toml' to 'ilico.toml' (and 'nexa.lock' to 'ilico.lock' if present), then run ilico again.",
                    dir.display()
                ));
            }
            return Err(format!(
                "Could not find 'ilico.toml' in '{}'.\nHint: Run 'ilico init' or 'ilico new <name>' to create a project.",
                dir.display()
            ));
        }

        let content = fs::read_to_string(&manifest_path)
            .map_err(|e| format!("Failed to read '{}': {}", manifest_path.display(), e))?;

        let manifest: Manifest = toml::from_str(&content)
            .map_err(|e| format!("Failed to parse '{}':\n{}", manifest_path.display(), e))?;

        manifest.validate(&manifest_path)?;
        Ok((manifest, manifest_path))
    }

    /// Load a dependency package's manifest. Same ilico.toml-only
    /// rule as projects, but the guidance is addressed to the
    /// package author: telling a user to rename a file inside the
    /// git cache checkout would be wrong, because the next fetch
    /// would restore it and the fix belongs in the package repo.
    pub fn load_package_from_dir(dir: &Path) -> Result<(Self, PathBuf), String> {
        let manifest_path = dir.join(MANIFEST_FILE);
        let legacy_path = dir.join(LEGACY_MANIFEST_FILE);
        if manifest_path.exists() && legacy_path.exists() {
            return Err(format!(
                "Error: Package in '{}' contains both 'ilico.toml' and the old 'nexa.toml'.\nHint: The package needs updating: remove 'nexa.toml' from the package repository; ilico only reads 'ilico.toml' since v2.0.0.",
                dir.display()
            ));
        }
        if !manifest_path.exists() && legacy_path.exists() {
            return Err(format!(
                "Error: Package in '{}' still uses 'nexa.toml'. Since v2.0.0 package manifests are named 'ilico.toml'.\nHint: The package needs updating: rename 'nexa.toml' to 'ilico.toml' in the package repository, then publish or pin the updated revision.",
                dir.display()
            ));
        }
        Self::load_from_dir(dir)
    }

    pub fn validate(&self, path: &Path) -> Result<(), String> {
        let filename = path.to_string_lossy();

        if self.project.name.is_empty() {
            return Err(format!(
                "Error: Invalid project configuration in {}\nProject name cannot be empty.",
                filename
            ));
        }
        let first_char = self.project.name.chars().next().unwrap();
        if !first_char.is_ascii_alphabetic() {
            return Err(format!(
                "Error: Invalid project name '{}' in {}\nProject name must start with an ASCII letter (a-z, A-Z).\nHint: Use a name like 'my_app' or 'game_engine'.",
                self.project.name, filename
            ));
        }
        if !self
            .project
            .name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err(format!(
                "Error: Invalid project name '{}' in {}\nProject name can only contain alphanumeric characters, underscores, and hyphens.",
                self.project.name, filename
            ));
        }

        let parts: Vec<&str> = self.project.version.split('.').collect();
        if parts.len() < 2 || parts.len() > 3 || parts.iter().any(|p| p.parse::<u32>().is_err()) {
            return Err(format!(
                "Error: Invalid version format '{}' in {}\nVersion must be in SemVer format (e.g. '1.0.0' or '0.1').",
                self.project.version, filename
            ));
        }

        if self.build.target != "native" {
            return Err(format!(
                "Error: Unsupported build target '{}' in {}\nSupported targets: 'native' (Linux x86-64).\nNote: WebAssembly and other cross-compilation targets are planned for future versions.",
                self.build.target, filename
            ));
        }

        if self.build.optimization != "debug" && self.build.optimization != "release" {
            return Err(format!(
                "Error: Invalid optimization mode '{}' in {}\nValid options are 'debug' or 'release'.",
                self.build.optimization, filename
            ));
        }

        if !matches!(
            self.language.version.as_str(),
            "1.0" | "1.0.0" | "1.1" | "1.1.0"
        ) {
            return Err(format!(
                "Error: Unsupported language version '{}' in {}\nSupported language versions: '1.0', '1.1'.",
                self.language.version, filename
            ));
        }

        for (name, dep) in self.dependencies.iter().chain(self.dev_dependencies.iter()) {
            validate_dependency(name, dep, &filename)?;
        }

        validate_relative_path("build.entry", &self.build.entry, &filename)?;
        validate_relative_path("build.output", &self.build.output, &filename)?;
        if self.build.output == "." || self.build.output.is_empty() {
            return Err(format!(
                "Error: Invalid build.output '{}' in {}\nOutput must be a project-relative build directory.",
                self.build.output, filename
            ));
        }

        Ok(())
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let content = toml::to_string_pretty(self)
            .map_err(|e| format!("Failed to serialize manifest: {}", e))?;
        fs::write(path, content)
            .map_err(|e| format!("Failed to write manifest to '{}': {}", path.display(), e))?;
        Ok(())
    }
}

fn validate_relative_path(field: &str, value: &str, filename: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("Error: {} cannot be empty in {}", field, filename));
    }
    let path = Path::new(value);
    if path.is_absolute() {
        return Err(format!(
            "Error: {} must be a relative path in {} (found '{}').",
            field, filename, value
        ));
    }
    for comp in path.components() {
        if matches!(
            comp,
            std::path::Component::ParentDir
                | std::path::Component::RootDir
                | std::path::Component::Prefix(_)
        ) {
            return Err(format!(
                "Error: {} must stay inside the project directory in {} (found '{}').",
                field, filename, value
            ));
        }
    }
    Ok(())
}


fn validate_dependency(name: &str, dep: &DependencyConfig, filename: &str) -> Result<(), String> {
    match dep {
        DependencyConfig::Simple(version) => {
            if version.trim().is_empty() {
                return Err(format!(
                    "Error: Dependency '{}' in {} has an empty version.",
                    name, filename
                ));
            }
        }
        DependencyConfig::Detailed {
            path,
            git,
            subdir,
            rev,
            tag,
            branch,
            ..
        } => {
            match (path, git) {
                (Some(_), Some(_)) => {
                    return Err(format!(
                        "Error: Dependency '{}' in {} specifies both 'path' and 'git'; choose one.",
                        name, filename
                    ));
                }
                (None, None) => {
                    return Err(format!(
                        "Error: Dependency '{}' in {} must specify 'path' or 'git'.",
                        name, filename
                    ));
                }
                _ => {}
            }
            if subdir.is_some() && git.is_none() {
                return Err(format!(
                    "Error: Dependency '{}' in {} uses 'subdir' without 'git'; subdir names a folder inside a git repository.",
                    name, filename
                ));
            }
            if let Some(subdir) = subdir {
                validate_subdir(subdir).map_err(|e| {
                    format!("Error: Dependency '{}' in {} {}", name, filename, e)
                })?;
            }
            if git.is_none() && (rev.is_some() || tag.is_some() || branch.is_some()) {
                return Err(format!(
                    "Error: Dependency '{}' in {} uses rev/tag/branch without 'git'.",
                    name, filename
                ));
            }
            if let Some(url) = git {
                if url.trim().is_empty() || url.starts_with('-') {
                    return Err(format!(
                        "Error: Dependency '{}' in {} has an invalid git URL.",
                        name, filename
                    ));
                }
            }
            for (field, value) in [("rev", rev), ("tag", tag), ("branch", branch)] {
                if let Some(value) = value {
                    if value.trim().is_empty()
                        || value.starts_with('-')
                        || value.chars().any(|c| c.is_whitespace() || c.is_control())
                        || value.contains("..")
                    {
                        return Err(format!(
                            "Error: Dependency '{}' in {} has an invalid {} '{}'.",
                            name, filename, field, value
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

/// A `subdir` names the folder inside a git checkout that holds the
/// package. It is written by the index (or by hand in ilico.toml), so
/// treat it as untrusted input: a plain relative path with `/`
/// separators, no empty / `.` / `..` components, no backslashes, no
/// leading or trailing slash. Anything else could point resolution
/// outside the checkout.
pub fn validate_subdir(subdir: &str) -> Result<(), String> {
    let bad = |why: &str| -> String {
        format!("has an invalid subdir '{}': {}.", subdir, why)
    };
    if subdir.is_empty() {
        return Err(bad("subdir cannot be empty"));
    }
    if subdir.starts_with('/') || subdir.ends_with('/') {
        return Err(bad("subdir must not start or end with '/'"));
    }
    if subdir.contains('\\') {
        return Err(bad("subdir must use '/' separators, not backslashes"));
    }
    if subdir.chars().any(|c| c.is_control()) {
        return Err(bad("subdir must not contain control characters"));
    }
    // Windows drive / scheme-looking prefixes have no place here.
    if subdir.as_bytes().get(1) == Some(&b':') {
        return Err(bad("subdir must be a relative path inside the repository"));
    }
    for comp in subdir.split('/') {
        match comp {
            "" => return Err(bad("subdir must not contain empty components ('//')")),
            "." => return Err(bad("subdir must not contain '.' components")),
            ".." => {
                return Err(bad(
                    "subdir must not contain '..' components; it must stay inside the repository",
                ))
            }
            _ => {}
        }
    }
    Ok(())
}
