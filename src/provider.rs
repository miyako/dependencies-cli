use crate::archive::{sha256, MAX_ARCHIVE};
use crate::resolver::{self, DeclarationKind};
use reqwest::blocking::Client;
use reqwest::header::{ACCEPT, AUTHORIZATION, LOCATION, USER_AGENT};
use reqwest::Url;
use serde_json::{Map, Value};
use std::io::Read;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::time::Duration;
use thiserror::Error;

const MAX_METADATA: u64 = 16 * 1024 * 1024;
const MAX_REDIRECTS: usize = 6;

#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("HTTP {0}")]
    Http(u16),
    #[error("repository or project not found")]
    NotFound,
    #[error("authentication failed (HTTP {0})")]
    Auth(u16),
    #[error("rate limit exceeded (HTTP {0})")]
    RateLimit(u16),
    #[error("network error: {0}")]
    Network(String),
    #[error("release not found")]
    ReleaseNotFound,
    #[error("no matching release")]
    NoMatchingRelease,
    #[error("{0}")]
    MissingAsset(String),
    #[error("{0}")]
    InvalidManifest(String),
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
    ) -> Result<Option<Map<String, Value>>, ProviderError>;
    fn download_asset(&self, asset: &Value) -> Result<Vec<u8>, ProviderError>;
}

struct Response {
    status: u16,
    location: Option<String>,
    retry_after: Option<String>,
    rate_remaining: Option<String>,
    rate_reset: Option<String>,
    body: Vec<u8>,
}

trait Transport {
    fn send(
        &self,
        url: &Url,
        accept: &str,
        credential: Option<(&str, &str)>,
        limit: u64,
    ) -> Result<Response, ProviderError>;
}

struct HttpTransport;

fn public_address(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !(a == 0
                || a == 10
                || a == 127
                || a >= 224
                || (a == 100 && (64..=127).contains(&b))
                || (a == 169 && b == 254)
                || (a == 172 && (16..=31).contains(&b))
                || (a == 192 && b == 168)
                || (a == 192 && b == 0 && (c == 0 || c == 2))
                || (a == 198 && (b == 18 || b == 19 || (b == 51 && c == 100)))
                || (a == 203 && b == 0 && c == 113))
        }
        IpAddr::V6(ip) => {
            let segments = ip.segments();
            (segments[0] & 0xe000) == 0x2000
                && !(segments[0] == 0x2001 && segments[1] == 0x0db8)
                && ip.to_ipv4_mapped().is_none()
        }
    }
}

fn validate_url(url: &Url) -> Result<(), ProviderError> {
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(ProviderError::Invalid(
            "URL must be HTTPS without user information".into(),
        ));
    }
    let host = url.host_str().unwrap();
    if host.eq_ignore_ascii_case("localhost")
        || host.to_ascii_lowercase().ends_with(".localhost")
        || host.to_ascii_lowercase().ends_with(".local")
        || host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| !public_address(ip))
    {
        return Err(ProviderError::Invalid(
            "URL points to a non-public host".into(),
        ));
    }
    Ok(())
}

impl Transport for HttpTransport {
    fn send(
        &self,
        url: &Url,
        accept: &str,
        credential: Option<(&str, &str)>,
        limit: u64,
    ) -> Result<Response, ProviderError> {
        validate_url(url)?;
        let host = url.host_str().unwrap();
        let port = url
            .port_or_known_default()
            .ok_or_else(|| ProviderError::Invalid("URL has no port".into()))?;
        let addresses: Vec<SocketAddr> = (host, port)
            .to_socket_addrs()
            .map_err(|error| ProviderError::Network(format!("DNS lookup failed: {error}")))?
            .collect();
        if addresses.is_empty()
            || addresses
                .iter()
                .any(|address| !public_address(address.ip()))
        {
            return Err(ProviderError::Invalid(
                "host resolves to a non-public address".into(),
            ));
        }
        let client = Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::none())
            .resolve_to_addrs(host, &addresses)
            .build()
            .map_err(|error| ProviderError::Network(error.without_url().to_string()))?;
        let mut request = client
            .get(url.clone())
            .header(USER_AGENT, "miyako-4d-dependencies")
            .header(ACCEPT, accept)
            .header("X-GitHub-Api-Version", "2022-11-28");
        if let Some((header, value)) = credential {
            request = request.header(header, value);
        }
        let response = request
            .send()
            .map_err(|error| ProviderError::Network(error.without_url().to_string()))?;
        let status = response.status().as_u16();
        let headers = response.headers();
        let header = |name| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        };
        let location = header(LOCATION);
        let retry_after = header(reqwest::header::RETRY_AFTER);
        let rate_remaining = headers
            .get("x-ratelimit-remaining")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let rate_reset = headers
            .get("x-ratelimit-reset")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        if response.content_length().is_some_and(|size| size > limit) {
            return Err(ProviderError::Invalid("response exceeds size limit".into()));
        }
        let mut body = Vec::new();
        response
            .take(limit + 1)
            .read_to_end(&mut body)
            .map_err(|error| ProviderError::Network(error.to_string()))?;
        if body.len() as u64 > limit {
            return Err(ProviderError::Invalid("response exceeds size limit".into()));
        }
        Ok(Response {
            status,
            location,
            retry_after,
            rate_remaining,
            rate_reset,
            body,
        })
    }
}

struct ClientCore {
    transport: Box<dyn Transport>,
    token: Option<String>,
    credential_host: Option<String>,
    credential_header: &'static str,
    offline: bool,
    attempts: u32,
}

impl ClientCore {
    fn new(token: Option<String>, host: Option<&str>, header: &'static str, offline: bool) -> Self {
        Self {
            transport: Box::new(HttpTransport),
            token: token.filter(|v| !v.is_empty()),
            credential_host: host.map(str::to_owned),
            credential_header: header,
            offline,
            attempts: 4,
        }
    }

    fn request(&self, url: Url, accept: &str, limit: u64) -> Result<Vec<u8>, ProviderError> {
        if self.offline {
            return Err(ProviderError::Network(
                "offline: network access disabled".into(),
            ));
        }
        validate_url(&url)?;
        for attempt in 0..self.attempts.max(1) {
            let mut current = url.clone();
            for redirect in 0..=MAX_REDIRECTS {
                validate_url(&current)?;
                let credential = if current.host_str() == self.credential_host.as_deref()
                    && current.port_or_known_default() == Some(443)
                {
                    self.token
                        .as_deref()
                        .map(|value| (self.credential_header, value))
                } else {
                    None
                };
                let response = match self.transport.send(&current, accept, credential, limit) {
                    Ok(response) => response,
                    Err(ProviderError::Network(_)) if attempt + 1 < self.attempts.max(1) => {
                        std::thread::sleep(Duration::from_secs(1 << attempt.min(4)));
                        break;
                    }
                    Err(error) => return Err(error),
                };
                if matches!(response.status, 301 | 302 | 303 | 307 | 308) {
                    if redirect == MAX_REDIRECTS {
                        return Err(ProviderError::Invalid("too many redirects".into()));
                    }
                    let location = response.location.ok_or_else(|| {
                        ProviderError::Invalid("redirect missing Location".into())
                    })?;
                    current = current
                        .join(&location)
                        .map_err(|_| ProviderError::Invalid("invalid redirect URL".into()))?;
                    continue;
                }
                if (200..300).contains(&response.status) {
                    return Ok(response.body);
                }
                if response.status == 404 {
                    return Err(ProviderError::NotFound);
                }
                if response.status == 429
                    || (response.status == 403 && response.rate_remaining.as_deref() == Some("0"))
                {
                    let reset_delay = response
                        .rate_reset
                        .as_deref()
                        .and_then(|v| v.parse::<u64>().ok())
                        .map(|timestamp| {
                            let now = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_secs();
                            timestamp.saturating_sub(now).max(1)
                        });
                    let delay = response
                        .retry_after
                        .as_deref()
                        .and_then(|v| v.parse::<u64>().ok())
                        .or(reset_delay)
                        .unwrap_or(1 << attempt.min(4));
                    if delay > 60 || attempt + 1 >= self.attempts.max(1) {
                        return Err(ProviderError::RateLimit(response.status));
                    }
                    std::thread::sleep(Duration::from_secs(delay));
                    break;
                }
                if response.status == 401 || response.status == 403 {
                    return Err(ProviderError::Auth(response.status));
                }
                if matches!(response.status, 500 | 502 | 503 | 504)
                    && attempt + 1 < self.attempts.max(1)
                {
                    let delay = response
                        .retry_after
                        .as_deref()
                        .and_then(|v| v.parse::<u64>().ok())
                        .unwrap_or(1 << attempt.min(4));
                    if delay > 60 {
                        return Err(ProviderError::Http(response.status));
                    }
                    std::thread::sleep(Duration::from_secs(delay));
                    break;
                }
                return Err(ProviderError::Http(response.status));
            }
        }
        Err(ProviderError::Network("request retries exhausted".into()))
    }

    fn json(&self, url: Url, accept: &str) -> Result<Value, ProviderError> {
        let data = self.request(url, accept, MAX_METADATA)?;
        serde_json::from_slice(&data)
            .map_err(|e| ProviderError::Invalid(format!("invalid JSON response: {e}")))
    }
}

fn valid_repository(repo: &str, github: bool) -> Result<Vec<&str>, ProviderError> {
    let parts: Vec<_> = repo.trim_matches('/').split('/').collect();
    if (github && parts.len() != 2)
        || (!github && parts.len() < 2)
        || parts.iter().any(|part| {
            part.is_empty()
                || *part == "."
                || *part == ".."
                || !part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        })
    {
        return Err(ProviderError::Invalid(format!(
            "invalid repository identifier {repo:?}"
        )));
    }
    Ok(parts)
}

fn endpoint(base: &str, path: &[&str]) -> Result<Url, ProviderError> {
    let mut url =
        Url::parse(base).map_err(|_| ProviderError::Invalid("invalid provider URL".into()))?;
    validate_url(&url)?;
    {
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| ProviderError::Invalid("invalid provider URL".into()))?;
        segments.clear();
        for part in path {
            segments.push(part);
        }
    }
    Ok(url)
}

pub struct GitHubProvider {
    core: ClientCore,
}

impl GitHubProvider {
    pub fn new(token: Option<String>, offline: bool) -> Self {
        let token = token
            .filter(|v| !v.is_empty())
            .map(|value| format!("Bearer {value}"));
        Self {
            core: ClientCore::new(
                token,
                Some("api.github.com"),
                AUTHORIZATION.as_str(),
                offline,
            ),
        }
    }
    pub fn set_attempts(&mut self, attempts: u32) {
        self.core.attempts = attempts;
    }
    fn url(&self, repository: &str, rest: &[&str]) -> Result<Url, ProviderError> {
        let parts = valid_repository(repository, true)?;
        let mut path = vec!["repos", parts[0], parts[1]];
        path.extend_from_slice(rest);
        endpoint("https://api.github.com", &path)
    }
}

impl Provider for GitHubProvider {
    fn latest_release(&self, repository: &str) -> Result<Value, ProviderError> {
        self.core
            .json(
                self.url(repository, &["releases", "latest"])?,
                "application/vnd.github+json",
            )
            .map_err(release_error)
    }
    fn release_by_tag(&self, repository: &str, tag: &str) -> Result<Value, ProviderError> {
        self.core
            .json(
                self.url(repository, &["releases", "tags", tag])?,
                "application/vnd.github+json",
            )
            .map_err(release_error)
    }
    fn releases(&self, repository: &str) -> Result<Vec<Value>, ProviderError> {
        let mut output = Vec::new();
        for page in 1u32.. {
            let mut url = self.url(repository, &["releases"])?;
            url.query_pairs_mut()
                .append_pair("per_page", "100")
                .append_pair("page", &page.to_string());
            let batch = self
                .core
                .json(url, "application/vnd.github+json")?
                .as_array()
                .cloned()
                .ok_or_else(|| {
                    ProviderError::Invalid("release listing must be a JSON array".into())
                })?;
            let length = batch.len();
            output.extend(batch.into_iter().filter(|r| {
                !r["draft"].as_bool().unwrap_or(false)
                    && !r["prerelease"].as_bool().unwrap_or(false)
            }));
            if length < 100 {
                break;
            }
        }
        Ok(output)
    }
    fn child_dependencies(
        &self,
        repository: &str,
        tag: &str,
    ) -> Result<Option<Map<String, Value>>, ProviderError> {
        let mut url = self.url(
            repository,
            &["contents", "Project", "Sources", "dependencies.json"],
        )?;
        url.query_pairs_mut().append_pair("ref", tag);
        let data = match self
            .core
            .request(url, "application/vnd.github.raw+json", MAX_METADATA)
        {
            Err(ProviderError::NotFound) => return Ok(None),
            result => result?,
        };
        let data = data.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&data);
        let manifest: Value = serde_json::from_slice(data).map_err(|error| {
            ProviderError::InvalidManifest(format!("invalid child manifest: {error}"))
        })?;
        let object = manifest.as_object().ok_or_else(|| {
            ProviderError::InvalidManifest("child manifest must be an object".into())
        })?;
        match object.get("dependencies") {
            None => Ok(None),
            Some(Value::Object(dependencies)) if dependencies.is_empty() => Ok(None),
            Some(Value::Object(dependencies)) => Ok(Some(dependencies.clone())),
            Some(_) => Err(ProviderError::InvalidManifest(
                "child dependencies must be an object".into(),
            )),
        }
    }
    fn download_asset(&self, asset: &Value) -> Result<Vec<u8>, ProviderError> {
        let key = if self.core.token.is_some() {
            "url"
        } else {
            "browser_download_url"
        };
        let url = asset
            .get(key)
            .and_then(Value::as_str)
            .ok_or_else(|| ProviderError::Invalid("missing asset URL".into()))?;
        let url =
            Url::parse(url).map_err(|_| ProviderError::Invalid("invalid asset URL".into()))?;
        if self.core.token.is_some() && url.host_str() != Some("api.github.com") {
            return Err(ProviderError::Invalid(
                "authenticated GitHub asset URL must use api.github.com".into(),
            ));
        }
        let data = self
            .core
            .request(url, "application/octet-stream", MAX_ARCHIVE)?;
        check_integrity(asset, &data)?;
        Ok(data)
    }
}

fn release_error(error: ProviderError) -> ProviderError {
    if matches!(error, ProviderError::NotFound) {
        ProviderError::ReleaseNotFound
    } else {
        error
    }
}

pub fn check_integrity(asset: &Value, bytes: &[u8]) -> Result<(), ProviderError> {
    if asset
        .get("size")
        .and_then(Value::as_u64)
        .is_some_and(|size| size != bytes.len() as u64)
    {
        return Err(ProviderError::Invalid("asset size mismatch".into()));
    }
    if let Some(expected) = asset
        .get("digest")
        .and_then(Value::as_str)
        .and_then(|value| value.strip_prefix("sha256:"))
    {
        if !sha256(bytes).eq_ignore_ascii_case(expected) {
            return Err(ProviderError::Invalid("asset SHA-256 mismatch".into()));
        }
    }
    Ok(())
}

pub fn github_asset<'a>(repository: &str, release: &'a Value) -> Result<&'a Value, ProviderError> {
    let parts = valid_repository(repository, true)?;
    let expected = format!("{}.zip", parts[1]);
    release
        .get("assets")
        .and_then(Value::as_array)
        .and_then(|items| {
            items
                .iter()
                .find(|asset| asset.get("name").and_then(Value::as_str) == Some(expected.as_str()))
        })
        .ok_or_else(|| ProviderError::MissingAsset(format!("release has no {expected} asset")))
}

pub struct GitLabProvider {
    base: String,
    core: ClientCore,
}

impl GitLabProvider {
    pub fn new(
        host: Option<&str>,
        token: Option<String>,
        offline: bool,
    ) -> Result<Self, ProviderError> {
        let base = host.unwrap_or("https://gitlab.com").trim_end_matches('/');
        let url =
            Url::parse(base).map_err(|_| ProviderError::Invalid("invalid GitLab host".into()))?;
        validate_url(&url)?;
        if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
            return Err(ProviderError::Invalid(
                "GitLab host must not contain a path, query or fragment".into(),
            ));
        }
        let token = if base == "https://gitlab.com" {
            token
        } else {
            None
        };
        Ok(Self {
            base: base.into(),
            core: ClientCore::new(token, Some("gitlab.com"), "PRIVATE-TOKEN", offline),
        })
    }
    fn url(&self, repository: &str, rest: &[&str]) -> Result<Url, ProviderError> {
        valid_repository(repository, false)?;
        let mut path = vec!["api", "v4", "projects", repository.trim_matches('/')];
        path.extend_from_slice(rest);
        endpoint(&self.base, &path)
    }
    fn normalise(repository: &str, release: Value) -> Result<Value, ProviderError> {
        let tag = release
            .get("tag_name")
            .and_then(Value::as_str)
            .ok_or_else(|| ProviderError::Invalid("GitLab release missing tag_name".into()))?;
        let assets: Vec<Value> = release.pointer("/assets/links").and_then(Value::as_array).into_iter().flatten().map(|link| {
            let url = link.get("direct_asset_url").filter(|v| v.as_str().is_some_and(|v| !v.is_empty())).or_else(|| link.get("url")).cloned().unwrap_or(Value::Null);
            serde_json::json!({"name":link.get("name"),"id":link.get("id"),"url":url,"browser_download_url":url})
        }).collect();
        Ok(
            serde_json::json!({"tag_name": tag, "html_url": format!("/{repository}/-/tags/{tag}"), "upcoming": release.get("upcoming_release").and_then(Value::as_bool).unwrap_or(false), "assets": assets}),
        )
    }
}

impl Provider for GitLabProvider {
    fn latest_release(&self, repo: &str) -> Result<Value, ProviderError> {
        Self::normalise(
            repo,
            self.core
                .json(
                    self.url(repo, &["releases", "permalink", "latest"])?,
                    "application/json",
                )
                .map_err(release_error)?,
        )
    }
    fn release_by_tag(&self, repo: &str, tag: &str) -> Result<Value, ProviderError> {
        Self::normalise(
            repo,
            self.core
                .json(self.url(repo, &["releases", tag])?, "application/json")
                .map_err(release_error)?,
        )
    }
    fn releases(&self, repo: &str) -> Result<Vec<Value>, ProviderError> {
        let mut output = Vec::new();
        for page in 1u32.. {
            let mut url = self.url(repo, &["releases"])?;
            url.query_pairs_mut()
                .append_pair("per_page", "100")
                .append_pair("page", &page.to_string());
            let batch = self
                .core
                .json(url, "application/json")?
                .as_array()
                .cloned()
                .ok_or_else(|| {
                    ProviderError::Invalid("GitLab release listing must be an array".into())
                })?;
            let length = batch.len();
            for release in batch {
                let release = Self::normalise(repo, release)?;
                if release["upcoming"] != true {
                    output.push(release);
                }
            }
            if length < 100 {
                break;
            }
        }
        Ok(output)
    }
    fn child_dependencies(
        &self,
        _repo: &str,
        _tag: &str,
    ) -> Result<Option<Map<String, Value>>, ProviderError> {
        Ok(None)
    }
    fn download_asset(&self, asset: &Value) -> Result<Vec<u8>, ProviderError> {
        let url = asset
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| ProviderError::Invalid("missing GitLab asset URL".into()))?;
        let url = Url::parse(url)
            .map_err(|_| ProviderError::Invalid("invalid GitLab asset URL".into()))?;
        self.core
            .request(url, "application/octet-stream", MAX_ARCHIVE)
    }
}

pub fn gitlab_asset(release: &Value) -> Result<&Value, ProviderError> {
    release
        .get("assets")
        .and_then(Value::as_array)
        .and_then(|assets| assets.first())
        .ok_or_else(|| ProviderError::MissingAsset("GitLab release has no asset link".into()))
}

#[derive(Debug, PartialEq, Eq)]
pub enum GitLabCompatibility {
    Supported,
    Warning(String),
    Unsupported(String),
}

/// Runtime gate observed by the reference for GitLab components.
pub fn gitlab_compatibility(
    runtime_version: Option<&str>,
) -> Result<GitLabCompatibility, ProviderError> {
    let Some(version) = runtime_version.filter(|version| !version.is_empty()) else {
        return Ok(GitLabCompatibility::Warning(
            "GitLab support depends on runtime version; pass --runtime-version".into(),
        ));
    };
    let (anchor, _) = resolver::runtime_anchor(version)
        .map_err(|error| ProviderError::Invalid(error.to_string()))?;
    let (major, release) = match anchor.split_once('R') {
        Some((major, release)) => (major.parse::<u64>(), Some(release.parse::<u64>())),
        None => (anchor.parse::<u64>(), None),
    };
    let major = major.map_err(|error| ProviderError::Invalid(error.to_string()))?;
    let release = release
        .transpose()
        .map_err(|error| ProviderError::Invalid(error.to_string()))?;
    if release.is_some_and(|release| (major, release) >= (21, 3)) {
        return Ok(GitLabCompatibility::Supported);
    }
    if release.is_none() && major > 21 {
        return Ok(GitLabCompatibility::Warning(format!(
            "GitLab support in 4D {anchor} has not been observed"
        )));
    }
    if release.is_none() && major == 21 {
        return Ok(GitLabCompatibility::Unsupported(format!(
            "4D {anchor} does not load GitLab components"
        )));
    }
    Ok(GitLabCompatibility::Unsupported(format!(
        "GitLab support in 4D {anchor} has not been observed"
    )))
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
            .map(str::to_owned)
            .ok_or(ProviderError::ReleaseNotFound),
        other => {
            let tags: Vec<String> = provider
                .releases(repository)?
                .iter()
                .filter_map(|release| {
                    release
                        .get("tag_name")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .collect();
            match other {
                DeclarationKind::Highest => resolver::highest_matching(&tags, "*")
                    .map_err(|error| ProviderError::Invalid(error.to_string()))?,
                DeclarationKind::Range(constraints) => {
                    resolver::highest_satisfying(&tags, &constraints)
                }
                DeclarationKind::Anchor(anchor) => resolver::anchor_pick(&tags, &anchor)
                    .map_err(|error| ProviderError::Invalid(error.to_string()))?,
                _ => unreachable!(),
            }
            .ok_or(ProviderError::NoMatchingRelease)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;

    type Calls = Rc<RefCell<Vec<(String, String, Option<String>)>>>;
    struct Fake {
        calls: Calls,
        responses: RefCell<VecDeque<Response>>,
    }

    impl Transport for Fake {
        fn send(
            &self,
            url: &Url,
            accept: &str,
            credential: Option<(&str, &str)>,
            _limit: u64,
        ) -> Result<Response, ProviderError> {
            self.calls.borrow_mut().push((
                url.to_string(),
                accept.into(),
                credential.map(|(key, value)| format!("{key}: {value}")),
            ));
            self.responses
                .borrow_mut()
                .pop_front()
                .ok_or_else(|| ProviderError::Network("unexpected request".into()))
        }
    }

    fn response(status: u16, body: Value) -> Response {
        Response {
            status,
            location: None,
            retry_after: None,
            rate_remaining: None,
            rate_reset: None,
            body: serde_json::to_vec(&body).unwrap(),
        }
    }

    fn fake(core: &mut ClientCore, responses: Vec<Response>) -> Calls {
        let calls = Rc::new(RefCell::new(Vec::new()));
        core.transport = Box::new(Fake {
            calls: calls.clone(),
            responses: RefCell::new(responses.into()),
        });
        calls
    }

    #[test]
    fn github_paginates_even_when_first_page_contains_drafts() {
        let mut provider = GitHubProvider::new(None, false);
        let first = (0..100)
            .map(|i| json!({"tag_name":format!("{i}.0"), "draft":i == 0}))
            .collect::<Vec<_>>();
        let calls = fake(
            &mut provider.core,
            vec![
                response(200, json!(first)),
                response(200, json!([{"tag_name":"101.0"}])),
            ],
        );
        assert_eq!(provider.releases("owner/repo").unwrap().len(), 100);
        assert!(calls.borrow()[1].0.contains("page=2"));
    }

    #[test]
    fn github_tag_and_nested_ref_are_encoded_and_authenticated() {
        let mut provider = GitHubProvider::new(Some("secret".into()), false);
        let calls = fake(
            &mut provider.core,
            vec![
                response(200, json!({"tag_name":"v1"})),
                response(200, json!({"dependencies":{"a":{"tag":"v1"}}})),
            ],
        );
        provider.release_by_tag("owner/repo", "v/1?#").unwrap();
        provider.child_dependencies("owner/repo", "v/1?#").unwrap();
        let calls = calls.borrow();
        assert!(calls[0].0.contains("/releases/tags/v%2F1%3F%23"));
        assert!(calls[1].0.contains("ref=v%2F1%3F%23"));
        assert!(calls
            .iter()
            .all(|call| call.2.as_deref() == Some("authorization: Bearer secret")));
        assert_eq!(calls[1].1, "application/vnd.github.raw+json");
    }

    #[test]
    fn redirect_never_forwards_github_token() {
        let mut provider = GitHubProvider::new(Some("secret".into()), false);
        let mut redirect = response(302, Value::Null);
        redirect.location = Some("https://release-assets.githubusercontent.com/file".into());
        let mut asset = response(200, Value::Null);
        asset.body = b"abc".to_vec();
        let calls = fake(&mut provider.core, vec![redirect, asset]);
        let metadata = json!({"url":"https://api.github.com/repos/o/r/releases/assets/1","size":3,"digest": format!("sha256:{}", sha256(b"abc"))});
        assert_eq!(provider.download_asset(&metadata).unwrap(), b"abc");
        let calls = calls.borrow();
        assert!(calls[0].2.is_some());
        assert!(calls[1].2.is_none());
    }

    #[test]
    fn rejects_redirects_to_non_public_and_insecure_destinations() {
        for target in [
            "http://example.com/file",
            "https://127.0.0.1/file",
            "https://[::1]/file",
            "https://user@example.com/file",
        ] {
            let mut provider = GitHubProvider::new(None, false);
            let mut redirect = response(302, Value::Null);
            redirect.location = Some(target.into());
            let calls = fake(&mut provider.core, vec![redirect]);
            assert!(provider.latest_release("o/r").is_err(), "{target}");
            assert_eq!(calls.borrow().len(), 1);
        }
    }

    #[test]
    fn rejected_token_is_not_retried_and_rate_limit_is_explicit() {
        let mut provider = GitHubProvider::new(Some("secret".into()), false);
        let calls = fake(&mut provider.core, vec![response(403, Value::Null)]);
        assert!(matches!(
            provider.latest_release("o/r"),
            Err(ProviderError::Auth(403))
        ));
        assert_eq!(calls.borrow().len(), 1);
        let mut rate = response(429, Value::Null);
        rate.retry_after = Some("61".into());
        fake(&mut provider.core, vec![rate]);
        assert!(matches!(
            provider.latest_release("o/r"),
            Err(ProviderError::RateLimit(429))
        ));
    }

    #[test]
    fn transient_http_status_retries_and_malformed_json_fails() {
        let mut provider = GitHubProvider::new(None, false);
        let mut transient = response(503, Value::Null);
        transient.retry_after = Some("0".into());
        let mut invalid = response(200, Value::Null);
        invalid.body = b"{".to_vec();
        let calls = fake(&mut provider.core, vec![transient, invalid]);
        assert!(matches!(
            provider.latest_release("o/r"),
            Err(ProviderError::Invalid(_))
        ));
        assert_eq!(calls.borrow().len(), 2);
    }

    #[test]
    fn gitlab_nested_project_encoding_first_link_and_token_scope() {
        let mut provider = GitLabProvider::new(None, Some("secret".into()), false).unwrap();
        let calls = fake(
            &mut provider.core,
            vec![response(
                200,
                json!({"tag_name":"v1","assets":{"links":[{"name":"first","url":"https://example.com/a"},{"name":"second","url":"https://example.com/b"}]}}),
            )],
        );
        let release = provider.release_by_tag("group/nested/repo", "v/1").unwrap();
        assert_eq!(gitlab_asset(&release).unwrap()["name"], "first");
        let calls = calls.borrow();
        assert!(calls[0]
            .0
            .contains("/projects/group%2Fnested%2Frepo/releases/v%2F1"));
        assert_eq!(calls[0].2.as_deref(), Some("PRIVATE-TOKEN: secret"));
        drop(calls);
        let mut custom = GitLabProvider::new(
            Some("https://gitlab.example.com"),
            Some("secret".into()),
            false,
        )
        .unwrap();
        let calls = fake(
            &mut custom.core,
            vec![response(200, json!({"tag_name":"v1"}))],
        );
        custom.latest_release("group/repo").unwrap();
        assert!(calls.borrow()[0].2.is_none());
    }

    #[test]
    fn gitlab_runtime_gate_matches_observed_reference() {
        for version in ["21.1", "21.2", "21R2", "20.8"] {
            assert!(
                matches!(
                    gitlab_compatibility(Some(version)).unwrap(),
                    GitLabCompatibility::Unsupported(_)
                ),
                "{version}"
            );
        }
        for version in ["21R3", "21R5", "22R1"] {
            assert_eq!(
                gitlab_compatibility(Some(version)).unwrap(),
                GitLabCompatibility::Supported,
                "{version}"
            );
        }
        for version in [None, Some("22.0")] {
            assert!(
                matches!(
                    gitlab_compatibility(version).unwrap(),
                    GitLabCompatibility::Warning(_)
                ),
                "{version:?}"
            );
        }
    }

    #[test]
    fn gitlab_latest_and_highest_can_differ_and_children_are_not_fetched() {
        let mut provider = GitLabProvider::new(None, None, false).unwrap();
        let calls = fake(
            &mut provider.core,
            vec![
                response(200, json!({"tag_name":"20.1.0"})),
                response(
                    200,
                    json!([{"tag_name":"20.1.0"},{"tag_name":"20.2.0"},{"tag_name":"99.0.0","upcoming_release":true}]),
                ),
            ],
        );
        assert_eq!(
            select_tag(&provider, "g/r", DeclarationKind::Latest).unwrap(),
            "20.1.0"
        );
        assert_eq!(
            select_tag(&provider, "g/r", DeclarationKind::Highest).unwrap(),
            "20.2.0"
        );
        assert!(provider
            .child_dependencies("g/r", "20.2.0")
            .unwrap()
            .is_none());
        assert_eq!(calls.borrow().len(), 2);
    }

    #[test]
    fn offline_and_integrity_checks_do_not_use_network() {
        let mut github = GitHubProvider::new(None, true);
        let calls = fake(&mut github.core, vec![]);
        assert!(github.latest_release("o/r").is_err());
        assert!(github.child_dependencies("o/r", "v1").is_err());
        assert!(github
            .download_asset(&json!({"browser_download_url":"https://example.com/a"}))
            .is_err());
        assert!(calls.borrow().is_empty());
        assert!(check_integrity(&json!({"size":5}), b"abc").is_err());
        assert!(check_integrity(&json!({"digest":"sha256:0000"}), b"abc").is_err());
        assert!(check_integrity(
            &json!({"size":3, "digest":format!("sha256:{}", sha256(b"abc"))}),
            b"abc"
        )
        .is_ok());
    }

    #[test]
    fn github_asset_requires_repository_zip_name() {
        let release = json!({"assets":[{"name":"other.zip"},{"name":"repo.zip"}]});
        assert_eq!(
            github_asset("o/repo", &release).unwrap()["name"],
            "repo.zip"
        );
        assert!(github_asset("o/missing", &release).is_err());
        assert!(github_asset("o/../repo", &release).is_err());
    }

    #[test]
    fn authenticated_asset_rejects_non_api_initial_url() {
        let mut provider = GitHubProvider::new(Some("secret".into()), false);
        let calls = fake(&mut provider.core, vec![]);
        assert!(provider
            .download_asset(&json!({"url":"https://evil.example/asset"}))
            .is_err());
        assert!(calls.borrow().is_empty());
    }

    #[test]
    #[ignore = "live network smoke test"]
    fn live_github_metadata_smoke() {
        let provider = GitHubProvider::new(None, false);
        let release = provider.latest_release("cli/cli").unwrap();
        assert!(release.get("tag_name").and_then(Value::as_str).is_some());
    }

    #[test]
    #[ignore = "live network smoke test"]
    fn live_gitlab_metadata_smoke() {
        let provider = GitLabProvider::new(None, None, false).unwrap();
        let release = provider.latest_release("miyako-group/wavplay").unwrap();
        assert!(release.get("tag_name").and_then(Value::as_str).is_some());
        assert!(gitlab_asset(&release).is_ok());
    }
}
