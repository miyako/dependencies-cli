use crate::graph::{GraphError, GraphSource, Node};
use crate::manifest::{find_environment, load_manifest};
use crate::provider::{
    github_asset, gitlab_asset, gitlab_compatibility, select_tag, GitHubProvider,
    GitLabCompatibility, GitLabProvider, Provider, ProviderError,
};
use crate::receipt::ReceiptComponent;
use crate::resolver::{classify_for_provider, runtime_anchor, DeclarationKind};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub struct Declarations {
    pub entries: Map<String, Value>,
    pub environment: Option<PathBuf>,
    pub environment_names: Vec<String>,
    pub warnings: Vec<String>,
}

fn provider_error(error: ProviderError) -> GraphError {
    let code = match &error {
        ProviderError::Http(_) => "http_error",
        ProviderError::NotFound => "repository_not_found",
        ProviderError::Auth(_) => "authentication_failed",
        ProviderError::RateLimit(_) => "rate_limit",
        ProviderError::Network(message) if message.starts_with("offline:") => "offline_cache_miss",
        ProviderError::Network(_) => "transport_error",
        ProviderError::ReleaseNotFound => "release_not_found",
        ProviderError::NoMatchingRelease => "no_matching_version",
        ProviderError::MissingAsset(_) => "missing_release_asset",
        ProviderError::InvalidManifest(_) => "nested_manifest_failure",
        ProviderError::Invalid(_) => "invalid_input",
    };
    let fatal = matches!(error, ProviderError::Invalid(_) | ProviderError::Auth(_));
    if fatal {
        GraphError::fatal(error.to_string()).with_code(code)
    } else {
        GraphError::incomplete(error.to_string()).with_code(code)
    }
}

enum PinValidation {
    Usable {
        release: Option<Value>,
        warning: Option<String>,
    },
    Changed,
}

fn validate_online_pin(
    provider: &dyn Provider,
    repository: &str,
    pin: &ReceiptComponent,
    gitlab: bool,
    offline: bool,
) -> Result<PinValidation, GraphError> {
    if offline {
        return Ok(PinValidation::Usable {
            release: None,
            warning: None,
        });
    }
    let release = match provider.release_by_tag(repository, &pin.tag) {
        Ok(release) => release,
        Err(error @ (ProviderError::Auth(_) | ProviderError::Invalid(_))) => {
            return Err(provider_error(error))
        }
        Err(error) => {
            return Ok(PinValidation::Usable {
                release: None,
                warning: Some(format!(
                    "{repository}@{}: release lookup failed ({error}); using verified receipt data",
                    pin.tag
                )),
            })
        }
    };
    let asset = match if gitlab {
        gitlab_asset(&release)
    } else {
        github_asset(repository, &release)
    } {
        Ok(asset) => asset,
        Err(error @ ProviderError::Invalid(_)) => return Err(provider_error(error)),
        Err(error) => {
            return Ok(PinValidation::Usable {
                release: None,
                warning: Some(format!(
                    "{repository}@{}: release lookup failed ({error}); using verified receipt data",
                    pin.tag
                )),
            })
        }
    };
    if let Some(size) = asset.get("size").filter(|size| !size.is_null()) {
        if size
            .as_u64()
            .ok_or_else(|| GraphError::fatal("invalid release asset size"))?
            != pin.archiveSize
        {
            return Ok(PinValidation::Changed);
        }
    }
    if let Some(digest) = asset
        .get("digest")
        .and_then(Value::as_str)
        .and_then(|value| value.strip_prefix("sha256:"))
    {
        if !digest.eq_ignore_ascii_case(&pin.archiveSha256) {
            return Ok(PinValidation::Changed);
        }
    }
    Ok(PinValidation::Usable {
        release: Some(release),
        warning: None,
    })
}

pub fn declarations(package: &Path) -> Result<Declarations, String> {
    let mut entries = load_manifest(&package.join("Project/Sources/dependencies.json"))
        .map_err(|error| error.to_string())?;
    let environment = find_environment(package);
    let mut warnings = Vec::new();
    let mut environment_names = Vec::new();
    if let Some(path) = &environment {
        let overrides = load_manifest(path).map_err(|error| error.to_string())?;
        for (name, value) in overrides {
            if let Some(entry) = entries.get_mut(&name) {
                *entry = if value.is_string() {
                    let mut object = Map::new();
                    object.insert("path".into(), value);
                    Value::Object(object)
                } else {
                    value
                };
                environment_names.push(name);
            } else {
                warnings.push(format!(
                    "{name}: declared only in {}; 4D ignores it",
                    path.display()
                ));
            }
        }
    }
    Ok(Declarations {
        entries,
        environment,
        environment_names,
        warnings,
    })
}

#[derive(Debug, Clone)]
pub struct Detail {
    pub provider: String,
    pub repository: Option<String>,
    pub host: Option<String>,
    pub path: Option<String>,
    pub release: Option<Value>,
    pub pinned: bool,
}

pub struct ProjectSource {
    package: PathBuf,
    environment_base: Option<PathBuf>,
    environment_names: Vec<String>,
    runtime_version: Option<String>,
    github: Box<dyn Provider>,
    gitlab: HashMap<String, Box<dyn Provider>>,
    gitlab_token: Option<String>,
    offline: bool,
    pins: HashMap<String, ReceiptComponent>,
    pub details: HashMap<String, Detail>,
    pub warnings: Vec<String>,
}

impl ProjectSource {
    pub fn new(
        package: PathBuf,
        declarations: &Declarations,
        runtime_version: Option<String>,
        github_token: Option<String>,
        gitlab_token: Option<String>,
        offline: bool,
    ) -> Self {
        Self {
            package,
            environment_base: declarations
                .environment
                .as_ref()
                .and_then(|path| path.parent())
                .map(Path::to_path_buf),
            environment_names: declarations.environment_names.clone(),
            runtime_version,
            github: Box::new(GitHubProvider::new(github_token, offline)),
            gitlab: HashMap::new(),
            gitlab_token,
            offline,
            pins: HashMap::new(),
            details: HashMap::new(),
            warnings: Vec::new(),
        }
    }

    pub fn set_pins(&mut self, pins: HashMap<String, ReceiptComponent>) {
        self.pins = pins;
    }

    pub fn pin(&self, name: &str) -> Option<&ReceiptComponent> {
        self.details.get(name).filter(|detail| detail.pinned)?;
        self.pins.get(name)
    }

    fn matching_pin(
        &self,
        name: &str,
        declaration: &Value,
        repository: &str,
        host: Option<&str>,
        gitlab: bool,
        selected_tag: Option<&str>,
    ) -> Option<ReceiptComponent> {
        let pin = self.pins.get(name)?;
        if pin.provider != if gitlab { "gitlab" } else { "github" }
            || pin.repository != repository
            || pin
                .host
                .as_deref()
                .unwrap_or("https://gitlab.com")
                .trim_end_matches('/')
                != host.unwrap_or("https://gitlab.com").trim_end_matches('/')
            || pin.declaration.as_ref() != Some(declaration)
            || selected_tag.is_some_and(|tag| tag != pin.tag)
        {
            return None;
        }
        if !self.declaration_allows(&pin.tag, declaration, gitlab)
            || !pin.dependencies.as_ref().is_some_and(Value::is_object)
        {
            return None;
        }
        Some(pin.clone())
    }

    fn declaration_allows(&self, tag: &str, declaration: &Value, gitlab: bool) -> bool {
        let Ok(kind) = classify_for_provider(declaration, gitlab) else {
            return false;
        };
        match kind {
            DeclarationKind::Tag(value) => value == tag,
            DeclarationKind::Range(constraints) => crate::resolver::satisfies(tag, &constraints),
            DeclarationKind::Anchor(value) if value == "runtime" => self
                .runtime_version
                .as_deref()
                .and_then(|version| runtime_anchor(version).ok())
                .is_some_and(|(anchor, _)| crate::resolver::anchor_allows(tag, &anchor)),
            DeclarationKind::Anchor(value) => crate::resolver::anchor_allows(tag, &value),
            DeclarationKind::Latest | DeclarationKind::Highest => true,
        }
    }

    pub fn download(&self, name: &str) -> Result<Vec<u8>, GraphError> {
        let detail = self
            .details
            .get(name)
            .ok_or("missing resolved component metadata")?;
        let repository = detail
            .repository
            .as_deref()
            .ok_or("missing repository identity")?;
        match detail.provider.as_str() {
            "github" => {
                let fetched;
                let release = if let Some(release) = detail.release.as_ref() {
                    release
                } else {
                    let tag = self.pin(name).ok_or("missing pinned release")?.tag.as_str();
                    fetched = self
                        .github
                        .release_by_tag(repository, tag)
                        .map_err(provider_error)?;
                    &fetched
                };
                let asset = github_asset(repository, release).map_err(provider_error)?;
                self.github.download_asset(asset).map_err(provider_error)
            }
            "gitlab" => {
                let host = detail
                    .host
                    .as_deref()
                    .unwrap_or("https://gitlab.com")
                    .trim_end_matches('/');
                let provider = self.gitlab.get(host).ok_or("missing GitLab client")?;
                let fetched;
                let release = if let Some(release) = detail.release.as_ref() {
                    release
                } else {
                    let tag = self.pin(name).ok_or("missing pinned release")?.tag.as_str();
                    fetched = provider
                        .release_by_tag(repository, tag)
                        .map_err(provider_error)?;
                    &fetched
                };
                let asset = gitlab_asset(release).map_err(provider_error)?;
                provider.download_asset(asset).map_err(provider_error)
            }
            _ => Err("local components are not downloaded".into()),
        }
    }

    fn select(
        &self,
        provider: &dyn Provider,
        repository: &str,
        declaration: &Value,
        selected_tag: Option<&str>,
        gitlab: bool,
    ) -> Result<String, GraphError> {
        if let Some(tag) = selected_tag {
            return Ok(tag.to_string());
        }
        let kind = classify_for_provider(declaration, gitlab)
            .map_err(|error| GraphError::fatal(error.to_string()))?;
        let kind = match kind {
            DeclarationKind::Anchor(value) if value == "runtime" => {
                let version = self
                    .runtime_version
                    .as_deref()
                    .ok_or("\"version\": \"4d\" needs --runtime-version")?;
                DeclarationKind::Anchor(
                    runtime_anchor(version)
                        .map_err(|error| GraphError::fatal(error.to_string()))?
                        .0,
                )
            }
            other => other,
        };
        select_tag(provider, repository, kind).map_err(provider_error)
    }

    fn local(
        &mut self,
        name: &str,
        declaration: &Value,
        parent: Option<&Value>,
    ) -> Result<Node, GraphError> {
        let raw = declaration
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("");
        let detail = Detail {
            provider: "local".into(),
            repository: None,
            host: None,
            path: None,
            release: None,
            pinned: false,
        };
        self.details.insert(name.into(), detail);
        if parent.is_some_and(|parent| {
            parent
                .get("github")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
                || parent
                    .get("gitlab")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
        }) {
            self.warnings.push(format!("{name}: local path declared by a remote component is not resolved; 4D behavior is unobserved"));
            return Ok(Node {
                tag: None,
                children: Map::new(),
            });
        }
        let base = if parent.is_none() && self.environment_names.iter().any(|entry| entry == name) {
            self.environment_base.as_deref().unwrap_or(&self.package)
        } else {
            self.package.parent().unwrap_or(&self.package)
        };
        let folder = if raw.is_empty() {
            None
        } else {
            let path = PathBuf::from(raw);
            Some(if path.is_absolute() {
                path
            } else {
                base.join(path)
            })
        };
        let Some(folder) = folder.filter(|folder| folder.is_dir()) else {
            self.warnings
                .push(format!("{name}: local component not found at {raw:?}"));
            return Ok(Node {
                tag: None,
                children: Map::new(),
            });
        };
        self.details.get_mut(name).expect("detail exists").path =
            Some(folder.display().to_string());
        let manifest = folder.join("Project/Sources/dependencies.json");
        let children = load_manifest(&manifest).map_err(|error| error.to_string())?;
        Ok(Node {
            tag: None,
            children,
        })
    }
}

impl GraphSource for ProjectSource {
    fn begin_pass(&mut self) {
        self.details.clear();
        self.warnings.clear();
    }

    fn resolve(
        &mut self,
        name: &str,
        declaration: &Value,
        selected_tag: Option<&str>,
        parent: Option<&Value>,
    ) -> Result<Node, GraphError> {
        let object = declaration
            .as_object()
            .ok_or("invalid declaration: expected a JSON object")?;
        if let Some(gitlab) = object
            .get("gitlab")
            .filter(|value| !value.is_null() && value.as_str() != Some(""))
        {
            let repository = gitlab
                .as_str()
                .ok_or("invalid GitLab project identifier")?
                .trim_matches('/');
            let host = object
                .get("host")
                .map(|host| host.as_str().ok_or("invalid GitLab host"))
                .transpose()?;
            self.details.insert(
                name.into(),
                Detail {
                    provider: "gitlab".into(),
                    repository: Some(repository.into()),
                    host: host.map(str::to_owned),
                    path: None,
                    release: None,
                    pinned: false,
                },
            );
            match gitlab_compatibility(self.runtime_version.as_deref()).map_err(provider_error)? {
                GitLabCompatibility::Supported => {}
                GitLabCompatibility::Warning(warning) => self.warnings.push(warning),
                GitLabCompatibility::Unsupported(reason) => {
                    return Err(GraphError::incomplete(reason))
                }
            }
            let base = host
                .unwrap_or("https://gitlab.com")
                .trim_end_matches('/')
                .to_string();
            if !self.gitlab.contains_key(&base) {
                let client = GitLabProvider::new(host, self.gitlab_token.clone(), self.offline)
                    .map_err(provider_error)?;
                self.gitlab.insert(base.clone(), Box::new(client));
            }
            if let Some(pin) =
                self.matching_pin(name, declaration, repository, host, true, selected_tag)
            {
                let provider = self.gitlab.get(&base).expect("provider exists");
                match validate_online_pin(provider.as_ref(), repository, &pin, true, self.offline)?
                {
                    PinValidation::Usable { release, warning } => {
                        if let Some(warning) = warning {
                            self.warnings.push(warning);
                        }
                        let detail = self.details.get_mut(name).expect("detail exists");
                        detail.pinned = true;
                        detail.release = release;
                        return Ok(Node {
                            tag: Some(pin.tag),
                            children: Map::new(),
                        });
                    }
                    PinValidation::Changed => self
                        .warnings
                        .push(format!("{name}: release asset changed; ignoring stale pin")),
                }
            }
            let provider = self.gitlab.get(&base).expect("provider exists");
            let tag = self.select(
                provider.as_ref(),
                repository,
                declaration,
                selected_tag,
                true,
            )?;
            let release = provider
                .release_by_tag(repository, &tag)
                .map_err(provider_error)?;
            gitlab_asset(&release).map_err(provider_error)?;
            self.details.get_mut(name).expect("detail exists").release = Some(release);
            return Ok(Node {
                tag: Some(tag),
                children: Map::new(),
            });
        }
        if let Some(github) = object
            .get("github")
            .filter(|value| !value.is_null() && value.as_str() != Some(""))
        {
            let repository = github
                .as_str()
                .ok_or("invalid GitHub repository identifier")?
                .trim_matches('/');
            self.details.insert(
                name.into(),
                Detail {
                    provider: "github".into(),
                    repository: Some(repository.into()),
                    host: None,
                    path: None,
                    release: None,
                    pinned: false,
                },
            );
            if let Some(pin) =
                self.matching_pin(name, declaration, repository, None, false, selected_tag)
            {
                match validate_online_pin(
                    self.github.as_ref(),
                    repository,
                    &pin,
                    false,
                    self.offline,
                )? {
                    PinValidation::Usable { release, warning } => {
                        if let Some(warning) = warning {
                            self.warnings.push(warning);
                        }
                        let children = pin
                            .dependencies
                            .and_then(|value| value.as_object().cloned())
                            .ok_or("missing pinned dependency metadata")?;
                        let detail = self.details.get_mut(name).expect("detail exists");
                        detail.pinned = true;
                        detail.release = release;
                        return Ok(Node {
                            tag: Some(pin.tag),
                            children,
                        });
                    }
                    PinValidation::Changed => self
                        .warnings
                        .push(format!("{name}: release asset changed; ignoring stale pin")),
                }
            }
            let tag = self.select(
                self.github.as_ref(),
                repository,
                declaration,
                selected_tag,
                false,
            )?;
            let release = self
                .github
                .release_by_tag(repository, &tag)
                .map_err(provider_error)?;
            github_asset(repository, &release).map_err(provider_error)?;
            let children = self
                .github
                .child_dependencies(repository, &tag)
                .map_err(provider_error)?
                .unwrap_or_default();
            self.details.get_mut(name).expect("detail exists").release = Some(release);
            return Ok(Node {
                tag: Some(tag),
                children,
            });
        }
        self.local(name, declaration, parent)
    }

    fn releases(
        &mut self,
        name: &str,
        repository: &str,
        declarations: &[Value],
    ) -> Result<Vec<String>, GraphError> {
        if let Some(first) = declarations.first() {
            if let Some(pin) = self.matching_pin(name, first, repository, None, false, None) {
                if declarations.iter().all(|declaration| {
                    !matches!(
                        classify_for_provider(declaration, false),
                        Ok(DeclarationKind::Latest)
                    ) && self.declaration_allows(&pin.tag, declaration, false)
                }) {
                    return Ok(vec![pin.tag]);
                }
            }
        }
        self.github
            .releases(repository)
            .map_err(provider_error)?
            .iter()
            .map(|release| {
                release
                    .get("tag_name")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .ok_or_else(|| GraphError::fatal("release missing tag_name"))
            })
            .collect()
    }

    fn latest(
        &mut self,
        _name: &str,
        repository: &str,
        _declarations: &[Value],
    ) -> Result<String, GraphError> {
        self.github
            .latest_release(repository)
            .map_err(provider_error)?
            .get("tag_name")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or("latest release missing tag_name".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{graph, provider::ProviderError};
    use serde_json::json;
    use std::fs;

    fn test_pin() -> ReceiptComponent {
        ReceiptComponent {
            provider: "github".into(),
            repository: "o/r".into(),
            host: None,
            tag: "v1".into(),
            declaration: Some(json!({"github":"o/r","version":"latest"})),
            dependencies: Some(json!({})),
            archiveSha256: "a".repeat(64),
            archiveSize: 3,
            installedPath: "r.4dbase".into(),
            installedTreeSha256: "b".repeat(64),
            primary: true,
            installedBy: "dependencies-cli".into(),
        }
    }

    struct RejectingProvider;
    impl Provider for RejectingProvider {
        fn latest_release(&self, _: &str) -> Result<Value, ProviderError> {
            panic!("unexpected lookup")
        }
        fn release_by_tag(&self, _: &str, _: &str) -> Result<Value, ProviderError> {
            Err(ProviderError::Auth(401))
        }
        fn releases(&self, _: &str) -> Result<Vec<Value>, ProviderError> {
            panic!("unexpected lookup")
        }
        fn child_dependencies(
            &self,
            _: &str,
            _: &str,
        ) -> Result<Option<Map<String, Value>>, ProviderError> {
            panic!("unexpected lookup")
        }
        fn download_asset(&self, _: &Value) -> Result<Vec<u8>, ProviderError> {
            panic!("unexpected download")
        }
    }

    #[test]
    fn online_pin_does_not_hide_rejected_credentials() {
        let error = match validate_online_pin(&RejectingProvider, "o/r", &test_pin(), false, false)
        {
            Err(error) => error,
            Ok(_) => panic!("rejected credentials must not use a pin"),
        };
        assert!(error.fatal);
        assert_eq!(error.code, "authentication_failed");
        assert!(matches!(
            validate_online_pin(&RejectingProvider, "o/r", &test_pin(), false, true),
            Ok(PinValidation::Usable { .. })
        ));
    }

    #[test]
    fn changed_release_asset_invalidates_a_verified_pin() {
        let mut provider = FakeProvider::default();
        provider.releases.insert("o/r".into(), vec![json!({"tag_name":"v1", "assets":[{"name":"r.zip","size":3,"digest":format!("sha256:{}", "c".repeat(64))}]})]);
        assert!(matches!(
            validate_online_pin(&provider, "o/r", &test_pin(), false, false),
            Ok(PinValidation::Changed)
        ));
        assert!(matches!(
            validate_online_pin(&FakeProvider::default(), "o/r", &test_pin(), false, false),
            Ok(PinValidation::Usable {
                warning: Some(_),
                ..
            })
        ));
    }

    #[derive(Default)]
    struct FakeProvider {
        releases: HashMap<String, Vec<Value>>,
        children: HashMap<(String, String), Map<String, Value>>,
    }

    impl Provider for FakeProvider {
        fn latest_release(&self, repository: &str) -> Result<Value, ProviderError> {
            self.releases
                .get(repository)
                .and_then(|releases| releases.last())
                .cloned()
                .ok_or(ProviderError::NotFound)
        }
        fn release_by_tag(&self, repository: &str, tag: &str) -> Result<Value, ProviderError> {
            self.releases
                .get(repository)
                .and_then(|releases| releases.iter().find(|release| release["tag_name"] == tag))
                .cloned()
                .ok_or(ProviderError::ReleaseNotFound)
        }
        fn releases(&self, repository: &str) -> Result<Vec<Value>, ProviderError> {
            self.releases
                .get(repository)
                .cloned()
                .ok_or(ProviderError::NotFound)
        }
        fn child_dependencies(
            &self,
            repository: &str,
            tag: &str,
        ) -> Result<Option<Map<String, Value>>, ProviderError> {
            Ok(self.children.get(&(repository.into(), tag.into())).cloned())
        }
        fn download_asset(&self, _: &Value) -> Result<Vec<u8>, ProviderError> {
            panic!("check must not download assets")
        }
    }

    fn release(repo: &str, tag: &str) -> Value {
        json!({"tag_name":tag,"assets":[{"name":format!("{}.zip",repo.rsplit('/').next().unwrap())}]})
    }

    fn fixture() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let package = temp.path().join("P");
        fs::create_dir_all(package.join("Project/Sources")).unwrap();
        fs::write(package.join("Project/P.4DProject"), "{}").unwrap();
        (temp, package)
    }

    #[test]
    fn resolves_transitive_graph_and_rejects_missing_assets_without_downloads() {
        let (_temp, package) = fixture();
        fs::write(
            package.join("Project/Sources/dependencies.json"),
            r#"{"dependencies":{"a":{"github":"o/a","version":"^1.0.0"}}}"#,
        )
        .unwrap();
        let declarations = declarations(&package).unwrap();
        let mut fake = FakeProvider::default();
        fake.releases.insert(
            "o/a".into(),
            vec![release("o/a", "1.0.0"), release("o/a", "1.2.0")],
        );
        fake.releases
            .insert("o/b".into(), vec![json!({"tag_name":"2.0.0","assets":[]})]);
        fake.children.insert(
            ("o/a".into(), "1.2.0".into()),
            json!({"b":{"github":"o/b","tag":"2.0.0"}})
                .as_object()
                .unwrap()
                .clone(),
        );
        let mut source =
            ProjectSource::new(package.clone(), &declarations, None, None, None, false);
        source.github = Box::new(fake);
        let graph = graph::resolve(&mut source, &declarations.entries, None).unwrap();
        assert_eq!(
            graph
                .entries
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(graph.entries[0].node.tag.as_deref(), Some("1.2.0"));
        assert!(graph.entries[1]
            .error
            .as_ref()
            .unwrap()
            .message
            .contains("no b.zip asset"));
        assert!(!package.join("Components").exists());
    }

    #[test]
    fn environment_local_path_base_and_nested_local_cycles_match_reference() {
        let (temp, package) = fixture();
        let local = package.join("env/L.4dbase");
        fs::create_dir_all(local.join("Project/Sources")).unwrap();
        fs::write(
            local.join("Project/Sources/dependencies.json"),
            r#"{"dependencies":{"L":{"path":"env/L.4dbase"}}}"#,
        )
        .unwrap();
        fs::write(
            package.join("Project/Sources/dependencies.json"),
            r#"{"dependencies":{"L":{"path":"wrong"}}}"#,
        )
        .unwrap();
        fs::write(
            package.join("environment4d.json"),
            r#"{"dependencies":{"L":"env/L.4dbase"}}"#,
        )
        .unwrap();
        let declarations = declarations(&package).unwrap();
        let mut source = ProjectSource::new(package.clone(), &declarations, None, None, None, true);
        let graph = graph::resolve(&mut source, &declarations.entries, None).unwrap();
        assert_eq!(graph.entries.len(), 1);
        assert!(graph.entries[0].error.is_none());
        assert_eq!(
            source.details["L"].path.as_deref(),
            Some(local.to_str().unwrap())
        );
        assert!(source.warnings.is_empty());
        assert!(temp.path().exists());
    }

    #[test]
    fn remote_local_paths_are_not_followed_and_gitlab_runtime_is_gated() {
        let (_temp, package) = fixture();
        fs::write(package.join("Project/Sources/dependencies.json"), r#"{"dependencies":{"a":{"github":"o/a","tag":"1"},"g":{"gitlab":"group/project","tag":"1"}}}"#).unwrap();
        let declarations = declarations(&package).unwrap();
        let mut fake = FakeProvider::default();
        fake.releases
            .insert("o/a".into(), vec![release("o/a", "1")]);
        fake.children.insert(
            ("o/a".into(), "1".into()),
            json!({"local":{"path":"something"}})
                .as_object()
                .unwrap()
                .clone(),
        );
        let mut source = ProjectSource::new(
            package,
            &declarations,
            Some("21.2".into()),
            None,
            None,
            false,
        );
        source.github = Box::new(fake);
        let graph = graph::resolve(&mut source, &declarations.entries, Some("21")).unwrap();
        assert_eq!(graph.entries.len(), 3);
        assert!(graph.entries[1]
            .error
            .as_ref()
            .unwrap()
            .message
            .contains("does not load"));
        assert!(source.details["local"].path.is_none());
        assert!(source
            .warnings
            .iter()
            .any(|warning| warning.contains("remote component")));
        assert!(source.gitlab.is_empty());
    }
}
