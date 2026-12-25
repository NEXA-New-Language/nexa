use crate::project::git::{checkout_git, GitSelector};
use crate::project::index::{find_package, load_index, IndexOptions};
use crate::project::lockfile::Lockfile;
use crate::project::manifest::{
    current_lock_path, validate_subdir, DependencyConfig, Manifest,
};
use std::collections::{BTreeMap, HashSet};
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone)]
pub struct ResolvedDependency {
    pub name: String,
    pub version: String,
    pub path: PathBuf,
    pub source_desc: String,
    pub entry: PathBuf,
    pub dependencies: Vec<String>,
}

/// How dependency resolution may use the network and cache.
/// `refresh` is set by `ilico update` (fetch mirrors, move branches);
/// ordinary builds resolve from the lockfile pin and the cache, and
/// only fetch what is missing. `offline` forbids fetching entirely.
#[derive(Debug, Clone)]
pub struct ResolveOptions {
    pub index: IndexOptions,
    pub refresh: bool,
}

impl Default for ResolveOptions {
    fn default() -> Self {
        Self {
            index: IndexOptions::default(),
            refresh: false,
        }
    }
}

impl ResolveOptions {
    pub fn for_update() -> Self {
        Self {
            refresh: true,
            ..Self::default()
        }
    }
}

struct ResolveCtx {
    options: ResolveOptions,
    /// name -> (git URL, pinned SHA) from the root project's lockfile.
    pins: BTreeMap<String, (String, String)>,
}

pub struct DependencyManager;

impl DependencyManager {
    /// Resolve path, git, and index dependencies, including
    /// transitive ones. Cached git commits are used as-is; only
    /// missing checkouts are fetched.
    pub fn resolve_all(
        manifest: &Manifest,
        project_dir: &Path,
    ) -> Result<Vec<ResolvedDependency>, String> {
        Self::resolve_all_with_options(manifest, project_dir, &ResolveOptions::default())
    }

    /// Like `resolve_all`, but fetches first so branch dependencies
    /// (and the index) move to their latest state. This is what
    /// `ilico update` runs before rewriting ilico.lock.
    pub fn resolve_all_for_update(
        manifest: &Manifest,
        project_dir: &Path,
    ) -> Result<Vec<ResolvedDependency>, String> {
        Self::resolve_all_with_options(manifest, project_dir, &ResolveOptions::for_update())
    }

    pub fn resolve_all_with_options(
        manifest: &Manifest,
        project_dir: &Path,
        options: &ResolveOptions,
    ) -> Result<Vec<ResolvedDependency>, String> {
        let root = normalize(project_dir);
        // Even a refresh/update must not silently ignore a leftover
        // nexa.lock; the rename guidance comes first.
        let lock_path = current_lock_path(project_dir)?;
        let mut pins = BTreeMap::new();
        if !options.refresh {
            if let Some(lock) = Lockfile::load(&lock_path)? {
                for pkg in &lock.packages {
                    if let Some(rest) = pkg.source.strip_prefix("git+") {
                        if let Some((url, sha)) = rest.rsplit_once('#') {
                            // Monorepo packages record
                            // git+<url>?subdir=<dir>#<sha>; the pin
                            // matches on the bare repository URL.
                            let url = url.split("?subdir=").next().unwrap_or(url);
                            pins.insert(pkg.name.clone(), (url.to_string(), sha.to_string()));
                        }
                    }
                }
            }
        }
        let ctx = ResolveCtx {
            options: options.clone(),
            pins,
        };
        let mut resolved = BTreeMap::new();
        let mut visiting = HashSet::new();
        for (name, dep) in &manifest.dependencies {
            Self::resolve_recursive(
                name,
                dep,
                project_dir,
                &root,
                &ctx,
                &mut visiting,
                &mut resolved,
            )?;
        }
        Ok(resolved.into_values().collect())
    }

    fn resolve_recursive(
        name: &str,
        dep: &DependencyConfig,
        dir: &Path,
        root: &Path,
        ctx: &ResolveCtx,
        visiting: &mut HashSet<String>,
        resolved: &mut BTreeMap<String, ResolvedDependency>,
    ) -> Result<(), String> {
        if visiting.contains(name) {
            return Err(format!(
                "Error: Dependency cycle detected involving '{}'.",
                name
            ));
        }
        let (res, dep_manifest) = Self::resolve_single(name, dep, dir, root, ctx)?;
        if let Some(existing) = resolved.get(name) {
            if existing.version != res.version || existing.path != res.path {
                return Err(format!(
                    "Error: Conflicting resolutions for dependency '{}': {} ({}) and {} ({}).",
                    name,
                    existing.version,
                    existing.path.display(),
                    res.version,
                    res.path.display()
                ));
            }
            return Ok(());
        }
        visiting.insert(name.to_string());
        for (child_name, child_dep) in &dep_manifest.dependencies {
            Self::resolve_recursive(child_name, child_dep, &res.path, root, ctx, visiting, resolved)?;
        }
        visiting.remove(name);
        resolved.insert(name.to_string(), res);
        Ok(())
    }

    fn resolve_single(
        name: &str,
        dep: &DependencyConfig,
        dir: &Path,
        root: &Path,
        ctx: &ResolveCtx,
    ) -> Result<(ResolvedDependency, Manifest), String> {
        match dep {
            DependencyConfig::Detailed {
                path: Some(rel_path),
                version,
                git: None,
                subdir,
                ..
            } => {
                if subdir.is_some() {
                    return Err(format!(
                        "Error: Dependency '{}' uses 'subdir' with a local 'path'; subdir only applies to git dependencies.",
                        name
                    ));
                }
                if rel_path.is_empty() {
                    return Err(format!("Error: Dependency '{}' has an empty path.", name));
                }
                let dep_dir = normalize(&dir.join(rel_path));
                let rel = relative_path(root, &dep_dir);
                Self::finish_resolve(
                    name,
                    dep_dir,
                    format!("path:{}", rel.display()),
                    version.as_deref(),
                )
            }
            DependencyConfig::Detailed {
                version,
                path: None,
                git: Some(url),
                subdir,
                rev,
                tag,
                branch,
            } => {
                let selector = if let Some(rev) = rev {
                    GitSelector::Rev(rev.clone())
                } else if let Some(tag) = tag {
                    GitSelector::Tag(tag.clone())
                } else if let Some(branch) = branch {
                    GitSelector::Branch(branch.clone())
                } else {
                    GitSelector::Head
                };
                let pin = ctx
                    .pins
                    .get(name)
                    .filter(|(pin_url, _)| pin_url == url)
                    .map(|(_, sha)| sha.as_str());
                let checkout = checkout_git(
                    &ctx.options.index.cache_dir,
                    url,
                    &selector,
                    pin,
                    ctx.options.refresh,
                    ctx.options.index.offline,
                )
                .map_err(|e| format!("Error resolving dependency '{}':\n{}", name, e))?;
                let dep_dir = join_subdir(&checkout.path, subdir.as_deref(), name)?;
                let source_desc = match subdir {
                    Some(subdir) => {
                        format!("git+{}?subdir={}#{}", url, subdir, checkout.sha)
                    }
                    None => format!("git+{}#{}", url, checkout.sha),
                };
                Self::finish_resolve(name, dep_dir, source_desc, version.as_deref())
            }
            DependencyConfig::Simple(want_version) => {
                // `math = "0.1.0"`: an exact version from the index.
                // Version ranges are deliberately not supported yet;
                // the lockfile pins the reviewed commit either way.
                let entries = load_index(&ctx.options.index)
                    .map_err(|e| format!("Error resolving dependency '{}':\n{}", name, e))?;
                let entry = find_package(&entries, name).ok_or_else(|| {
                    format!(
                        "Error: Package '{}' was not found in the package index.\nHint: Run 'ilico search {}' to look for similar names, or add it by git URL: ilico add --git <url>",
                        name, name
                    )
                })?;
                let version = entry.version(want_version).ok_or_else(|| {
                    let available: Vec<&str> =
                        entry.versions.iter().map(|v| v.version.as_str()).collect();
                    format!(
                        "Error: Package '{}' has no version '{}' in the index (available: {}).\nHint: Version ranges are not supported yet; pin an exact version.",
                        name,
                        want_version,
                        available.join(", ")
                    )
                })?;
                let dep = entry.dependency_for(version);
                Self::resolve_single(name, &dep, dir, root, ctx)
            }
            _ => Err(format!(
                "Error: Invalid dependency specification for '{}'. Specify exactly one of 'path = \"...\"' or 'git = \"...\"' ('subdir' only applies together with 'git').",
                name
            )),
        }
    }

    /// Shared tail of resolution: the dependency directory exists
    /// (local path or git checkout); validate its manifest and entry.
    fn finish_resolve(
        name: &str,
        dep_dir: PathBuf,
        source_desc: String,
        version: Option<&str>,
    ) -> Result<(ResolvedDependency, Manifest), String> {
        if !dep_dir.is_dir() {
            return Err(format!(
                "Error: Dependency path '{}' does not exist (declared in dependency '{}').",
                dep_dir.display(),
                name
            ));
        }
        let (dep_manifest, _) = Manifest::load_package_from_dir(&dep_dir)
            .map_err(|e| format!("Error resolving dependency '{}':\n{}", name, e))?;
        if dep_manifest.project.name != name {
            return Err(format!(
                "Error: Dependency '{}' resolves to project named '{}'.",
                name, dep_manifest.project.name
            ));
        }
        if let Some(required) = version {
            if required != dep_manifest.project.version {
                return Err(format!(
                    "Error: Dependency '{}' requires version '{}', but found '{}'.",
                    name, required, dep_manifest.project.version
                ));
            }
        }
        let entry = dep_dir.join(&dep_manifest.build.entry);
        if !entry.is_file() {
            return Err(format!(
                "Error: Dependency '{}' entry point '{}' does not exist.",
                name,
                entry.display()
            ));
        }
        Ok((
            ResolvedDependency {
                name: name.to_string(),
                version: dep_manifest.project.version.clone(),
                path: dep_dir,
                source_desc,
                entry,
                dependencies: dep_manifest.dependencies.keys().cloned().collect(),
            },
            dep_manifest,
        ))
    }

    pub fn add_dependency(manifest: &mut Manifest, name: &str, path_opt: Option<&str>) {
        if let Some(path) = path_opt {
            manifest.dependencies.insert(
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
            );
        } else {
            manifest.dependencies.insert(
                name.to_string(),
                DependencyConfig::Simple("1.0.0".to_string()),
            );
        }
    }

    pub fn remove_dependency(manifest: &mut Manifest, name: &str) -> bool {
        manifest.dependencies.remove(name).is_some()
    }
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn relative_path(from: &Path, to: &Path) -> PathBuf {
    let from = normalize(from);
    let to = normalize(to);
    let fc: Vec<_> = from.components().collect();
    let tc: Vec<_> = to.components().collect();
    let common = fc.iter().zip(tc.iter()).take_while(|(a, b)| a == b).count();
    let mut out = PathBuf::new();
    for _ in common..fc.len() {
        out.push("..");
    }
    for comp in &tc[common..] {
        out.push(comp.as_os_str());
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

/// Join a validated `subdir` onto a git checkout. The string rules
/// live in `validate_subdir`; this additionally checks, after
/// canonicalization, that the result really is inside the checkout
/// (a symlinked folder inside the repository must not smuggle
/// resolution outside it). A missing folder is left for
/// `finish_resolve` to report as a missing dependency path.
pub fn join_subdir(
    checkout: &Path,
    subdir: Option<&str>,
    dep_name: &str,
) -> Result<PathBuf, String> {
    let Some(subdir) = subdir else {
        return Ok(checkout.to_path_buf());
    };
    validate_subdir(subdir)
        .map_err(|e| format!("Error: Dependency '{}' {}", dep_name, e))?;
    let joined = checkout.join(subdir);
    if let Ok(base) = checkout.canonicalize() {
        // Walk component by component: a symlinked folder inside
        // the repository (including a dangling one, whose target
        // canonicalize() cannot resolve) must not lead outside.
        let mut prefix = checkout.to_path_buf();
        for comp in subdir.split('/') {
            prefix.push(comp);
            if let Ok(meta) = prefix.symlink_metadata() {
                if meta.file_type().is_symlink() {
                    match prefix.canonicalize() {
                        Ok(target) if target.starts_with(&base) => {}
                        _ => {
                            return Err(format!(
                                "Error: Dependency '{}' subdir '{}' resolves outside the repository checkout.",
                                dep_name, subdir
                            ));
                        }
                    }
                }
            }
        }
        if let Ok(target) = joined.canonicalize() {
            if !target.starts_with(&base) {
                return Err(format!(
                    "Error: Dependency '{}' subdir '{}' resolves outside the repository checkout.",
                    dep_name, subdir
                ));
            }
        }
    }
    Ok(joined)
}
