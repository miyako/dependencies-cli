use clap::{Parser, Subcommand};
use dependencies_cli::{
    cache::Cache,
    graph,
    manifest::locate_project,
    project::{declarations, ProjectSource},
    receipt::Receipt,
    resolver::runtime_anchor,
};
use serde_json::{json, Map, Value};
use std::path::PathBuf;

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
    github_token: Option<String>,
    #[arg(long, global = true)]
    gitlab_token: Option<String>,
    #[arg(long, global = true)]
    components: Option<PathBuf>,
    #[arg(long, global = true)]
    no_fail_on_incomplete: bool,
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

fn main() {
    let cli = Cli::parse();
    if let Some(Command::CleanCache { dry_run, yes }) = &cli.command {
        let root = cache_directory().unwrap_or_else(|error| {
            eprintln!("{error}");
            std::process::exit(2);
        });
        let report = match std::fs::symlink_metadata(&root) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                json!({"schemaVersion":1,"command":"clean-cache","removed":[],"dryRun":dry_run})
            }
            Err(error) => {
                eprintln!("cache: {error}");
                std::process::exit(1);
            }
            Ok(_) => Cache::open_existing(&root)
                .and_then(|cache| cache.clean(*dry_run, *yes))
                .unwrap_or_else(|error| {
                    eprintln!("cache: {error}");
                    std::process::exit(2);
                }),
        };
        if cli.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&report).expect("serialise report")
            );
        } else {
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
                eprintln!("a project directory or .4DProject file is required");
                std::process::exit(2);
            });
        let package = locate_project(project).unwrap_or_else(|error| {
            eprintln!("{error}");
            std::process::exit(2);
        });
        let components = cli
            .components
            .clone()
            .unwrap_or_else(|| package.join("Components"));
        let failures = if !std::fs::symlink_metadata(&components)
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
        if cli.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&report).expect("serialise report")
            );
        } else if complete {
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
    let (project, resolve_graph, command) = match &cli.command {
        Some(Command::List { project, resolved }) => {
            (project.as_ref().or(cli.project.as_ref()), *resolved, "list")
        }

        Some(Command::Check { project }) => {
            (project.as_ref().or(cli.project.as_ref()), true, "check")
        }
        _ => {
            eprintln!("This operation is not implemented safely yet; no changes were made.");
            std::process::exit(1);
        }
    };
    let Some(project) = project else {
        eprintln!("a project directory or .4DProject file is required");
        std::process::exit(2);
    };
    let package = locate_project(project).unwrap_or_else(|error| {
        eprintln!("{error}");
        std::process::exit(2);
    });
    let declarations = declarations(&package).unwrap_or_else(|error| {
        eprintln!("{error}");
        std::process::exit(2);
    });
    let mut warnings = declarations.warnings.clone();
    let mut resolved = Map::<String, Value>::new();
    let mut incomplete = Vec::new();
    let dependencies: Vec<Value> = if resolve_graph {
        let anchor = cli
            .runtime_version
            .as_deref()
            .map(runtime_anchor)
            .transpose()
            .unwrap_or_else(|error| {
                eprintln!("{error}");
                std::process::exit(2);
            });
        let github_token = cli
            .github_token
            .or_else(|| std::env::var("DEPENDENCIES_GITHUB_TOKEN").ok());
        let gitlab_token = cli
            .gitlab_token
            .or_else(|| std::env::var("DEPENDENCIES_GITLAB_TOKEN").ok());
        let mut source = ProjectSource::new(
            package.clone(),
            &declarations,
            cli.runtime_version.clone(),
            github_token,
            gitlab_token,
            cli.offline,
        );
        let graph = graph::resolve(
            &mut source,
            &declarations.entries,
            anchor.as_ref().map(|anchor| anchor.0.as_str()),
        )
        .unwrap_or_else(|error| {
            eprintln!("{error}");
            std::process::exit(1);
        });
        warnings.extend(graph.warnings);
        warnings.extend(source.warnings);
        graph.entries.into_iter().map(|entry| {
            let detail = source.details.get(&entry.name);
            let provider = detail.map(|detail| detail.provider.as_str());
            let repository = detail.and_then(|detail| detail.repository.as_deref());
            let mut errors = Vec::new();
            if let Some(error) = &entry.error {
                errors.push(json!({"code":"resolution_failed","message":error}));
                incomplete.push(json!({"name":entry.name,"reason":error,"declaration":entry.declaration}));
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
            let status = if entry.error.is_some() || entry.disabled { "incomplete" }
                else if entry.conflict.is_some() { "conflict" }
                else if provider == Some("local") { "local" } else { "resolved" };
            json!({"name":entry.name,"provider":provider,"repository":repository,
                "path":detail.and_then(|detail| detail.path.as_deref()),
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
        "componentsDirectory": cli.components.unwrap_or_else(|| package.join("Components")),
        "runtime": {"name": cli.runtime.as_deref().unwrap_or("tool4d"), "version": cli.runtime_version},
        "offline": cli.offline,
        "updated": cli.update,
        "environment4d": declarations.environment,
        "resolved": resolved,
        "dependencies": dependencies,
        "incomplete": incomplete,
        "warnings": warnings,
    });
    if cli.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).expect("serialise report")
        );
    } else {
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
        for warning in report["warnings"].as_array().expect("warnings array") {
            eprintln!("warning: {}", warning.as_str().unwrap_or(""));
        }
        if !resolve_graph {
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
    if resolve_graph && !complete && !cli.no_fail_on_incomplete {
        std::process::exit(3);
    }
}
