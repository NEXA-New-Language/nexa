//! The curated package index: a git repository holding one
//! `packages/<name>.toml` file per package. `ilico add <name>` and
//! `ilico search` read it through the same git cache as dependencies
//! (no HTTP client, no new crates). Publishing is a pull request to
//! the index repository adding or updating one package file, so
//! review is the abuse control and hosting costs nothing.

use crate::project::git::{cache_root, checkout_git, offline_requested, GitSelector};
use crate::project::manifest::DependencyConfig;
use serde::Deserialize;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

pub const DEFAULT_INDEX_URL: &str = "https://github.com/NEXA-New-Language/nexa-index";

#[derive(Debug, Clone)]
pub struct IndexOptions {
    pub cache_dir: PathBuf,
    pub index_url: String,
    pub offline: bool,
}

impl Default for IndexOptions {
    fn default() -> Self {
        Self {
            cache_dir: cache_root(),
            index_url: env::var("ILICO_INDEX_URL")
                .ok()
                .filter(|u| !u.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_INDEX_URL.to_string()),
            offline: offline_requested(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct IndexEntry {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub git: String,
    /// Folder inside `git` that holds this package (monorepo
    /// layout, e.g. `packages/csv`). Absent = repository root.
    #[serde(default)]
    pub subdir: Option<String>,
    #[serde(default)]
    pub versions: Vec<IndexVersion>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct IndexVersion {
    pub version: String,
    /// The release tag, when the publisher made one. Resolution
    /// always uses `rev`; the tag is provenance.
    #[serde(default)]
    pub tag: Option<String>,
    pub rev: String,
}

impl IndexEntry {
    /// Highest version by numeric semver-ish comparison.
    pub fn latest(&self) -> Option<&IndexVersion> {
        self.versions
            .iter()
            .max_by(|a, b| version_key(&a.version).cmp(&version_key(&b.version)))
    }

    pub fn version(&self, want: &str) -> Option<&IndexVersion> {
        self.versions.iter().find(|v| v.version == want)
    }

    /// The dependency to write into ilico.toml for one index version.
    /// `rev` pins the exact commit the index reviewed; `tag` and
    /// `version` stay as human-readable provenance and a check.
    pub fn dependency_for(&self, v: &IndexVersion) -> DependencyConfig {
        DependencyConfig::Detailed {
            version: Some(v.version.clone()),
            path: None,
            git: Some(self.git.clone()),
            subdir: self.subdir.clone(),
            rev: Some(v.rev.clone()),
            tag: v.tag.clone(),
            branch: None,
        }
    }
}

fn version_key(version: &str) -> Vec<u64> {
    version
        .trim_start_matches('v')
        .split('.')
        .map(|p| p.parse::<u64>().unwrap_or(0))
        .collect()
}

/// Load every package entry from the index, refreshing the cached
/// index clone first (unless offline). If the refresh fails but a
/// previous index checkout is cached, that copy is used with a
/// warning rather than failing the command.
pub fn load_index(options: &IndexOptions) -> Result<Vec<IndexEntry>, String> {
    let dir = ensure_index(options)?;
    load_index_from_dir(&dir)
}

pub fn load_index_from_dir(dir: &Path) -> Result<Vec<IndexEntry>, String> {
    let packages_dir = dir.join("packages");
    let mut entries = Vec::new();
    if !packages_dir.is_dir() {
        return Ok(entries);
    }
    let mut files: Vec<PathBuf> = Vec::new();
    for entry in fs::read_dir(&packages_dir).map_err(|e| e.to_string())? {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.extension().and_then(|s| s.to_str()) == Some("toml") {
            files.push(path);
        }
    }
    files.sort();
    for path in files {
        let content = fs::read_to_string(&path)
            .map_err(|e| format!("Failed to read index entry '{}': {}", path.display(), e))?;
        let entry: IndexEntry = toml::from_str(&content)
            .map_err(|e| format!("Corrupted index entry '{}':\n{}", path.display(), e))?;
        entries.push(entry);
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(entries)
}

pub fn find_package<'a>(entries: &'a [IndexEntry], name: &str) -> Option<&'a IndexEntry> {
    entries.iter().find(|e| e.name == name)
}

/// Case-insensitive substring search over name + description.
/// An empty query lists everything.
pub fn search<'a>(entries: &'a [IndexEntry], query: &str) -> Vec<&'a IndexEntry> {
    let q = query.to_lowercase();
    entries
        .iter()
        .filter(|e| {
            q.is_empty()
                || e.name.to_lowercase().contains(&q)
                || e.description.to_lowercase().contains(&q)
        })
        .collect()
}

fn ensure_index(options: &IndexOptions) -> Result<PathBuf, String> {
    let head_file = options
        .cache_dir
        .join("git")
        .join(format!(
            "index-{}.head",
            crate::project::lockfile::Lockfile::compute_checksum(options.index_url.as_bytes())
        ));
    let recorded = fs::read_to_string(&head_file)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    if options.offline {
        let sha = recorded.ok_or_else(|| {
            format!(
                "Error: The package index '{}' is not in the local cache and ILICO_OFFLINE is set.\nHint: Run 'ilico search' once while online to populate the cache.",
                options.index_url
            )
        })?;
        let checkout = checkout_git(
            &options.cache_dir,
            &options.index_url,
            &GitSelector::Head,
            Some(&sha),
            false,
            true,
        )?;
        return Ok(checkout.path);
    }

    match checkout_git(
        &options.cache_dir,
        &options.index_url,
        &GitSelector::Head,
        None,
        true,
        false,
    ) {
        Ok(checkout) => {
            if let Some(parent) = head_file.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = fs::write(&head_file, format!("{}\n", checkout.sha));
            Ok(checkout.path)
        }
        Err(fetch_err) => match recorded {
            Some(sha) => {
                eprintln!(
                    "Warning: Could not refresh the package index ({}); using the cached copy.",
                    fetch_err.lines().next().unwrap_or("fetch failed")
                );
                let checkout = checkout_git(
                    &options.cache_dir,
                    &options.index_url,
                    &GitSelector::Head,
                    Some(&sha),
                    false,
                    true,
                )?;
                Ok(checkout.path)
            }
            None => Err(fetch_err),
        },
    }
}
