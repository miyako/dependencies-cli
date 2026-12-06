use clap::{Parser, Subcommand};
use dependencies_cli::manifest::{find_environment, load_manifest, locate_project};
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

fn main() {
    let cli = Cli::parse();
    let project = match &cli.command {
        Some(Command::List {
            project,
            resolved: false,
        }) => project.as_ref().or(cli.project.as_ref()),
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
    let manifest = package.join("Project/Sources/dependencies.json");
    let mut declarations = load_manifest(&manifest).unwrap_or_else(|error| {
        eprintln!("{error}");
        std::process::exit(2);
    });
    let environment = find_environment(&package);
    let mut warnings = Vec::new();
    if let Some(path) = &environment {
        let entries = load_manifest(path).unwrap_or_else(|error| {
            eprintln!("{error}");
            std::process::exit(2);
        });
        for (name, entry) in entries {
            if let Some(declaration) = declarations.get_mut(&name) {
                *declaration = if entry.is_string() {
                    json!({"path": entry})
                } else {
                    entry
                };
            } else {
                warnings.push(format!(
                    "{name}: declared only in {}; 4D ignores it",
                    path.display()
                ));
            }
        }
    }

    let dependencies: Vec<Value> = declarations
        .into_iter()
        .map(|(name, declaration)| {
            json!({"name": name, "declaration": declaration, "primary": true, "status": "declared"})
        })
        .collect();
    let report = json!({
        "schemaVersion": 1,
        "complete": false,
        "command": "list",
        "package": package,
        "componentsDirectory": cli.components.unwrap_or_else(|| package.join("Components")),
        "runtime": {"name": cli.runtime.as_deref().unwrap_or("tool4d"), "version": cli.runtime_version},
        "offline": cli.offline,
        "updated": cli.update,
        "environment4d": environment,
        "resolved": Map::<String, Value>::new(),
        "dependencies": dependencies,
        "incomplete": [],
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
        eprintln!("Declarations only; graph resolution is not implemented.");
    }
}
