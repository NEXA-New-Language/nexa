//! Git dependencies + curated index: local git repositories stand in
//! for remotes, and every resolution uses a hermetic cache dir.

use nexa::project::dependency::{DependencyManager, ResolveOptions};
use nexa::project::index::{load_index, search, IndexOptions};
use nexa::project::lockfile::{LockedPackage, Lockfile};
use nexa::project::manifest::{DependencyConfig, Manifest};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn temp_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(format!(
        "target/package-tests/{}-{}-{}",
        name,
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=NEXA Test", "-c", "user.email=test@example.com"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn write_package(dir: &Path, name: &str, version: &str, body: &str) {
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("nexa.toml"),
        format!(
            "[project]\nname = \"{}\"\nversion = \"{}\"\ndescription = \"test package\"\nauthors = []\n\n[language]\nversion = \"1.1\"\n\n[build]\nentry = \"src/main.nexa\"\ntarget = \"native\"\noptimization = \"release\"\noutput = \"build\"\n\n[dependencies]\n",
            name, version
        ),
    )
    .unwrap();
    fs::write(dir.join("src/main.nexa"), body).unwrap();
}

/// A package in a git repo with one tagged commit; returns (dir, sha).
fn git_package(root: &Path, name: &str, version: &str, body: &str) -> (PathBuf, String) {
    let dir = root.join(name);
    write_package(&dir, name, version, body);
    git(&dir, &["init", "-q", "-b", "main"]);
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-qm", "v1"]);
    git(&dir, &["tag", &format!("v{}", version)]);
    let sha = git(&dir, &["rev-parse", "HEAD"]);
    (dir, sha)
}

fn app_with_dep(root: &Path, dep_name: &str, dep: DependencyConfig) -> (PathBuf, Manifest) {
    let app = root.join("app");
    write_package(&app, "app", "1.0.0", "print(1)\n");
    let (mut manifest, path) = Manifest::load_from_dir(&app).unwrap();
    manifest.dependencies.insert(dep_name.to_string(), dep);
    manifest.save(&path).unwrap();
    (app, manifest)
}

fn options(cache: &Path, index_url: &str, offline: bool, refresh: bool) -> ResolveOptions {
    ResolveOptions {
        index: IndexOptions {
            cache_dir: cache.to_path_buf(),
            index_url: index_url.to_string(),
            offline,
        },
        refresh,
    }
}

fn detailed_git(url: &str, tag: Option<&str>, branch: Option<&str>) -> DependencyConfig {
    DependencyConfig::Detailed {
        version: None,
        path: None,
        git: Some(url.to_string()),
        rev: None,
        tag: tag.map(|s| s.to_string()),
        branch: branch.map(|s| s.to_string()),
    }
}

#[test]
fn git_tag_dependency_resolves_and_pins_sha_in_source() {
    let root = temp_dir("git_tag");
    let (lib, sha) = git_package(&root, "lib", "0.1.0", "action answer() {\n    return 42\n}\n");
    let url = lib.to_string_lossy().to_string();
    let (app, manifest) = app_with_dep(&root, "lib", detailed_git(&url, Some("v0.1.0"), None));
    let cache = root.join("cache");

    let resolved = DependencyManager::resolve_all_with_options(
        &manifest,
        &app,
        &options(&cache, "unused", false, false),
    )
    .unwrap();
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].version, "0.1.0");
    assert_eq!(resolved[0].source_desc, format!("git+{}#{}", url, sha));
    assert!(resolved[0].entry.is_file());
    assert!(resolved[0].path.starts_with(&cache));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn pinned_git_dependency_rebuilds_offline_from_cache() {
    let root = temp_dir("git_offline");
    let (lib, sha) = git_package(&root, "lib", "0.1.0", "action answer() {\n    return 42\n}\n");
    let url = lib.to_string_lossy().to_string();
    let (app, manifest) = app_with_dep(&root, "lib", detailed_git(&url, Some("v0.1.0"), None));
    let cache = root.join("cache");

    let resolved = DependencyManager::resolve_all_with_options(
        &manifest,
        &app,
        &options(&cache, "unused", false, false),
    )
    .unwrap();
    // Record the pin the way a build would.
    let mut lock = Lockfile::new();
    lock.packages.push(LockedPackage {
        name: "lib".to_string(),
        version: "0.1.0".to_string(),
        source: resolved[0].source_desc.clone(),
        checksum: "x".to_string(),
        dependencies: vec![],
    });
    lock.save(&app.join("nexa.lock")).unwrap();

    // The remote disappears; the pinned checkout must still resolve.
    fs::rename(&lib, root.join("lib-gone")).unwrap();
    let again = DependencyManager::resolve_all_with_options(
        &manifest,
        &app,
        &options(&cache, "unused", true, false),
    )
    .unwrap();
    assert_eq!(again[0].source_desc, format!("git+{}#{}", url, sha));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn branch_dependency_only_moves_on_refresh() {
    let root = temp_dir("git_branch");
    let (lib, sha1) = git_package(&root, "lib", "0.1.0", "action answer() {\n    return 1\n}\n");
    let url = lib.to_string_lossy().to_string();
    let (app, manifest) = app_with_dep(&root, "lib", detailed_git(&url, None, Some("main")));
    let cache = root.join("cache");

    let first = DependencyManager::resolve_all_with_options(
        &manifest,
        &app,
        &options(&cache, "unused", false, false),
    )
    .unwrap();
    assert!(first[0].source_desc.ends_with(&sha1));

    // Upstream moves; a plain resolve keeps the cached commit...
    fs::write(lib.join("src/main.nexa"), "action answer() {\n    return 2\n}\n").unwrap();
    git(&lib, &["commit", "-qam", "v2"]);
    let sha2 = git(&lib, &["rev-parse", "HEAD"]);
    let cached = DependencyManager::resolve_all_with_options(
        &manifest,
        &app,
        &options(&cache, "unused", false, false),
    )
    .unwrap();
    assert!(cached[0].source_desc.ends_with(&sha1));

    // ...and only refresh (nexa update) picks the new commit up.
    let updated = DependencyManager::resolve_all_with_options(
        &manifest,
        &app,
        &options(&cache, "unused", false, true),
    )
    .unwrap();
    assert!(updated[0].source_desc.ends_with(&sha2));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn index_search_and_simple_version_dependency() {
    let root = temp_dir("index");
    let (lib, sha) = git_package(
        &root,
        "math",
        "0.1.0",
        "action math_answer() {\n    return 42\n}\n",
    );
    let lib_url = lib.to_string_lossy().to_string();

    // A local index repository with one package entry.
    let index = root.join("nexa-index");
    fs::create_dir_all(index.join("packages")).unwrap();
    fs::write(
        index.join("packages/math.toml"),
        format!(
            "name = \"math\"\ndescription = \"Small math helpers\"\ngit = \"{}\"\n\n[[versions]]\nversion = \"0.1.0\"\ntag = \"v0.1.0\"\nrev = \"{}\"\n",
            lib_url, sha
        ),
    )
    .unwrap();
    git(&index, &["init", "-q", "-b", "main"]);
    git(&index, &["add", "-A"]);
    git(&index, &["commit", "-qm", "index math"]);
    let index_url = index.to_string_lossy().to_string();
    let cache = root.join("cache");

    let entries = load_index(&IndexOptions {
        cache_dir: cache.clone(),
        index_url: index_url.clone(),
        offline: false,
    })
    .unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(search(&entries, "math").len(), 1);
    assert_eq!(search(&entries, "helpers").len(), 1);
    assert_eq!(search(&entries, "nope").len(), 0);
    assert_eq!(entries[0].latest().unwrap().version, "0.1.0");

    // `math = "0.1.0"` in nexa.toml resolves through the index and
    // pins the reviewed commit.
    let (app, manifest) = app_with_dep(
        &root,
        "math",
        DependencyConfig::Simple("0.1.0".to_string()),
    );
    let resolved = DependencyManager::resolve_all_with_options(
        &manifest,
        &app,
        &options(&cache, &index_url, false, false),
    )
    .unwrap();
    assert_eq!(
        resolved[0].source_desc,
        format!("git+{}#{}", lib_url, sha)
    );

    // Unknown version is an explicit error, not a silent fallback.
    let (app2, manifest2) = {
        let app2 = root.join("app2");
        write_package(&app2, "app2", "1.0.0", "print(1)\n");
        let (mut m, p) = Manifest::load_from_dir(&app2).unwrap();
        m.dependencies
            .insert("math".to_string(), DependencyConfig::Simple("9.9.9".to_string()));
        m.save(&p).unwrap();
        (app2, m)
    };
    let err = DependencyManager::resolve_all_with_options(
        &manifest2,
        &app2,
        &options(&cache, &index_url, false, false),
    )
    .unwrap_err();
    assert!(err.contains("no version '9.9.9'"), "unexpected: {}", err);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn manifest_git_dependency_round_trips_and_validates() {
    let root = temp_dir("manifest_git");
    let app = root.join("app");
    write_package(&app, "app", "1.0.0", "print(1)\n");
    let toml_path = app.join("nexa.toml");
    let mut content = fs::read_to_string(&toml_path).unwrap();
    content.push_str(
        "math = { git = \"https://github.com/NEXA-New-Language/nexa-math\", tag = \"v0.1.0\" }\nstrings = \"0.1.0\"\n",
    );
    fs::write(&toml_path, content).unwrap();
    let (manifest, path) = Manifest::load_from_dir(&app).unwrap();
    manifest.save(&path).unwrap();
    let saved = fs::read_to_string(&path).unwrap();
    assert!(saved.contains("nexa-math"), "saved manifest:\n{}", saved);
    assert!(!saved.contains("path ="), "saved manifest:\n{}", saved);
    // And it parses back.
    Manifest::load_from_dir(&app).unwrap();

    // path + git together is rejected at load time.
    let mut bad = fs::read_to_string(&path).unwrap();
    bad.push_str("bad = { path = \"../bad\", git = \"https://example.com/bad\" }\n");
    fs::write(&path, bad).unwrap();
    let err = Manifest::load_from_dir(&app).unwrap_err();
    assert!(err.contains("both 'path' and 'git'"), "unexpected: {}", err);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn command_executing_git_transports_are_refused() {
    let root = temp_dir("ext_transport");
    let (app, manifest) = app_with_dep(
        &root,
        "evil",
        detailed_git("ext::sh -c touch pwned", None, None),
    );
    let err = DependencyManager::resolve_all_with_options(
        &manifest,
        &app,
        &options(&root.join("cache"), "unused", false, false),
    )
    .unwrap_err();
    assert!(err.contains("ext/fd transports"), "unexpected: {}", err);
    assert!(!root.join("pwned").exists());
    let _ = fs::remove_dir_all(&root);
}
