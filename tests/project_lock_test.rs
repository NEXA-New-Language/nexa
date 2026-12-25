use nexa::project::builder::{BuildMode, NativeBuilder};
use nexa::project::lockfile::Lockfile;
use nexa::project::manifest::Manifest;
use nexa::project::template::ProjectTemplate;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn temp_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(format!(
        "target/project-lock-tests/{}-{}-{}",
        name,
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn build_verifies_and_updates_lockfile_for_path_dependencies() {
    let root = temp_dir("dep_lock");
    let app = root.join("app");
    let lib = root.join("lib");
    ProjectTemplate::create_project(&app, "app").unwrap();
    ProjectTemplate::create_project(&lib, "lib").unwrap();

    let (mut manifest, path) = Manifest::load_from_dir(&app).unwrap();
    manifest.dependencies.insert(
        "lib".to_string(),
        nexa::project::manifest::DependencyConfig::Detailed {
            version: Some("1.0.0".to_string()),
            path: Some("../lib".to_string()),
            git: None,
            subdir: None,
            rev: None,
            tag: None,
            branch: None,
        },
    );
    manifest.save(&path).unwrap();

    NativeBuilder::build(&app, BuildMode::Debug).unwrap();
    let lock = Lockfile::load(&app.join("ilico.lock")).unwrap().unwrap();
    assert!(lock.packages.iter().any(|p| p.name == "lib"));
    assert!(lock.packages.iter().any(|p| p.name == "app"));

    // Changing dependency source must invalidate the lock until update/build sync.
    fs::write(lib.join("src/main.nexa"), "print(\"changed\")\n").unwrap();
    let err = NativeBuilder::build(&app, BuildMode::Debug).unwrap_err();
    assert!(err.contains("out of date"), "unexpected error: {}", err);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn manifest_rejects_unsafe_paths() {
    let root = temp_dir("unsafe_paths");
    ProjectTemplate::create_project(&root, "unsafe").unwrap();
    let (mut manifest, path) = Manifest::load_from_dir(&root).unwrap();
    manifest.build.output = "../outside".to_string();
    manifest.save(&path).unwrap();
    let err = Manifest::load_from_dir(&root).unwrap_err();
    assert!(err.contains("build.output"));

    let content = fs::read_to_string(root.join("ilico.toml")).unwrap();
    let mut manifest: Manifest = toml::from_str(&content).unwrap();
    manifest.build.output = "build".to_string();
    manifest.build.entry = "/etc/passwd".to_string();
    manifest.save(&root.join("ilico.toml")).unwrap();
    let err = Manifest::load_from_dir(&root).unwrap_err();
    assert!(err.contains("build.entry"));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn template_does_not_overwrite_existing_files() {
    let root = temp_dir("no_overwrite");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/main.nexa"), "// user work\n").unwrap();
    let err = ProjectTemplate::create_project(&root, "app").unwrap_err();
    assert!(err.contains("Refusing to overwrite"));
    assert_eq!(
        fs::read_to_string(root.join("src/main.nexa")).unwrap(),
        "// user work\n"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn transitive_path_dependencies_are_resolved() {
    let root = temp_dir("transitive");
    let app = root.join("app");
    let a = root.join("a");
    let b = root.join("b");
    ProjectTemplate::create_project(&app, "app").unwrap();
    ProjectTemplate::create_project(&a, "a").unwrap();
    ProjectTemplate::create_project(&b, "b").unwrap();

    let (mut ma, pa) = Manifest::load_from_dir(&a).unwrap();
    ma.dependencies.insert(
        "b".to_string(),
        nexa::project::manifest::DependencyConfig::Detailed {
            version: None,
            path: Some("../b".to_string()),
            git: None,
            subdir: None,
            rev: None,
            tag: None,
            branch: None,
        },
    );
    ma.save(&pa).unwrap();

    let (mut mapp, papp) = Manifest::load_from_dir(&app).unwrap();
    mapp.dependencies.insert(
        "a".to_string(),
        nexa::project::manifest::DependencyConfig::Detailed {
            version: None,
            path: Some("../a".to_string()),
            git: None,
            subdir: None,
            rev: None,
            tag: None,
            branch: None,
        },
    );
    mapp.save(&papp).unwrap();

    let resolved = nexa::project::dependency::DependencyManager::resolve_all(&mapp, &app).unwrap();
    let names: Vec<_> = resolved.iter().map(|d| d.name.as_str()).collect();
    assert!(names.contains(&"a"));
    assert!(names.contains(&"b"));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn legacy_project_files_get_rename_guidance_not_silent_support() {
    // nexa.toml only: load must stop with the rename instruction.
    let root = temp_dir("legacy_manifest");
    ProjectTemplate::create_project(&root, "legacy").unwrap();
    fs::rename(root.join("ilico.toml"), root.join("nexa.toml")).unwrap();
    let err = Manifest::load_from_dir(&root).unwrap_err();
    assert!(err.contains("Rename 'nexa.toml' to 'ilico.toml'"), "{}", err);
    // Renaming is the whole migration: the same project then loads.
    fs::rename(root.join("nexa.toml"), root.join("ilico.toml")).unwrap();
    Manifest::load_from_dir(&root).unwrap();
    let _ = fs::remove_dir_all(&root);

    // Both manifests: ambiguous, so an error naming the old file.
    let root = temp_dir("both_manifests");
    ProjectTemplate::create_project(&root, "both").unwrap();
    fs::copy(root.join("ilico.toml"), root.join("nexa.toml")).unwrap();
    let err = Manifest::load_from_dir(&root).unwrap_err();
    assert!(err.contains("both 'ilico.toml' and the old 'nexa.toml'"), "{}", err);
    let _ = fs::remove_dir_all(&root);

    // nexa.lock only: build stops with rename/delete guidance and
    // does not create ilico.lock behind the user's back.
    let root = temp_dir("legacy_lock");
    ProjectTemplate::create_project(&root, "legacylock").unwrap();
    fs::rename(root.join("ilico.lock"), root.join("nexa.lock")).unwrap();
    let err = NativeBuilder::build(&root, BuildMode::Debug).unwrap_err();
    assert!(err.contains("Rename 'nexa.lock' to 'ilico.lock'"), "{}", err);
    assert!(!root.join("ilico.lock").exists());
    fs::rename(root.join("nexa.lock"), root.join("ilico.lock")).unwrap();
    NativeBuilder::build(&root, BuildMode::Debug).unwrap();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn legacy_package_manifest_error_addresses_the_package_author() {
    let root = temp_dir("legacy_package");
    ProjectTemplate::create_project(&root, "oldpkg").unwrap();
    fs::rename(root.join("ilico.toml"), root.join("nexa.toml")).unwrap();
    let err = Manifest::load_package_from_dir(&root).unwrap_err();
    assert!(err.contains("still uses 'nexa.toml'"), "{}", err);
    assert!(err.contains("in the package repository"), "{}", err);
    let _ = fs::remove_dir_all(&root);
}
