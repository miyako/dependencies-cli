use clap::{Parser, Subcommand};
use dependencies_cli::{
    cache::Cache,
    graph,
    installer::Installer,
    manifest::locate_project,
    operations::{eligible_pins, existing_override, install_graph, managed, target_name, Outcome},
    project::{declarations, ProjectSource},
    receipt::Receipt,
    resolver::runtime_anchor,
};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

#[derive(Parser)]
#[command(name = "dependencies-cli", version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    project: Option<PathBuf>,
    #[arg(long, global = true)]
    json: bool,
    #[arg(long, global = true)]
    offline: bool,
    #[arg(long, global = true)]
    update: bool,
    #[arg(long, global = true)]
    force: bool,
    #[arg(long, global = true)]
    runtime: Option<String>,
    #[arg(long, global = true)]
    runtime_version: Option<String>,
    #[arg(long, global = true)]
    runtime_path: Option<PathBuf>,
    #[arg(long, global = true)]
    github_token: Option<String>,
    #[arg(long, global = true)]
    gitlab_token: Option<String>,
    #[arg(long, visible_alias = "token-file", global = true)]
    github_token_file: Option<PathBuf>,
    #[arg(long, global = true)]
    gitlab_token_file: Option<PathBuf>,
    #[arg(long, global = true)]
    components: Option<PathBuf>,
    #[arg(long, global = true)]
    no_fail_on_incomplete: bool,
    #[arg(long, global = true)]
    dry_run: bool,
    #[arg(long, global = true)]
    no_lock: bool,
    #[arg(long, global = true)]
    experimental_components_layout: bool,
    #[arg(long, global = true)]
    report_file: Option<PathBuf>,
    #[arg(short, long, global = true, conflicts_with = "quiet")]
    verbose: bool,
    #[arg(short, long, global = true, conflicts_with = "verbose")]
    quiet: bool,
}

fn save_report(report: &Value, path: Option<&Path>) -> Result<(), String> {
    let Some(path) = path else { return Ok(()) };
    let mut data = serde_json::to_vec_pretty(report).map_err(|error| error.to_string())?;
    data.push(b'\n');
    dependencies_cli::write_atomic_file(path, &data).map_err(|error| error.to_string())
}

fn is_dry_run(cli: &Cli) -> bool {
    cli.dry_run
        || matches!(
            &cli.command,
            Some(Command::CleanCache { dry_run: true, .. })
        )
}

fn components_path(package: &Path, override_path: Option<&Path>) -> std::io::Result<PathBuf> {
    match override_path {
        None => Ok(package.join("Components")),
        Some(path) if path.is_absolute() => Ok(path.to_path_buf()),
        Some(path) => Ok(std::env::current_dir()?.join(path)),
    }
}

fn components_layout_validated(target_os: &str) -> bool {
    matches!(target_os, "macos" | "windows")
}

fn abort(cli: &Cli, status: i32, code: &str, message: impl std::fmt::Display) -> ! {
    let command = match &cli.command {
        Some(Command::Install { .. }) | None => {
            if cli.dry_run {
                "check"
            } else {
                "install"
            }
        }
        Some(Command::Check { .. }) => "check",
        Some(Command::List { .. }) => "list",
        Some(Command::Verify { .. }) => "verify",
        Some(Command::CleanCache { .. }) => "clean-cache",
    };
    let report = json!({
        "schemaVersion":1,"complete":false,"command":command,"package":null,
        "componentsDirectory":null,"runtime":null,"resolved":{},"dependencies":[],
        "incomplete":[],"warnings":[],"errors":[{"code":code,"message":message.to_string()}]
    });
    if !is_dry_run(cli) {
        persist_report(cli, &report);
    }
    if cli.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).expect("serialise error report")
        );
    } else {
        eprintln!("{message}");
    }
    std::process::exit(status);
}

fn persist_report(cli: &Cli, report: &Value) {
    if let Err(error) = save_report(report, cli.report_file.as_deref()) {
        if cli.json {
            println!(
                "{}",
                json!({"schemaVersion":1,"complete":false,"command":report["command"],
                "errors":[{"code":"report_write_failed","message":error}]})
            );
        } else {
            eprintln!("report: {error}");
        }
        std::process::exit(1);
    }
}

#[derive(Subcommand)]
enum Command {
    Install {
        project: Option<PathBuf>,
    },
    Check {
        project: Option<PathBuf>,
    },
    List {
        project: Option<PathBuf>,
        #[arg(long)]
        resolved: bool,
    },
    Verify {
        project: Option<PathBuf>,
    },
    CleanCache {
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        yes: bool,
    },
}

fn cache_directory() -> Result<PathBuf, &'static str> {
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .map(|home| home.join("Library/Caches/dependencies-cli"))
            .ok_or("HOME is not set")
    }
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .map(|cache| cache.join("dependencies-cli"))
            .ok_or("LOCALAPPDATA is not set")
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        if let Some(cache) = std::env::var_os("XDG_CACHE_HOME") {
            let cache = PathBuf::from(cache);
            if cache.is_absolute() {
                return Ok(cache.join("dependencies-cli"));
            }
        }
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .map(|home| home.join(".cache/dependencies-cli"))
            .ok_or("HOME is not set")
    }
}

fn select_token(
    explicit: Option<String>,
    file: Option<&Path>,
    environment: Option<String>,
) -> Result<Option<String>, String> {
    if let Some(token) = explicit {
        return Ok((!token.is_empty()).then_some(token));
    }
    if let Some(path) = file {
        let metadata =
            std::fs::metadata(path).map_err(|error| format!("cannot read token file: {error}"))?;
        if !metadata.is_file() || metadata.len() > 1024 * 1024 {
            return Err("token file must be a regular file no larger than 1 MiB".into());
        }
        let bytes =
            std::fs::read(path).map_err(|error| format!("cannot read token file: {error}"))?;
        if bytes.len() > 1024 * 1024 {
            return Err("token file exceeds size limit".into());
        }
        let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
        let value: Value = serde_json::from_slice(bytes)
            .map_err(|_| "token file is not valid JSON".to_string())?;
        let object = value
            .as_object()
            .ok_or("token file must be a JSON object")?;
        return match object.get("token") {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(token)) if token.is_empty() => Ok(None),
            Some(Value::String(token)) => Ok(Some(token.clone())),
            Some(_) => Err("token file's token field must be a string".into()),
        };
    }
    Ok(environment.filter(|token| !token.is_empty()))
}

fn detect_runtime_version(path: &Path) -> Result<String, String> {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    let mut child = Command::new(path)
        .arg("--version")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("cannot query runtime --version: {error}"))?;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            Ok(None) => {
                child
                    .kill()
                    .map_err(|error| format!("cannot stop timed-out runtime: {error}"))?;
                child
                    .wait()
                    .map_err(|error| format!("cannot reap timed-out runtime: {error}"))?;
                return Err("runtime --version timed out".into());
            }
            Err(error) => {
                let kill_error = child.kill().err();
                let wait_error = child.wait().err();
                return Err(format!("cannot wait for runtime --version: {error}; cleanup: {kill_error:?} {wait_error:?}"));
            }
        }
    }
    let output = child
        .wait_with_output()
        .map_err(|error| format!("cannot read runtime version: {error}"))?;
    let text = format!(
        "{} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let regex = regex::Regex::new(r"\b(\d+(?:\s*R\d+)?(?:\.\d+)?)\s+build\b").expect("valid regex");
    let version = regex
        .captures(&text)
        .and_then(|capture| capture.get(1))
        .ok_or("cannot parse runtime version output")?;
    Ok(version.as_str().replace(' ', ""))
}

fn main() {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error)
            if matches!(
                error.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) =>
        {
            error.exit()
        }
        Err(error) => {
            if std::env::args_os().any(|argument| argument == "--json") {
                println!(
                    "{}",
                    json!({"schemaVersion":1,"complete":false,"command":null,"errors":[{"code":"invalid_arguments","message":"invalid command-line arguments"}]})
                );
                std::process::exit(2);
            }
            error.exit()
        }
    };
    if is_dry_run(&cli) && cli.report_file.is_some() {
        abort(
            &cli,
            2,
            "invalid_arguments",
            "--dry-run cannot write --report-file",
        );
    }
    if let Some(Command::CleanCache { dry_run, yes }) = &cli.command {
        let root = cache_directory()
            .unwrap_or_else(|error| abort(&cli, 2, "invalid_configuration", error));
        let report = match std::fs::symlink_metadata(&root) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                json!({"schemaVersion":1,"command":"clean-cache","removed":[],"dryRun":dry_run})
            }
            Err(error) => abort(&cli, 1, "filesystem_error", format!("cache: {error}")),
            Ok(_) => Cache::open_existing(&root)
                .and_then(|cache| cache.clean(*dry_run, *yes))
                .unwrap_or_else(|error| abort(&cli, 2, "cache_invalid", format!("cache: {error}"))),
        };
        persist_report(&cli, &report);
        if cli.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&report).expect("serialise report")
            );
        } else if !cli.quiet {
            println!(
                "{} archive(s) {}",
                report["removed"].as_array().map_or(0, Vec::len),
                if *dry_run {
                    "would be removed"
                } else {
                    "removed"
                }
            );
        }
        return;
    }
    if let Some(Command::Verify { project }) = &cli.command {
        let project = project
            .as_ref()
            .or(cli.project.as_ref())
            .unwrap_or_else(|| {
                abort(
                    &cli,
                    2,
                    "project_not_found",
                    "a project directory or .4DProject file is required",
                )
            });
        let package = locate_project(project)
            .unwrap_or_else(|error| abort(&cli, 2, "project_not_found", error));
        let components = components_path(&package, cli.components.as_deref())
            .unwrap_or_else(|error| abort(&cli, 1, "filesystem_error", error));
        let failures =
            if std::fs::symlink_metadata(components.join(".dependencies-cli.transaction.json"))
                .is_ok()
            {
                vec!["an interrupted installation transaction must be recovered first".into()]
            } else if !std::fs::symlink_metadata(&components)
                .is_ok_and(|metadata| metadata.file_type().is_dir())
            {
                vec!["Components directory is missing or is a symlink".into()]
            } else {
                match Receipt::load(&components.join(".dependencies-cli.json")) {
                    Ok(receipt) => receipt.verify(&components),
                    Err(error) => vec![format!("receipt: {error}")],
                }
            };
        let complete = failures.is_empty();
        let report = json!({"schemaVersion":1,"complete":complete,"command":"verify","package":package,
            "componentsDirectory":components,"verificationFailures":failures});
        persist_report(&cli, &report);
        if cli.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&report).expect("serialise report")
            );
        } else if complete && !cli.quiet {
            println!("Managed components verified.");
        } else {
            for failure in report["verificationFailures"].as_array().expect("failures") {
                eprintln!("{}", failure.as_str().unwrap_or("verification failed"));
            }
        }
        if !complete {
            std::process::exit(4);
        }
        return;
    }
    let (project, resolve_graph, command, installing) = match &cli.command {
        Some(Command::List { project, resolved }) => (
            project.as_ref().or(cli.project.as_ref()),
            *resolved,
            "list",
            false,
        ),

        Some(Command::Check { project }) => (
            project.as_ref().or(cli.project.as_ref()),
            true,
            "check",
            false,
        ),
        Some(Command::Install { project }) => (
            project.as_ref().or(cli.project.as_ref()),
            true,
            if cli.dry_run { "check" } else { "install" },
            !cli.dry_run,
        ),
        None => (
            cli.project.as_ref(),
            true,
            if cli.dry_run { "check" } else { "install" },
            !cli.dry_run,
        ),
        _ => unreachable!(),
    };
    let Some(project) = project else {
        abort(
            &cli,
            2,
            "project_not_found",
            "a project directory or .4DProject file is required",
        );
    };
    let package =
        locate_project(project).unwrap_or_else(|error| abort(&cli, 2, "project_not_found", error));
    let runtime = match cli
        .runtime
        .as_deref()
        .unwrap_or("tool4d")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "tool4d" => "tool4d",
        "4d" => "4D",
        "4d server" => "4D Server",
        _ => abort(
            &cli,
            2,
            "invalid_arguments",
            "runtime must be tool4d, 4D or 4D Server",
        ),
    };
    if std::env::var("GITHUB_ACTIONS").as_deref() == Ok("true")
        && std::env::var("RUNNER_ENVIRONMENT").as_deref() == Ok("github-hosted")
        && runtime != "tool4d"
    {
        abort(
            &cli,
            2,
            "runner_policy",
            "4D and 4D Server are only allowed on self-hosted runners",
        );
    }
    let runtime_version = match (&cli.runtime_version, &cli.runtime_path) {
        (Some(version), _) => Some(version.clone()),
        (None, Some(path)) => Some(
            detect_runtime_version(path)
                .unwrap_or_else(|error| abort(&cli, 2, "runtime_version_invalid", error)),
        ),
        (None, None) => None,
    };
    if installing
        && !components_layout_validated(std::env::consts::OS)
        && !cli.experimental_components_layout
    {
        abort(
            &cli,
            2,
            "platform_not_validated",
            format!(
                "Components installation layout is not yet validated on {}; pass --experimental-components-layout only for testing.",
                std::env::consts::OS
            ),
        );
    }
    let components = components_path(&package, cli.components.as_deref())
        .unwrap_or_else(|error| abort(&cli, 1, "filesystem_error", error));
    match std::fs::symlink_metadata(&components) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => abort(&cli, 1, "filesystem_error", format!("Components: {error}")),
        Ok(metadata) if !metadata.file_type().is_dir() => {
            abort(
                &cli,
                2,
                "unsafe_path",
                "Components must be a directory, not a symlink",
            );
        }
        Ok(_) => {}
    }
    if std::fs::symlink_metadata(components.join(".dependencies-cli.transaction.json")).is_ok() {
        if installing {
            Installer::new(&components)
                .and_then(|installer| installer.recover())
                .unwrap_or_else(|error| {
                    abort(
                        &cli,
                        1,
                        "transaction_recovery_failed",
                        format!("installation recovery: {error}"),
                    )
                });
        } else {
            abort(
                &cli,
                1,
                "transaction_recovery_required",
                "an interrupted installation transaction must be recovered before checking",
            );
        }
    }
    let declarations =
        declarations(&package).unwrap_or_else(|error| abort(&cli, 2, "manifest_invalid", error));
    let mut warnings = declarations.warnings.clone();
    let mut resolved = Map::<String, Value>::new();
    let mut incomplete = Vec::new();
    let mut fatal = false;
    let dependencies: Vec<Value> = if resolve_graph {
        if cli.verbose {
            eprintln!("Resolving dependency metadata.");
        }
        let anchor = runtime_version
            .as_deref()
            .map(runtime_anchor)
            .transpose()
            .unwrap_or_else(|error| abort(&cli, 2, "runtime_version_invalid", error));
        let github_token = select_token(
            cli.github_token.clone(),
            cli.github_token_file.as_deref(),
            std::env::var("DEPENDENCIES_GITHUB_TOKEN").ok(),
        )
        .unwrap_or_else(|error| abort(&cli, 2, "token_file_invalid", format!("GitHub {error}")));
        let gitlab_token = select_token(
            cli.gitlab_token.clone(),
            cli.gitlab_token_file.as_deref(),
            std::env::var("DEPENDENCIES_GITLAB_TOKEN").ok(),
        )
        .unwrap_or_else(|error| abort(&cli, 2, "token_file_invalid", format!("GitLab {error}")));
        let mut source = ProjectSource::new(
            package.clone(),
            &declarations,
            runtime_version.clone(),
            github_token,
            gitlab_token,
            cli.offline,
        );
        let receipt_path = components.join(".dependencies-cli.json");
        let known_receipt = match std::fs::symlink_metadata(&receipt_path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => abort(&cli, 1, "filesystem_error", format!("receipt: {error}")),
            Ok(_) => Some(Receipt::load(&receipt_path).unwrap_or_else(|error| {
                abort(&cli, 2, "receipt_invalid", format!("receipt: {error}"))
            })),
        };
        if !cli.update {
            if let Some(receipt) = &known_receipt {
                let existing_cache = match cache_directory() {
                    Err(error) => {
                        warnings.push(format!("cache unavailable: {error}"));
                        None
                    }
                    Ok(path) => match std::fs::symlink_metadata(&path) {
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                        Err(error) => abort(&cli, 1, "filesystem_error", format!("cache: {error}")),
                        Ok(_) => Some(Cache::open_existing(&path).unwrap_or_else(|error| {
                            abort(&cli, 2, "cache_invalid", format!("cache: {error}"))
                        })),
                    },
                };
                let (pins, pin_warnings) =
                    eligible_pins(receipt, &components, existing_cache.as_ref(), cli.offline)
                        .unwrap_or_else(|error| {
                            abort(&cli, 2, error.code, format!("receipt: {error}"))
                        });
                warnings.extend(pin_warnings);
                source.set_pins(pins);
            }
        }
        let graph = graph::resolve(
            &mut source,
            &declarations.entries,
            anchor.as_ref().map(|anchor| anchor.0.as_str()),
        )
        .unwrap_or_else(|error| abort(&cli, 1, "graph_nonconvergent", error));
        warnings.extend(graph.warnings.clone());
        warnings.extend(source.warnings.clone());
        fatal = graph
            .entries
            .iter()
            .any(|entry| entry.error.as_ref().is_some_and(|error| error.fatal));
        if installing && !components_layout_validated(std::env::consts::OS) {
            warnings.push(
                "Components layout has not been validated with tool4d on this platform".into(),
            );
        }
        let outcomes = if installing
            && !fatal
            && graph.entries.iter().any(|entry| {
                entry.error.is_none()
                    && !entry.disabled
                    && source
                        .details
                        .get(&entry.name)
                        .is_some_and(|detail| detail.provider != "local")
            }) {
            let cache_root = cache_directory()
                .unwrap_or_else(|error| abort(&cli, 2, "invalid_configuration", error));
            let cache = Cache::open(&cache_root)
                .unwrap_or_else(|error| abort(&cli, 1, "cache_invalid", format!("cache: {error}")));
            install_graph(
                &graph,
                &source.details,
                &source,
                &components,
                &cache,
                &json!({"name":runtime,"version":runtime_version}),
                cli.force,
                cli.no_lock,
            )
        } else {
            std::collections::HashMap::new()
        };
        graph.entries.into_iter().map(|entry| {
            let detail = source.details.get(&entry.name);
            let provider = detail.map(|detail| detail.provider.as_str());
            let repository = detail.and_then(|detail| detail.repository.as_deref());
            let mut errors = Vec::new();
            if let Some(error) = &entry.error {
                errors.push(json!({"code":error.code,"message":error.message}));
                incomplete.push(json!({"name":entry.name,"reason":error.message,"declaration":entry.declaration}));
            }
            if let Some(conflict) = &entry.conflict {
                errors.push(json!({"code":"dependency_conflict","message":conflict}));
            }
            if entry.disabled {
                let reason = "not loaded by 4D because a secondary dependency has conflicting declarations";
                errors.push(json!({"code":"dependency_conflict","errCode":21,"message":reason}));
                incomplete.push(json!({"name":entry.name,"reason":reason,"declaration":entry.declaration}));
            }
            if entry.error.is_none() && !entry.disabled {
                if let Some(tag) = &entry.node.tag { resolved.insert(entry.name.clone(), json!(tag)); }
            }
            let mut path = detail.and_then(|detail| detail.path.clone());
            let mut archive_sha = None;
            let mut install_status = None;
            let mut overloaded_by = None;
            if !installing && provider.is_some_and(|provider| provider != "local") {
                let check_override = target_name(&entry.name).and_then(|target| {
                    let path = existing_override(&components, &entry.name, &target)?;
                    if let Some(path) = path {
                        if !managed(known_receipt.as_ref(), &entry, &path, &target)? {
                            return Ok(Some(path));
                        }
                    }
                    Ok(None)
                });
                match check_override {
                    Ok(Some(existing)) => {
                        let existing = existing.display().to_string();
                        errors.push(json!({"code":"overloaded","errCode":19,"message":format!("A component with the same name is already loaded from {existing}")}));
                        overloaded_by = Some(existing);
                    }
                    Err(error) => {
                        fatal |= error.fatal;
                        errors.push(json!({"code":"component_validation_failed","message":error.message}));
                        incomplete.push(json!({"name":entry.name,"reason":error.message,"declaration":entry.declaration}));
                        install_status = Some("incomplete");
                    }
                    _ => {}
                }
            }
            match outcomes.get(&entry.name) {
                Some(Outcome::Installed { path: installed, archive_sha256, cache_warning }) => {
                    path = Some(installed.display().to_string());
                    archive_sha = Some(archive_sha256.as_str());
                    if let Some(warning) = cache_warning { warnings.push(warning.clone()); }
                    install_status = Some("installed");
                }
                Some(Outcome::Reused { path: existing }) => {
                    path = Some(existing.display().to_string());
                    install_status = Some("already_installed");
                }
                Some(Outcome::Unmanaged { path: existing }) => {
                    let existing = existing.display().to_string();
                    errors.push(json!({"code":"overloaded","errCode":19,"message":format!("A component with the same name is already loaded from {existing}")}));
                    warnings.push(format!("{}: unmanaged component at {existing} was preserved", entry.name));
                    path = Some(existing.clone());
                    overloaded_by = Some(existing);
                    install_status = Some("unmanaged");
                }
                Some(Outcome::Failed { code, reason, fatal: failure_is_fatal }) => {
                    fatal |= *failure_is_fatal;
                    errors.push(json!({"code":code,"message":reason}));
                    incomplete.push(json!({"name":entry.name,"reason":reason,"declaration":entry.declaration}));
                    install_status = Some("incomplete");
                }
                None => {}
            }
            let status = if let Some(status) = install_status { status }
                else if entry.error.is_some() || entry.disabled { "incomplete" }
                else if entry.conflict.is_some() { "conflict" }
                else if overloaded_by.is_some() { "overloaded" }
                else if provider == Some("local") { "local" } else { "resolved" };
            json!({"name":entry.name,"provider":provider,"repository":repository,
                "path":path,"overloadedBy":overloaded_by,"archiveSha256":archive_sha,"pinned":detail.is_some_and(|detail| detail.pinned),
                "resolvedTag":entry.node.tag,"declaration":entry.declaration,
                "primary":entry.primary,"status":status,"errors":errors})
        }).collect()
    } else {
        declarations.entries.iter().map(|(name, declaration)| {
            json!({"name": name, "declaration": declaration, "primary": true, "status": "declared"})
        }).collect()
    };
    let complete = resolve_graph && incomplete.is_empty();
    let report = json!({
        "schemaVersion": 1,
        "complete": complete,
        "command": command,
        "package": package,
        "componentsDirectory": components,
        "runtime": {"name": runtime, "version": runtime_version},
        "offline": cli.offline,
        "updated": cli.update,
        "environment4d": declarations.environment,
        "resolved": resolved,
        "dependencies": dependencies,
        "incomplete": incomplete,
        "warnings": warnings,
    });
    persist_report(&cli, &report);
    if cli.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).expect("serialise report")
        );
    } else {
        if !cli.quiet {
            for dependency in report["dependencies"]
                .as_array()
                .expect("dependencies array")
            {
                println!(
                    "{}: {}",
                    dependency["name"].as_str().unwrap_or(""),
                    dependency["declaration"]
                );
            }
        }
        for warning in report["warnings"].as_array().expect("warnings array") {
            eprintln!("warning: {}", warning.as_str().unwrap_or(""));
        }
        if !resolve_graph && !cli.quiet {
            eprintln!("Declarations only; use list --resolved to resolve the graph.");
        }
        for error in report["incomplete"].as_array().expect("incomplete array") {
            eprintln!(
                "{}: {}",
                error["name"].as_str().unwrap_or(""),
                error["reason"].as_str().unwrap_or("")
            );
        }
    }
    if fatal {
        std::process::exit(2);
    }
    if resolve_graph && !complete && !cli.no_fail_on_incomplete {
        std::process::exit(3);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn components_layout_is_validated_only_for_smoke_tested_platforms() {
        assert!(components_layout_validated("macos"));
        assert!(components_layout_validated("windows"));
        assert!(!components_layout_validated("linux"));
        assert!(!components_layout_validated("freebsd"));
    }

    #[test]
    fn token_precedence_is_cli_then_explicit_file_then_environment() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("token.json");
        std::fs::write(&path, "\u{feff}{\"token\":\"file-token\"}").unwrap();
        assert_eq!(
            select_token(
                Some("cli-token".into()),
                Some(&path),
                Some("env-token".into())
            )
            .unwrap()
            .as_deref(),
            Some("cli-token")
        );
        assert_eq!(
            select_token(None, Some(&path), Some("env-token".into()))
                .unwrap()
                .as_deref(),
            Some("file-token")
        );
        assert_eq!(
            select_token(None, None, Some("env-token".into()))
                .unwrap()
                .as_deref(),
            Some("env-token")
        );
        std::fs::write(&path, r#"{}"#).unwrap();
        assert_eq!(
            select_token(None, Some(&path), Some("env-token".into())).unwrap(),
            None
        );
    }

    #[test]
    fn malformed_token_file_is_not_printed_or_replaced_by_environment() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("token.json");
        std::fs::write(&path, "secret-invalid-json").unwrap();
        let error = select_token(None, Some(&path), Some("env-token".into())).unwrap_err();
        assert!(!error.contains("secret-invalid-json"));
        assert!(select_token(Some("explicit".into()), Some(&path), None).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn detects_version_from_runtime_output() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("runtime");
        std::fs::write(&path, "#!/bin/sh\nprintf '21R5.1 build 1234\\n'\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(detect_runtime_version(&path).unwrap(), "21R5.1");
    }
}
