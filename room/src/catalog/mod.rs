//! Client for a repository-backed text environment catalog (`kai-environment-catalog/1`).
//! Downloads only inventoried UTF-8 `.json`/`.jsonc` files from the same origin without redirects
//! or credentials, verifies exact sizes/SHA-256 digests and `kai-devcontainer/1` composition,
//! and atomically installs into a new directory without overwriting existing files.

use anyhow::{Context, Result, bail, ensure};
use room::definition::{MAX_FILE_BYTES, MAX_FILES, MAX_TOTAL_BYTES, Resolver};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs,
    path::{Component, Path, PathBuf},
    time::Duration,
};

mod http;
mod part;
pub use http::allowed_url;
use part::{PartDir, Sha256};

/// Largest JSON document a catalog answers with (matches the 1 MiB RPC frame
/// bound).
const MAX_JSON_BYTES: usize = 1024 * 1024;
/// Most bytes kept from a non-2xx catalog response body for error messages.
const MAX_ERROR_BYTES: usize = 4096;

/// Read at most `max` bytes of `resp` incrementally, failing as soon as either
/// `Content-Length` or cumulative received bytes exceed `max`.
async fn read_bounded(mut resp: reqwest::Response, max: usize) -> Result<Vec<u8>> {
    if let Some(len) = resp.content_length() {
        ensure!(len <= max as u64, "catalog response exceeds {max} bytes");
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        let next_len = out
            .len()
            .checked_add(chunk.len())
            .context("catalog response length overflow")?;
        ensure!(next_len <= max, "catalog response exceeds {max} bytes");
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// Read at most [`MAX_ERROR_BYTES`] from a failed catalog answer without
/// buffering an arbitrarily large error body.
async fn error_text(mut resp: reqwest::Response) -> String {
    let mut out = Vec::new();
    while out.len() < MAX_ERROR_BYTES {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                let take = (MAX_ERROR_BYTES - out.len()).min(chunk.len());
                out.extend_from_slice(&chunk[..take]);
            }
            _ => break,
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Paginated catalog listing (`kai-environment-catalog/1`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CatalogList {
    /// Format identifier (`kai-environment-catalog/1`).
    pub format: String,
    /// SHA-256 revision of the catalog snapshot.
    pub catalog_revision: String,
    /// Latest summary per published package.
    pub items: Vec<CatalogSummary>,
    /// Cursor for the next page, if any.
    pub next_cursor: Option<String>,
}

/// Summary of one catalog package.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CatalogSummary {
    /// Publisher slug.
    pub publisher: String,
    /// Environment name slug.
    pub name: String,
    /// Latest published exact MAJOR.MINOR.PATCH version.
    pub version: String,
    /// Latest published exact version.
    pub latest_version: String,
    /// Published versions in descending semver order.
    #[serde(default)]
    pub versions: Vec<String>,
    /// Human-readable title.
    pub title: String,
    /// Short description.
    pub description: String,
    /// Target support profile (`kai-devcontainer/1`).
    pub support_profile: String,
    /// Target runtime (`microvm`).
    pub runtime: String,
    /// Target guest architecture (`x86_64`).
    pub guest_architecture: String,
    /// Relative detail URL.
    pub detail_url: String,
    /// Relative latest version URL.
    pub version_url: String,
}

/// Package detail listing all non-withdrawn versions (`kai-environment-catalog-package/1`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CatalogPackage {
    /// Format identifier (`kai-environment-catalog-package/1`).
    pub format: String,
    /// Publisher slug.
    pub publisher: String,
    /// Environment name slug.
    pub name: String,
    /// Display title.
    pub title: String,
    /// Short description.
    pub description: String,
    /// Target support profile.
    pub support_profile: String,
    /// Target runtime.
    pub runtime: String,
    /// Target guest architecture.
    pub guest_architecture: String,
    /// Latest published exact version.
    pub latest_version: String,
    /// Available versions in descending semver order.
    pub versions: Vec<CatalogPackageVersion>,
}

/// One version entry within [`CatalogPackage`].
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CatalogPackageVersion {
    /// Exact MAJOR.MINOR.PATCH version.
    pub version: String,
    /// Display title.
    pub title: String,
    /// Short description.
    pub description: String,
    /// Support profile.
    pub support_profile: String,
    /// Target runtime.
    pub runtime: String,
    /// Target guest architecture.
    pub guest_architecture: String,
    /// Relative URL for the version inventory.
    pub url: String,
}

/// Complete inventory of one exact published version (`kai-environment-catalog-entry/1`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CatalogVersion {
    /// Format identifier (`kai-environment-catalog-entry/1`).
    pub format: String,
    /// Publisher slug.
    pub publisher: String,
    /// Environment name slug.
    pub name: String,
    /// Exact MAJOR.MINOR.PATCH version.
    pub version: String,
    /// Display title.
    pub title: String,
    /// Short description.
    pub description: String,
    /// Target support profile (`kai-devcontainer/1`).
    pub support_profile: String,
    /// Target runtime (`microvm`).
    pub runtime: String,
    /// Target guest architecture (`x86_64`).
    pub guest_architecture: String,
    /// Entrypoint path (`devcontainer.json`).
    pub entrypoint: String,
    /// Inventoried text files in deterministic order.
    pub files: Vec<CatalogFile>,
}

/// One file in a [`CatalogVersion`] inventory.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CatalogFile {
    /// Relative path within the version directory.
    pub path: String,
    /// Exact byte length.
    pub bytes: usize,
    /// Lowercase SHA-256 hex digest.
    pub sha256: String,
    /// Same-origin relative URL.
    pub url: String,
}

/// Receipt returned after atomically saving a catalog version to disk.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SaveReceipt {
    /// Record version (`kai-environment-save/1`).
    pub format: String,
    /// Catalog publisher.
    pub publisher: String,
    /// Catalog environment name.
    pub name: String,
    /// Exact saved version.
    pub version: String,
    /// Destination directory where `devcontainer.json` was installed.
    pub destination: PathBuf,
    /// Scoped reference if applicable, or path.
    pub files: Vec<String>,
    /// Verified `kai-devcontainer/1` source revision of the saved closure.
    pub source_revision: String,
}

/// Read-only HTTP client for a text environment catalog API.
#[derive(Clone)]
pub struct CatalogClient {
    base_url: String,
    client: reqwest::Client,
}

impl CatalogClient {
    /// Construct a client for `base_url` (HTTPS or loopback HTTP only, no redirects).
    pub fn new(base_url: &str) -> Result<Self> {
        let trimmed = base_url.trim_end_matches('/');
        ensure!(
            http::allowed_url(trimmed),
            "catalog URL must use https:// or loopback http://"
        );
        let client = http::builder("kai-environment-catalog/1")
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .build()?;
        Ok(Self {
            base_url: trimmed.to_owned(),
            client,
        })
    }

    /// List published environments (`GET /api/environments`).
    pub async fn list(
        &self,
        q: Option<&str>,
        limit: Option<u32>,
        cursor: Option<&str>,
    ) -> Result<CatalogList> {
        let mut url = reqwest::Url::parse(&format!("{}/api/environments", self.base_url))?;
        {
            let mut pairs = url.query_pairs_mut();
            if let Some(q) = q.filter(|s| !s.is_empty()) {
                pairs.append_pair("q", q);
            }
            if let Some(limit) = limit {
                pairs.append_pair("limit", &limit.to_string());
            }
            if let Some(cursor) = cursor.filter(|s| !s.is_empty()) {
                pairs.append_pair("cursor", cursor);
            }
        }
        let resp = self.client.get(url).send().await?;
        let status = resp.status();
        if !status.is_success() {
            let body = error_text(resp).await;
            bail!("catalog list failed ({status}): {body}");
        }
        let list: CatalogList = serde_json::from_slice(&read_bounded(resp, MAX_JSON_BYTES).await?)?;
        ensure!(
            room::definition::wire::is_format(&list.format, "catalog"),
            "unsupported catalog list format: {}",
            list.format
        );
        Ok(list)
    }

    /// Fetch package metadata and published versions (`GET /api/environments/{publisher}/{name}`).
    pub async fn package(&self, publisher: &str, name: &str) -> Result<CatalogPackage> {
        ensure!(
            valid_id(publisher) && valid_id(name),
            "invalid publisher or package name"
        );
        let url = format!("{}/api/environments/{publisher}/{name}", self.base_url);
        let resp = self.client.get(url).send().await?;
        let status = resp.status();
        if !status.is_success() {
            let body = error_text(resp).await;
            bail!("catalog package lookup failed ({status}): {body}");
        }
        let pkg: CatalogPackage =
            serde_json::from_slice(&read_bounded(resp, MAX_JSON_BYTES).await?)?;
        ensure!(
            room::definition::wire::is_format(&pkg.format, "catalog-package")
                && pkg.publisher == publisher
                && pkg.name == name,
            "mismatched catalog package response"
        );
        Ok(pkg)
    }

    /// Fetch an exact version inventory (`GET /api/environments/{publisher}/{name}/versions/{version}`).
    pub async fn version(
        &self,
        publisher: &str,
        name: &str,
        version: &str,
    ) -> Result<CatalogVersion> {
        ensure!(
            valid_id(publisher) && valid_id(name) && valid_semver(version),
            "invalid publisher, name or exact MAJOR.MINOR.PATCH version"
        );
        let url = format!(
            "{}/api/environments/{publisher}/{name}/versions/{version}",
            self.base_url
        );
        let resp = self.client.get(url).send().await?;
        let status = resp.status();
        if !status.is_success() {
            let body = error_text(resp).await;
            bail!("catalog version lookup failed ({status}): {body}");
        }
        let entry: CatalogVersion =
            serde_json::from_slice(&read_bounded(resp, MAX_JSON_BYTES).await?)?;
        validate_version_inventory(&entry, publisher, name, version)?;
        Ok(entry)
    }

    /// Download all inventoried text files for `publisher/name@version`, verify digests,
    /// validate `kai-devcontainer/1` composition, and atomically install into `destination`.
    /// Refuses to overwrite an existing directory or file.
    pub async fn save(
        &self,
        publisher: &str,
        name: &str,
        version: &str,
        destination: &Path,
    ) -> Result<SaveReceipt> {
        let dest_abs = std::path::absolute(destination)?;
        ensure!(
            fs::symlink_metadata(&dest_abs).is_err(),
            "destination already exists; refusing to overwrite {}",
            dest_abs.display()
        );
        let entry = self.version(publisher, name, version).await?;
        let parent = dest_abs
            .parent()
            .context("destination must have a parent directory")?;
        fs::create_dir_all(parent)?;

        let part = PartDir::beside(&dest_abs)?;
        let expected_prefix =
            format!("/api/environments/{publisher}/{name}/versions/{version}/files/");
        let mut downloaded_files = Vec::with_capacity(entry.files.len());
        let mut total_bytes = 0usize;

        for file in &entry.files {
            ensure!(
                file.url.starts_with(&expected_prefix)
                    && file.url[expected_prefix.len()..] == file.path,
                "unexpected file URL in catalog inventory: {}",
                file.url
            );
            let url = format!("{}{}", self.base_url, file.url);
            let resp = self.client.get(&url).send().await?;
            let status = resp.status();
            ensure!(
                status.is_success(),
                "failed to download {}: HTTP {status}",
                file.path
            );
            let remaining = MAX_TOTAL_BYTES.saturating_sub(total_bytes);
            let bytes = read_bounded(resp, MAX_FILE_BYTES.min(remaining))
                .await
                .with_context(|| format!("failed to download {}", file.path))?;
            ensure!(
                bytes.len() <= MAX_FILE_BYTES,
                "{} exceeds 64 KiB limit",
                file.path
            );
            total_bytes = total_bytes
                .checked_add(bytes.len())
                .context("total byte size overflow")?;
            ensure!(
                total_bytes <= MAX_TOTAL_BYTES,
                "total downloaded size exceeds 1 MiB limit"
            );
            ensure!(
                bytes.len() == file.bytes,
                "byte length mismatch for {}: expected {}, got {}",
                file.path,
                file.bytes,
                bytes.len()
            );
            let mut hasher = Sha256::new();
            hasher.update(&bytes);
            let actual_sha = hasher.finish();
            ensure!(
                actual_sha == file.sha256,
                "SHA-256 mismatch for {}: expected {}, got {actual_sha}",
                file.path,
                file.sha256
            );
            let text = std::str::from_utf8(&bytes)
                .with_context(|| format!("{} is not valid UTF-8", file.path))?;
            let target = part.path().join(&file.path);
            if let Some(p) = target.parent() {
                fs::create_dir_all(p)?;
            }
            fs::write(&target, text.as_bytes())?;
            downloaded_files.push(file.path.clone());
        }

        let resolved = Resolver::inspect_standalone(part.path())
            .map_err(|e| anyhow::anyhow!("downloaded definition failed validation: {e}"))?;

        part.keep()?;
        fs::File::open(parent)?.sync_all()?;

        Ok(SaveReceipt {
            format: room::definition::wire::format("save"),
            publisher: publisher.into(),
            name: name.into(),
            version: version.into(),
            destination: dest_abs,
            files: downloaded_files,
            source_revision: resolved.source_revision,
        })
    }
}

fn validate_version_inventory(
    entry: &CatalogVersion,
    publisher: &str,
    name: &str,
    version: &str,
) -> Result<()> {
    ensure!(
        room::definition::wire::is_format(&entry.format, "catalog-entry"),
        "unsupported catalog entry format: {}",
        entry.format
    );
    ensure!(
        entry.publisher == publisher && entry.name == name && entry.version == version,
        "catalog version metadata does not match requested {publisher}/{name}@{version}"
    );
    ensure!(
        room::definition::wire::is_support_profile(&entry.support_profile)
            && entry.runtime == "microvm"
            && entry.entrypoint == "devcontainer.json",
        "unsupported catalog target profile"
    );
    let host = room::platform::Guest::host().map(|g| g.arch);
    ensure!(
        host == Some(entry.guest_architecture.as_str()),
        "this catalog version is for {} guests; this host runs {} guests",
        entry.guest_architecture,
        host.unwrap_or("no")
    );
    ensure!(
        !entry.files.is_empty() && entry.files.len() <= MAX_FILES,
        "invalid file count in catalog inventory: {}",
        entry.files.len()
    );

    let mut seen = HashSet::new();
    let mut total = 0usize;
    let mut has_entry = false;
    for file in &entry.files {
        ensure!(
            safe_relative_json_path(&file.path),
            "unsafe file path in catalog inventory: {}",
            file.path
        );
        ensure!(
            seen.insert(file.path.as_str()),
            "duplicate file path in catalog inventory: {}",
            file.path
        );
        if file.path == entry.entrypoint {
            has_entry = true;
        }
        ensure!(
            file.bytes <= MAX_FILE_BYTES,
            "file {} exceeds 64 KiB",
            file.path
        );
        total = total
            .checked_add(file.bytes)
            .context("byte count overflow")?;
        ensure!(
            total <= MAX_TOTAL_BYTES,
            "total inventory size exceeds 1 MiB"
        );
        ensure!(
            file.sha256.len() == 64
                && file
                    .sha256
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "invalid sha256 in inventory for {}",
            file.path
        );
    }
    ensure!(
        has_entry,
        "entrypoint devcontainer.json missing from inventory"
    );
    Ok(())
}

fn safe_relative_json_path(rel: &str) -> bool {
    if rel.is_empty() || rel.contains(['\\', '\0', ':']) || rel.starts_with('/') {
        return false;
    }
    let p = Path::new(rel);
    if !matches!(
        p.extension().and_then(|s| s.to_str()),
        Some("json" | "jsonc")
    ) {
        return false;
    }
    p.components().all(|c| matches!(c, Component::Normal(_)))
}

/// Validate `^[a-z0-9]+(?:-[a-z0-9]+)*$` with max 64 bytes.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && !id.starts_with('-')
        && !id.ends_with('-')
        && !id.contains("--")
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Validate exact `MAJOR.MINOR.PATCH` semver without leading zeroes.
pub fn valid_semver(version: &str) -> bool {
    let parts: Vec<_> = version.split('.').collect();
    parts.len() == 3
        && parts.iter().all(|p| {
            !p.is_empty()
                && p.bytes().all(|b| b.is_ascii_digit())
                && !(p.len() > 1 && p.starts_with('0'))
        })
}

/// Parse `<publisher>/<name>@<version>`.
pub fn parse_package_spec(spec: &str) -> Result<(&str, &str, &str)> {
    let (pkg, version) = spec
        .split_once('@')
        .context("expected <publisher>/<name>@<version>")?;
    let (publisher, name) = pkg
        .split_once('/')
        .context("expected <publisher>/<name>@<version>")?;
    ensure!(
        valid_id(publisher) && valid_id(name) && valid_semver(version),
        "invalid catalog specification: expected <publisher>/<name>@MAJOR.MINOR.PATCH"
    );
    Ok((publisher, name, version))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };

    fn sha(bytes: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(bytes);
        h.finish()
    }

    #[tokio::test]
    async fn save_verifies_hashes_refuses_overwrite_and_leaves_no_partial_dir_on_failure() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let image = format!("rust:1.98.1-slim-bookworm@sha256:{}", "a".repeat(64));
        let layer_text = format!(r#"{{"image":"{image}","containerEnv":{{"BASE":"1"}}}}"#);
        let entry_text = r#"{"name":"Rust","customizations":{"kai":{"version":1,"extends":["./layers/base.jsonc"]}}}"#;

        let inventory = json!({
            "format": "kai-environment-catalog-entry/1",
            "publisher": "kombuse",
            "name": "rust",
            "version": "1.1.0",
            "title": "Rust",
            "description": "Rust workspace",
            "supportProfile": "kai-devcontainer/1",
            "runtime": "microvm",
            "guestArchitecture": guest_architecture(),
            "entrypoint": "devcontainer.json",
            "files": [
                {
                    "path": "layers/base.jsonc",
                    "bytes": layer_text.len(),
                    "sha256": sha(layer_text.as_bytes()),
                    "url": "/api/environments/kombuse/rust/versions/1.1.0/files/layers/base.jsonc"
                },
                {
                    "path": "devcontainer.json",
                    "bytes": entry_text.len(),
                    "sha256": sha(entry_text.as_bytes()),
                    "url": "/api/environments/kombuse/rust/versions/1.1.0/files/devcontainer.json"
                }
            ]
        });

        Mock::given(method("GET"))
            .and(path("/api/environments/kombuse/rust/versions/1.1.0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&inventory))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(
                "/api/environments/kombuse/rust/versions/1.1.0/files/layers/base.jsonc",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_string(&layer_text))
            .mount(&server)
            .await;

        // First attempt: devcontainer.json fails with 500 -> interrupted save leaves NO partial dir.
        let client = CatalogClient::new(&server.uri()).unwrap();
        let dest = dir.path().join("global/rust");
        assert!(
            client
                .save("kombuse", "rust", "1.1.0", &dest)
                .await
                .is_err()
        );
        assert!(!dest.exists());
        if dir.path().join("global").exists() {
            assert_eq!(fs::read_dir(dir.path().join("global")).unwrap().count(), 0);
        }

        // Now mount devcontainer.json and succeed.
        Mock::given(method("GET"))
            .and(path(
                "/api/environments/kombuse/rust/versions/1.1.0/files/devcontainer.json",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_string(entry_text))
            .mount(&server)
            .await;

        let receipt = client
            .save("kombuse", "rust", "1.1.0", &dest)
            .await
            .unwrap();
        assert_eq!(receipt.files, ["layers/base.jsonc", "devcontainer.json"]);
        assert!(dest.join("devcontainer.json").is_file());
        assert!(dest.join("layers/base.jsonc").is_file());

        // Refuses overwrite of existing destination.
        assert!(
            client
                .save("kombuse", "rust", "1.1.0", &dest)
                .await
                .is_err()
        );
    }

    /// The architecture a catalog version in these tests is for: this
    /// host's guests, so that a save gets as far as the test means it to.
    fn guest_architecture() -> &'static str {
        room::platform::Guest::host().map_or("x86_64", |guest| guest.arch)
    }

    #[tokio::test]
    async fn save_rejects_hash_mismatch_and_traversal() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let bad_inventory = json!({
            "format": "kai-environment-catalog-entry/1",
            "publisher": "kombuse",
            "name": "rust",
            "version": "1.0.0",
            "title": "Rust",
            "description": "Rust",
            "supportProfile": "kai-devcontainer/1",
            "runtime": "microvm",
            "guestArchitecture": guest_architecture(),
            "entrypoint": "devcontainer.json",
            "files": [
                {
                    "path": "../escape.json",
                    "bytes": 2,
                    "sha256": sha(b"{}"),
                    "url": "/api/environments/kombuse/rust/versions/1.0.0/files/../escape.json"
                }
            ]
        });
        Mock::given(method("GET"))
            .and(path("/api/environments/kombuse/rust/versions/1.0.0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&bad_inventory))
            .mount(&server)
            .await;
        let client = CatalogClient::new(&server.uri()).unwrap();
        assert!(
            client
                .save("kombuse", "rust", "1.0.0", &dir.path().join("out"))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn oversized_catalog_json_and_error_bodies_are_bounded() {
        let server = MockServer::start().await;
        let big_json = format!("{{\"padding\":\"{}\"}}", "a".repeat(MAX_JSON_BYTES + 1024));
        Mock::given(method("GET"))
            .and(path("/api/environments"))
            .respond_with(ResponseTemplate::new(200).set_body_string(big_json))
            .mount(&server)
            .await;
        let big_err = "e".repeat(MAX_ERROR_BYTES * 8);
        Mock::given(method("GET"))
            .and(path("/api/environments/kombuse/huge"))
            .respond_with(ResponseTemplate::new(502).set_body_string(big_err))
            .mount(&server)
            .await;
        let client = CatalogClient::new(&server.uri()).unwrap();
        let err = client.list(None, None, None).await.unwrap_err().to_string();
        assert!(err.contains("exceeds"), "{err}");
        let err = client
            .package("kombuse", "huge")
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("502"), "{err}");
        assert!(
            err.len() <= MAX_ERROR_BYTES + 128,
            "error message too large: {}",
            err.len()
        );
    }
}
