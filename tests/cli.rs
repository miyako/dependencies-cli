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
    for args in [
        vec!["install", "--force"],
        vec!["check", "--offline"],
        vec!["list", "--resolved"],
        vec!["verify"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_dependencies-cli"))
            .args(args)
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
