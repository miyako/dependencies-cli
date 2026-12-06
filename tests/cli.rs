use std::fs;
use std::process::Command;

fn project() -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    fs::create_dir_all(temp.path().join("Project/Sources")).unwrap();
    fs::write(temp.path().join("Project/Test.4DProject"), "{}").unwrap();
    fs::write(
        temp.path().join("Project/Sources/dependencies.json"),
        r#"{"dependencies":{"manual":{"github":"owner/repo","tag":"v1"}}}"#,
    )
    .unwrap();
    temp
}

#[test]
fn incomplete_operations_fail_without_changing_components() {
    let project = project();
    let component = project.path().join("Components/manual.4dbase");
    fs::create_dir_all(&component).unwrap();
    fs::write(component.join("data"), b"user data").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_dependencies-cli"))
        .args(["install", "--force"])
        .arg(project.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("not implemented"));
    assert_eq!(fs::read(component.join("data")).unwrap(), b"user data");
    assert!(!project
        .path()
        .join("Components/.dependencies-cli.json")
        .exists());
}

#[test]
fn verify_reads_receipt_without_network_and_detects_changes() {
    use dependencies_cli::receipt::{tree_sha256, Receipt, ReceiptComponent};
    use std::collections::BTreeMap;
    let project = project();
    let components = project.path().join("Components");
    let component = components.join("manual.4dbase");
    fs::create_dir_all(&component).unwrap();
    fs::write(component.join("data"), b"original").unwrap();
    let mut entries = BTreeMap::new();
    entries.insert(
        "manual".into(),
        ReceiptComponent {
            provider: "github".into(),
            repository: "o/r".into(),
            host: None,
            tag: "v1".into(),
            declaration: None,
            archiveSha256: "a".repeat(64),
            archiveSize: 1,
            installedPath: "manual.4dbase".into(),
            installedTreeSha256: tree_sha256(&component).unwrap(),
            primary: true,
            installedBy: "dependencies-cli".into(),
        },
    );
    let receipt = Receipt {
        schemaVersion: 1,
        toolVersion: "0.1.0".into(),
        package: serde_json::json!({}),
        runtime: serde_json::json!({}),
        components: entries,
    };
    Receipt::write_atomic(&components.join(".dependencies-cli.json"), &receipt).unwrap();
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_dependencies-cli"))
            .args(["verify", "--json"])
            .arg(project.path())
            .output()
            .unwrap()
    };
    let output = run();
    assert!(output.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()["complete"],
        true
    );
    fs::write(component.join("data"), b"modified").unwrap();
    let output = run();
    assert_eq!(output.status.code(), Some(4));
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()["complete"],
        false
    );
}

#[test]
fn clean_cache_only_removes_owned_archive_files() {
    let temp = tempfile::tempdir().unwrap();
    #[cfg(target_os = "macos")]
    let root = temp.path().join("Library/Caches/dependencies-cli");
    #[cfg(target_os = "windows")]
    let root = temp.path().join("dependencies-cli");
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let root = temp.path().join(".cache/dependencies-cli");
    let cache = dependencies_cli::cache::Cache::open(&root).unwrap();
    let digest = cache.store(b"archive").unwrap();
    let project_components = temp.path().join("project/Components");
    fs::create_dir_all(&project_components).unwrap();
    fs::write(project_components.join("manual"), b"keep").unwrap();
    let run = |arguments: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_dependencies-cli"));
        command.args(arguments).env("HOME", temp.path());
        #[cfg(target_os = "windows")]
        command.env("LOCALAPPDATA", temp.path());
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        command.env_remove("XDG_CACHE_HOME");
        command.output().unwrap()
    };
    assert!(run(&["clean-cache", "--dry-run", "--json"])
        .status
        .success());
    assert!(cache.read(&digest).is_ok());
    assert!(!run(&["clean-cache"]).status.success());
    assert!(run(&["clean-cache", "--yes", "--json"]).status.success());
    assert!(cache.read(&digest).is_err());
    assert_eq!(
        fs::read(project_components.join("manual")).unwrap(),
        b"keep"
    );
}

#[test]
fn offline_check_reports_missing_metadata_without_changes() {
    let project = project();
    for args in [
        vec!["check", "--offline", "--json"],
        vec!["list", "--resolved", "--offline", "--json"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_dependencies-cli"))
            .args(args)
            .arg(project.path())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(3));
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["complete"], false);
        assert_eq!(report["incomplete"][0]["name"], "manual");
        assert!(report["incomplete"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("offline"));
        assert!(!project.path().join("Components").exists());
    }
}

#[test]
fn list_applies_nearest_environment_without_claiming_resolution() {
    let project = project();
    fs::write(
        project.path().join("environment4d.json"),
        r#"{"dependencies":{"manual":"../local.4dbase","ignored":{"github":"x/y"}}}"#,
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_dependencies-cli"))
        .args(["list", "--json"])
        .arg(project.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["complete"], false);
    assert_eq!(
        report["dependencies"][0]["declaration"]["path"],
        "../local.4dbase"
    );
    assert_eq!(report["dependencies"].as_array().unwrap().len(), 1);
    assert_eq!(report["warnings"].as_array().unwrap().len(), 1);
}

#[test]
fn list_rejects_malformed_environment() {
    let project = project();
    fs::write(project.path().join("environment4d.json"), b"{").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_dependencies-cli"))
        .args(["list", "--json"])
        .arg(project.path())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(!project.path().join("Components").exists());
}

#[test]
fn offline_check_supports_local_components_and_no_fail_override() {
    let project = project();
    fs::write(project.path().join("Project/Sources/dependencies.json"),
        r#"{"dependencies":{"local":{"path":"missing.4dbase"},"remote":{"github":"o/r","tag":"v1"}}}"#).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_dependencies-cli"))
        .args(["check", "--offline", "--json", "--no-fail-on-incomplete"])
        .arg(project.path())
        .output()
        .unwrap();
    assert!(output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["complete"], false);
    assert_eq!(report["incomplete"].as_array().unwrap().len(), 1);
    assert_eq!(report["incomplete"][0]["name"], "remote");
    assert!(report["warnings"][0]
        .as_str()
        .unwrap()
        .contains("local component not found"));
    assert!(!project.path().join("Components").exists());
}
