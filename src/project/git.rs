//! Git fetching for package dependencies and the package index.
//!
//! The compiler deliberately shells out to the user's `git` instead of
//! linking a git/HTTP library: NEXA's own dependency list stays
//! `serde` + `toml`. Repositories are mirrored once under
//! `<cache>/git/repos/` and each pinned commit is checked out under
//! `<cache>/git/checkouts/<repo>-<sha>/`, so a cached commit can be
//! rebuilt with no network access at all.

use crate::project::lockfile::Lockfile;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitSelector {
    Rev(String),
    Tag(String),
    Branch(String),
    Head,
}

impl GitSelector {
    fn rev_parse_expr(&self) -> String {
        match self {
            GitSelector::Rev(rev) => format!("{}^{{commit}}", rev),
            GitSelector::Tag(tag) => format!("refs/tags/{}^{{commit}}", tag),
            GitSelector::Branch(branch) => format!("refs/heads/{}^{{commit}}", branch),
            GitSelector::Head => "HEAD^{commit}".to_string(),
        }
    }

    fn describe(&self) -> String {
        match self {
            GitSelector::Rev(rev) => format!("rev '{}'", rev),
            GitSelector::Tag(tag) => format!("tag '{}'", tag),
            GitSelector::Branch(branch) => format!("branch '{}'", branch),
            GitSelector::Head => "the default branch".to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct GitCheckout {
    pub path: PathBuf,
    pub sha: String,
}

/// Root of ilico's cache (`~/.cache/ilico` on Unix,
/// `%LOCALAPPDATA%\ilico\cache` on Windows). `ILICO_CACHE_DIR`
/// overrides it, which is also how tests stay hermetic. The old
/// `~/.cache/nexa` is not read or migrated; it is only a cache, so
/// the next online run repopulates the new location.
pub fn cache_root() -> PathBuf {
    if let Ok(dir) = env::var("ILICO_CACHE_DIR") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir);
        }
    }
    if cfg!(windows) {
        if let Ok(dir) = env::var("LOCALAPPDATA") {
            return PathBuf::from(dir).join("ilico").join("cache");
        }
        if let Ok(dir) = env::var("USERPROFILE") {
            return PathBuf::from(dir).join(".cache").join("ilico");
        }
    }
    if let Ok(dir) = env::var("XDG_CACHE_HOME") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir).join("ilico");
        }
    }
    if let Ok(dir) = env::var("HOME") {
        return PathBuf::from(dir).join(".cache").join("ilico");
    }
    PathBuf::from(".ilico-cache")
}

pub fn offline_requested() -> bool {
    matches!(
        env::var("ILICO_OFFLINE").ok().as_deref(),
        Some("1") | Some("true") | Some("TRUE") | Some("yes")
    )
}

/// Check out `url` at `selector` (or at `pinned_sha` when given and
/// `refresh` is false), fetching only when the cache cannot already
/// satisfy the request. `refresh` (used by `ilico update` and index
/// lookups) fetches the mirror first so branches and the index move;
/// a pinned, already-checked-out commit is never re-fetched.
pub fn checkout_git(
    cache_dir: &Path,
    url: &str,
    selector: &GitSelector,
    pinned_sha: Option<&str>,
    refresh: bool,
    offline: bool,
) -> Result<GitCheckout, String> {
    validate_url(url)?;
    validate_selector(selector)?;
    if let Some(sha) = pinned_sha {
        validate_sha(sha)?;
        let path = checkout_path(cache_dir, url, sha);
        if path.is_dir() {
            verify_checkout(&path, sha)?;
            return Ok(GitCheckout {
                path,
                sha: sha.to_string(),
            });
        }
    }

    let mirror = mirror_path(cache_dir, url);
    let mut fetched = false;
    if !mirror.is_dir() {
        if offline {
            return Err(format!(
                "Error: '{}' is not in the local cache and ILICO_OFFLINE is set.\nHint: Run 'ilico update' once while online to populate the cache.",
                url
            ));
        }
        clone_mirror(url, &mirror)?;
        fetched = true;
    } else if refresh {
        if offline {
            // Refresh was requested but the user forbade the network:
            // fall through and resolve from the cached mirror.
        } else {
            fetch_mirror(&mirror, url)?;
            fetched = true;
        }
    }

    // A lockfile pin wins over the selector: the selector describes
    // where the pin came from, the pin is what actually gets built.
    let sha = if let Some(sha) = pinned_sha {
        sha.to_string()
    } else {
        match resolve_selector(&mirror, selector) {
            Ok(sha) => sha,
            Err(first_err) => {
                if fetched || offline {
                    return Err(first_err);
                }
                // The cached mirror may simply be stale (e.g. a tag
                // published after the last fetch). Fetch once, retry.
                fetch_mirror(&mirror, url)?;
                resolve_selector(&mirror, selector)?
            }
        }
    };

    let path = checkout_path(cache_dir, url, &sha);
    if path.is_dir() {
        verify_checkout(&path, &sha)?;
    } else {
        create_checkout(&mirror, &path, &sha, url)?;
    }
    Ok(GitCheckout { path, sha })
}

fn validate_url(url: &str) -> Result<(), String> {
    if url.trim().is_empty() || url.starts_with('-') || url.chars().any(|c| c.is_control()) {
        return Err(format!("Error: Invalid git URL '{}'.", url));
    }
    // Block git transports that execute arbitrary commands
    // (`ext::sh -c ...`): a dependency URL must never be code
    // execution at fetch time. Plain paths and scp-like SSH
    // (`git@github.com:user/repo`) stay allowed.
    let lower = url.to_lowercase();
    if lower.starts_with("ext::") || lower.starts_with("fd::") {
        return Err(format!(
            "Error: Refusing git URL '{}': ext/fd transports execute commands and are not allowed for dependencies.",
            url
        ));
    }
    if let Some((scheme, _)) = lower.split_once("://") {
        if !matches!(scheme, "https" | "http" | "git" | "ssh" | "file") {
            return Err(format!(
                "Error: Refusing git URL '{}': unsupported scheme '{}'.",
                url, scheme
            ));
        }
    }
    Ok(())
}

fn validate_selector(selector: &GitSelector) -> Result<(), String> {
    let value = match selector {
        GitSelector::Rev(v) | GitSelector::Tag(v) | GitSelector::Branch(v) => v,
        GitSelector::Head => return Ok(()),
    };
    if value.trim().is_empty()
        || value.starts_with('-')
        || value.contains("..")
        || value.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(format!("Error: Invalid git ref '{}'.", value));
    }
    Ok(())
}

fn validate_sha(sha: &str) -> Result<(), String> {
    if (sha.len() == 40 || sha.len() == 64) && sha.chars().all(|c| c.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(format!(
            "Error: Invalid pinned commit '{}' in ilico.lock (expected a full commit SHA).",
            sha
        ))
    }
}

fn repo_key(url: &str) -> String {
    // Human-recognizable prefix + a hash of the full URL so two
    // different remotes never share a cache slot. The hash is the
    // lockfile FNV-1a; collisions would only mix caches of different
    // URLs, and the checkout HEAD is verified against the pinned SHA
    // before use, so integrity does not rest on this hash.
    let mut slug: String = url
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    while slug.contains("--") {
        slug = slug.replace("--", "-");
    }
    let slug = slug.trim_matches('-');
    let tail: String = slug.chars().rev().take(48).collect::<String>().chars().rev().collect();
    format!("{}-{}", tail, Lockfile::compute_checksum(url.as_bytes()))
}

fn mirror_path(cache_dir: &Path, url: &str) -> PathBuf {
    cache_dir.join("git").join("repos").join(repo_key(url))
}

fn checkout_path(cache_dir: &Path, url: &str, sha: &str) -> PathBuf {
    cache_dir
        .join("git")
        .join("checkouts")
        .join(format!("{}-{}", repo_key(url), sha))
}

fn run_git(args: &[&str], context: &str) -> Result<String, String> {
    let output = Command::new("git").args(args).output().map_err(|e| {
        format!(
            "Error: Could not run 'git' ({}).\nHint: Git dependencies need git installed and on PATH. Install git, then retry.",
            e
        )
    })?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(format!(
            "Error: {} failed.\n{}",
            context,
            if stderr.is_empty() {
                format!("git exited with {}", output.status)
            } else {
                stderr
            }
        ))
    }
}

fn clone_mirror(url: &str, mirror: &Path) -> Result<(), String> {
    if let Some(parent) = mirror.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mirror_str = mirror.to_string_lossy().to_string();
    run_git(
        &["clone", "--mirror", "--", url, &mirror_str],
        &format!("Cloning '{}'", url),
    )?;
    Ok(())
}

fn fetch_mirror(mirror: &Path, url: &str) -> Result<(), String> {
    let mirror_str = mirror.to_string_lossy().to_string();
    run_git(
        &["-C", &mirror_str, "fetch", "--prune", "--tags", "origin"],
        &format!("Fetching '{}'", url),
    )?;
    Ok(())
}

fn resolve_selector(mirror: &Path, selector: &GitSelector) -> Result<String, String> {
    let mirror_str = mirror.to_string_lossy().to_string();
    let expr = selector.rev_parse_expr();
    run_git(
        &["-C", &mirror_str, "rev-parse", "--verify", "--quiet", &expr],
        &format!("Resolving {}", selector.describe()),
    )
    .map_err(|_| {
        format!(
            "Error: Could not resolve {} in the fetched repository.\nHint: Check the rev/tag/branch name in ilico.toml.",
            selector.describe()
        )
    })
}

fn create_checkout(mirror: &Path, path: &Path, sha: &str, url: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mirror_str = mirror.to_string_lossy().to_string();
    let path_str = path.to_string_lossy().to_string();
    run_git(
        &["clone", "--no-checkout", "--", &mirror_str, &path_str],
        &format!("Checking out '{}' at {}", url, sha),
    )?;
    run_git(
        &["-C", &path_str, "checkout", "--detach", "--quiet", sha],
        &format!("Checking out '{}' at {}", url, sha),
    )?;
    verify_checkout(path, sha)
}

fn verify_checkout(path: &Path, sha: &str) -> Result<(), String> {
    let path_str = path.to_string_lossy().to_string();
    let head = run_git(
        &["-C", &path_str, "rev-parse", "HEAD"],
        "Verifying the cached checkout",
    )?;
    if head != sha {
        return Err(format!(
            "Error: Cached checkout '{}' is at {}, expected the pinned {}.\nHint: Delete that cache directory and run 'ilico update'.",
            path.display(),
            head,
            sha
        ));
    }
    let dirty = run_git(
        &[
            "-C",
            &path_str,
            "status",
            "--porcelain",
            "--untracked-files=no",
        ],
        "Verifying the cached checkout",
    )?;
    if !dirty.is_empty() {
        return Err(format!(
            "Error: Cached dependency checkout '{}' has modified tracked files:\n{}\nHint: Dependencies are read-only; delete that cache directory and run 'ilico update' to restore the pinned commit.",
            path.display(),
            dirty
        ));
    }
    Ok(())
}
