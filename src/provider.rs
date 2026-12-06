use crate::resolver::{self, DeclarationKind};
use reqwest::blocking::Client;
use reqwest::header::{ACCEPT, AUTHORIZATION, USER_AGENT};
use serde_json::Value;
use std::time::Duration;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("HTTP {0}")]
    Http(String),
    #[error("repository or project not found")]
    NotFound,
    #[error("authentication failed: {0}")]
    Auth(String),
    #[error("network error: {0}")]
    Network(String),
    #[error("release not found")]
    ReleaseNotFound,
    #[error("no matching release")]
    NoMatchingRelease,
    #[error("{0}")]
    Invalid(String),
}

pub trait Provider {
    fn latest_release(&self, repository: &str) -> Result<Value, ProviderError>;
    fn release_by_tag(&self, repository: &str, tag: &str) -> Result<Value, ProviderError>;
    fn releases(&self, repository: &str) -> Result<Vec<Value>, ProviderError>;
    fn child_dependencies(
        &self,
        repository: &str,
        tag: &str,
    ) -> Result<Option<serde_json::Map<String, Value>>, ProviderError>;
    fn download_asset(&self, asset: &Value) -> Result<Vec<u8>, ProviderError>;
}

pub struct GitHubProvider {
    token: Option<String>,
    offline: bool,
    attempts: u32,
    http: Client,
}

impl GitHubProvider {
    pub fn new(token: Option<String>, offline: bool) -> Self {
        let http = Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .expect("build HTTP client");
        Self {
            token: token.filter(|v| !v.is_empty()),
            offline,
            attempts: 4,
            http,
        }
    }
    pub fn set_attempts(&mut self, attempts: u32) {
        self.attempts = attempts;
    }
    fn json(&self, url: &str) -> Result<Value, ProviderError> {
        if self.offline {
            return Err(ProviderError::Network(
                "offline: network access disabled".to_string(),
            ));
        }
        let mut request = self
            .http
            .get(url)
            .header(ACCEPT, "application/vnd.github+json")
            .header(USER_AGENT, "dependencies-cli")
            .header("X-GitHub-Api-Version", "2022-11-28");
        if let Some(token) = &self.token {
            request = request.header(AUTHORIZATION, format!("Bearer {token}"));
        }
        let response = request
            .send()
            .map_err(|e| ProviderError::Network(e.to_string()))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(ProviderError::NotFound);
        }
        if response.status() == reqwest::StatusCode::UNAUTHORIZED
            || response.status() == reqwest::StatusCode::FORBIDDEN
        {
            return Err(ProviderError::Auth(response.status().to_string()));
        }
        if !response.status().is_success() {
            return Err(ProviderError::Http(response.status().to_string()));
        }
        response
            .json()
            .map_err(|e| ProviderError::Invalid(e.to_string()))
    }
}

impl Provider for GitHubProvider {
    fn latest_release(&self, repository: &str) -> Result<Value, ProviderError> {
        self.json(&format!(
            "https://api.github.com/repos/{repository}/releases/latest"
        ))
        .map_err(|e| {
            if matches!(e, ProviderError::NotFound) {
                ProviderError::ReleaseNotFound
            } else {
                e
            }
        })
    }
    fn release_by_tag(&self, repository: &str, tag: &str) -> Result<Value, ProviderError> {
        let tag = reqwest::Url::parse(&format!("https://x/{tag}"))
            .ok()
            .map(|u| u.path().trim_start_matches('/').replace('/', "%2F"))
            .unwrap_or_else(|| tag.to_string());
        self.json(&format!(
            "https://api.github.com/repos/{repository}/releases/tags/{tag}"
        ))
        .map_err(|e| {
            if matches!(e, ProviderError::NotFound) {
                ProviderError::ReleaseNotFound
            } else {
                e
            }
        })
    }
    fn releases(&self, repository: &str) -> Result<Vec<Value>, ProviderError> {
        let mut out = Vec::new();
        for page in 1.. {
            let batch: Vec<Value> = self
                .json(&format!(
                    "https://api.github.com/repos/{repository}/releases?per_page=100&page={page}"
                ))?
                .as_array()
                .cloned()
                .ok_or_else(|| {
                    ProviderError::Invalid("release listing must be a JSON array".into())
                })?;
            let batch_len = batch.len();
            out.extend(batch.into_iter().filter(|r| {
                !r.get("draft").and_then(Value::as_bool).unwrap_or(false)
                    && !r
                        .get("prerelease")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
            }));
            if batch_len < 100 {
                break;
            }
        }
        Ok(out)
    }
    fn child_dependencies(
        &self,
        repository: &str,
        tag: &str,
    ) -> Result<Option<serde_json::Map<String, Value>>, ProviderError> {
        if self.offline {
            return Err(ProviderError::Network(
                "offline: network access disabled".into(),
            ));
        }
        let encoded_tag = tag.replace('/', "%2F");
        let url = format!("https://api.github.com/repos/{repository}/contents/Project/Sources/dependencies.json?ref={encoded_tag}");
        let response = self
            .http
            .get(&url)
            .header(ACCEPT, "application/vnd.github.raw+json")
            .header(USER_AGENT, "dependencies-cli")
            .send()
            .map_err(|e| ProviderError::Network(e.to_string()))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(ProviderError::Http(response.status().to_string()));
        }
        let bytes = response
            .bytes()
            .map_err(|e| ProviderError::Network(e.to_string()))?;
        let value: Value = serde_json::from_slice(&bytes).map_err(|e| {
            ProviderError::Invalid(format!(
                "cannot parse Project/Sources/dependencies.json of {repository}@{tag}: {e}"
            ))
        })?;
        let object = value.as_object().ok_or_else(|| {
            ProviderError::Invalid("child manifest top level must be an object".to_string())
        })?;
        let empty = Value::Object(serde_json::Map::new());
        let deps = object
            .get("dependencies")
            .unwrap_or(&empty)
            .as_object()
            .ok_or_else(|| {
                ProviderError::Invalid("\"dependencies\" must be an object".to_string())
            })?;
        if deps.is_empty() {
            Ok(None)
        } else {
            Ok(Some(deps.clone()))
        }
    }
    fn download_asset(&self, asset: &Value) -> Result<Vec<u8>, ProviderError> {
        if self.offline {
            return Err(ProviderError::Network(
                "offline: network access disabled".into(),
            ));
        }
        let url = asset
            .get("browser_download_url")
            .and_then(Value::as_str)
            .ok_or_else(|| ProviderError::Invalid("missing asset download URL".to_string()))?;
        let response = self
            .http
            .get(url)
            .header(USER_AGENT, "dependencies-cli")
            .send()
            .map_err(|e| ProviderError::Network(e.to_string()))?;
        if !response.status().is_success() {
            return Err(ProviderError::Http(response.status().to_string()));
        }
        response
            .bytes()
            .map(|b| b.to_vec())
            .map_err(|e| ProviderError::Network(e.to_string()))
    }
}

pub fn select_tag(
    provider: &dyn Provider,
    repository: &str,
    kind: DeclarationKind,
) -> Result<String, ProviderError> {
    match kind {
        DeclarationKind::Tag(tag) => Ok(tag),
        DeclarationKind::Latest => provider
            .latest_release(repository)?
            .get("tag_name")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or(ProviderError::ReleaseNotFound),
        DeclarationKind::Highest => {
            let releases = provider.releases(repository)?;
            let tags: Vec<String> = releases
                .iter()
                .filter_map(|r| {
                    r.get("tag_name")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .collect();
            resolver::highest_matching(&tags, "*")
                .map_err(|e| ProviderError::Invalid(e.to_string()))?
                .ok_or(ProviderError::NoMatchingRelease)
        }
        DeclarationKind::Range(alternatives) => {
            let releases = provider.releases(repository)?;
            let tags: Vec<String> = releases
                .iter()
                .filter_map(|r| {
                    r.get("tag_name")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .collect();
            resolver::highest_satisfying(&tags, &alternatives)
                .ok_or(ProviderError::NoMatchingRelease)
        }
        DeclarationKind::Anchor(anchor) => {
            let releases = provider.releases(repository)?;
            let tags: Vec<String> = releases
                .iter()
                .filter_map(|r| {
                    r.get("tag_name")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .collect();
            resolver::anchor_pick(&tags, &anchor)
                .map_err(|e| ProviderError::Invalid(e.to_string()))?
                .ok_or(ProviderError::NoMatchingRelease)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_rejects_all_network_operations() {
        let provider = GitHubProvider::new(None, true);
        assert!(provider.latest_release("owner/repo").is_err());
        assert!(provider.release_by_tag("owner/repo", "v1").is_err());
        assert!(provider.releases("owner/repo").is_err());
        assert!(provider.child_dependencies("owner/repo", "v1").is_err());
        assert!(provider
            .download_asset(
                &serde_json::json!({"browser_download_url": "https://example.com/archive.zip"})
            )
            .is_err());
    }
}
