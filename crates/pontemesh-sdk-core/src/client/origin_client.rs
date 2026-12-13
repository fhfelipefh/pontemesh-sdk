use std::collections::HashMap;
use std::sync::Mutex;

use serde_json::json;

use crate::contracts::{
    AccessPackage, AuthorizedSource, CreateAccessPackageRequest, Manifest, SourceType,
};
use crate::download::sync_object::source_type_name;
use crate::errors::PontemeshError;
use crate::p2p::{PeerAnnouncement, PeerAuthorizationCheck, PeerAuthorizer};
use crate::release::{SoftwareUpdateInfo, UpdateCheckRequest};

use std::path::PathBuf;
use std::time::Duration;

pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_ORIGIN_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_FRAGMENT_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone)]
pub struct PontemeshClientConfig {
    pub origin_url: String,
    pub application_token: String,
    pub p2p: crate::p2p::P2pConfig,
    pub suspended: bool,
    pub allowed_directories: Vec<PathBuf>,
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
}

impl Default for PontemeshClientConfig {
    fn default() -> Self {
        Self {
            origin_url: String::new(),
            application_token: String::new(),
            p2p: crate::p2p::P2pConfig::default(),
            suspended: false,
            allowed_directories: Vec::new(),
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            request_timeout: DEFAULT_ORIGIN_TIMEOUT,
        }
    }
}

impl PontemeshClientConfig {
    pub fn new(origin_url: impl Into<String>, application_token: impl Into<String>) -> Self {
        Self {
            origin_url: origin_url.into(),
            application_token: application_token.into(),
            p2p: crate::p2p::P2pConfig::default(),
            suspended: false,
            allowed_directories: Vec::new(),
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            request_timeout: DEFAULT_ORIGIN_TIMEOUT,
        }
    }

    pub fn with_timeouts(mut self, connect_timeout: Duration, request_timeout: Duration) -> Self {
        self.connect_timeout = connect_timeout;
        self.request_timeout = request_timeout;
        self
    }

    pub fn with_p2p(mut self, p2p: crate::p2p::P2pConfig) -> Self {
        self.p2p = p2p;
        self
    }

    pub fn with_suspended(mut self, suspended: bool) -> Self {
        self.suspended = suspended;
        self
    }

    pub fn with_allowed_directories<I, P>(mut self, dirs: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: Into<PathBuf>,
    {
        self.allowed_directories = dirs.into_iter().map(Into::into).collect();
        self
    }

    pub fn add_allowed_directory(mut self, dir: impl Into<PathBuf>) -> Self {
        self.allowed_directories.push(dir.into());
        self
    }
}

pub trait OriginClient: Send + Sync {
    fn create_access_package(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<AccessPackage, PontemeshError>;
    fn get_manifest(&self, bucket: &str, key: &str) -> Result<Manifest, PontemeshError>;
    #[allow(clippy::too_many_arguments)]
    fn record_event(
        &self,
        package_id: &str,
        package_token: &str,
        bucket: &str,
        key: &str,
        event_type: &str,
        fragment_index: Option<usize>,
        source_type: Option<&str>,
    ) -> Result<(), PontemeshError>;

    /// Reports what happened to one fragment obtained from `source`.
    fn record_source_event(
        &self,
        package: &AccessPackage,
        event_type: &str,
        fragment_index: usize,
        source: &AuthorizedSource,
    ) -> Result<(), PontemeshError> {
        self.record_event(
            &package.id,
            &package.package_token,
            &package.bucket,
            &package.key,
            event_type,
            Some(fragment_index),
            Some(source_type_name(source.source_type)),
        )
    }

    fn announce_peer_availability(
        &self,
        package: &AccessPackage,
        endpoint: &str,
        available_fragments: &[usize],
    ) -> Result<(), PontemeshError>;

    fn announce_peer_availability_with_peer_id(
        &self,
        package: &AccessPackage,
        _peer_id: &str,
        endpoint: &str,
        available_fragments: &[usize],
    ) -> Result<(), PontemeshError> {
        self.announce_peer_availability(package, endpoint, available_fragments)
    }

    fn check_software_update(
        &self,
        request: &UpdateCheckRequest,
    ) -> Result<Option<SoftwareUpdateInfo>, PontemeshError> {
        let _ = request;
        Err(PontemeshError::OriginRequestFailed(
            "check_software_update not implemented for this client".to_string(),
        ))
    }

    fn clear_memory_cache(&self) {}
}

pub struct HttpOriginClient {
    origin_url: String,
    application_token: String,
    http: reqwest::blocking::Client,
    manifest_cache: Mutex<HashMap<(String, String), Manifest>>,
}

impl HttpOriginClient {
    pub fn new(config: PontemeshClientConfig) -> Self {
        let connect_timeout = if config.connect_timeout.is_zero() {
            DEFAULT_CONNECT_TIMEOUT
        } else {
            config.connect_timeout
        };
        let request_timeout = if config.request_timeout.is_zero() {
            DEFAULT_ORIGIN_TIMEOUT
        } else {
            config.request_timeout
        };
        Self {
            origin_url: config.origin_url.trim_end_matches('/').to_string(),
            application_token: config.application_token,
            http: reqwest::blocking::Client::builder()
                .no_proxy()
                .connect_timeout(connect_timeout)
                .timeout(request_timeout)
                .build()
                .expect("build HTTP client"),
            manifest_cache: Mutex::new(HashMap::new()),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}/{}", self.origin_url, path.trim_start_matches('/'))
    }

    fn normalize_origin_sources(&self, package: &mut AccessPackage) {
        let endpoint = self.url(&format!(
            "/pontemesh/access-packages/{}/objects/{}/{}",
            url_component(&package.id),
            url_component(&package.bucket),
            object_path(&package.key)
        ));
        for source in &mut package.authorized_sources {
            if source.source_type == SourceType::Origin {
                source.endpoint.clone_from(&endpoint);
            }
        }
        if package.fallback.source_type == "ORIGIN" {
            package.fallback.object_endpoint = endpoint;
        }
    }
}

impl PeerAuthorizer for HttpOriginClient {
    fn authorize(&self, check: &PeerAuthorizationCheck) -> Result<(), PontemeshError> {
        let package_id = url_component(&check.package_id);
        let bucket = url_component(&check.bucket);
        let key = object_path(&check.key);
        let response = self
            .http
            .post(self.url(&format!(
                "/pontemesh/access-packages/{package_id}/peer-authorizations/{bucket}/{key}"
            )))
            .bearer_auth(&check.package_token)
            .json(&json!({
                "requesterPackageId": check.requester_package_id,
                "requesterPeerId": check.requester_peer_id,
                "proof": check.proof,
            }))
            .send()
            .map_err(|error| PontemeshError::OriginRequestFailed(error.to_string()))?;
        if !response.status().is_success() {
            return Err(PontemeshError::AccessDenied(format!(
                "Origin refused the peer request with HTTP {}",
                response.status().as_u16()
            )));
        }
        Ok(())
    }
}

impl HttpOriginClient {
    #[allow(clippy::too_many_arguments)]
    fn post_fragment_event(
        &self,
        package_id: &str,
        package_token: &str,
        bucket: &str,
        key: &str,
        event_type: &str,
        fragment_index: usize,
        source_type: &str,
        peer_availability_id: Option<&str>,
    ) -> Result<(), PontemeshError> {
        let manifest = {
            let cached = self
                .manifest_cache
                .lock()
                .ok()
                .and_then(|cache| cache.get(&(bucket.to_string(), key.to_string())).cloned());
            match cached {
                Some(manifest) => manifest,
                None => self.get_manifest(bucket, key)?,
            }
        };
        let fragment = manifest
            .fragments
            .iter()
            .find(|fragment| fragment.index == fragment_index)
            .ok_or_else(|| {
                PontemeshError::OriginRequestFailed(format!(
                    "fragment {fragment_index} not found in manifest"
                ))
            })?;
        let (event_type, outcome) = match event_type {
            "FRAGMENT_VALIDATED" => ("FRAGMENT_VALIDATED", "SUCCESS"),
            "SOURCE_FAILED" | "SOURCE_FAILURE" => ("SOURCE_FAILURE", "FAILURE"),
            "FRAGMENT_REJECTED" => ("FRAGMENT_REJECTED", "REJECTED"),
            "FALLBACK_DECISION" => ("FALLBACK_DECISION", "SUCCESS"),
            _ => return Ok(()),
        };
        let mut event = json!({
            "sourceType": source_type,
            "fragmentHash": fragment.sha256,
            "eventType": event_type,
            "fragmentIndex": fragment.index,
            "bytesTransferred": fragment.size_bytes,
            "outcome": outcome,
        });
        if let Some(id) = peer_availability_id {
            event["peerAvailabilityId"] = json!(id);
        }
        let package_id = url_component(package_id);
        let bucket = url_component(bucket);
        let key = object_path(key);
        let response = self
            .http
            .post(self.url(&format!(
                "/pontemesh/access-packages/{package_id}/events/{bucket}/{key}"
            )))
            .bearer_auth(package_token)
            .json(&event)
            .send()
            .map_err(|error| PontemeshError::OriginRequestFailed(error.to_string()))?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().unwrap_or_default();
            return Err(PontemeshError::OriginRequestFailed(format_http_error(
                status.as_u16(),
                &body,
            )));
        }
        Ok(())
    }
}

impl OriginClient for HttpOriginClient {
    fn create_access_package(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<AccessPackage, PontemeshError> {
        let response = self
            .http
            .post(self.url("/pontemesh/access-packages"))
            .bearer_auth(&self.application_token)
            .json(&CreateAccessPackageRequest {
                bucket: bucket.to_string(),
                key: key.to_string(),
            })
            .send()
            .map_err(|error| PontemeshError::OriginRequestFailed(error.to_string()))?;

        if response.status() == reqwest::StatusCode::FORBIDDEN
            || response.status() == reqwest::StatusCode::UNAUTHORIZED
        {
            let status = response.status();
            let body = response.text().unwrap_or_default();
            return Err(PontemeshError::AccessDenied(format_http_error(
                status.as_u16(),
                &body,
            )));
        }
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().unwrap_or_default();
            return Err(PontemeshError::OriginRequestFailed(format_http_error(
                status.as_u16(),
                &body,
            )));
        }
        let mut package: AccessPackage = response
            .json()
            .map_err(|error| PontemeshError::OriginRequestFailed(error.to_string()))?;
        self.normalize_origin_sources(&mut package);
        if let Ok(mut cache) = self.manifest_cache.lock() {
            cache.insert(
                (package.bucket.clone(), package.key.clone()),
                package.manifest.clone(),
            );
        }
        Ok(package)
    }

    fn get_manifest(&self, bucket: &str, key: &str) -> Result<Manifest, PontemeshError> {
        let bucket_enc = url_component(bucket);
        let key_enc = object_path(key);
        let response = self
            .http
            .get(self.url(&format!(
                "/pontemesh/objects/{bucket_enc}/manifest/{key_enc}"
            )))
            .bearer_auth(&self.application_token)
            .send()
            .map_err(|error| PontemeshError::OriginRequestFailed(error.to_string()))?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().unwrap_or_default();
            return Err(PontemeshError::OriginRequestFailed(format_http_error(
                status.as_u16(),
                &body,
            )));
        }
        let manifest: Manifest = response
            .json()
            .map_err(|error| PontemeshError::OriginRequestFailed(error.to_string()))?;
        if let Ok(mut cache) = self.manifest_cache.lock() {
            cache.insert((bucket.to_string(), key.to_string()), manifest.clone());
        }
        Ok(manifest)
    }

    fn record_event(
        &self,
        package_id: &str,
        package_token: &str,
        bucket: &str,
        key: &str,
        event_type: &str,
        fragment_index: Option<usize>,
        source_type: Option<&str>,
    ) -> Result<(), PontemeshError> {
        let Some(fragment_index) = fragment_index else {
            return Ok(());
        };
        let source_type = source_type.unwrap_or("ORIGIN");
        // The Origin rejects a peer event without the id of the peer source,
        // which only record_source_event has.
        if source_type == "PEER" {
            return Ok(());
        }
        self.post_fragment_event(
            package_id,
            package_token,
            bucket,
            key,
            event_type,
            fragment_index,
            source_type,
            None,
        )
    }

    fn record_source_event(
        &self,
        package: &AccessPackage,
        event_type: &str,
        fragment_index: usize,
        source: &AuthorizedSource,
    ) -> Result<(), PontemeshError> {
        self.post_fragment_event(
            &package.id,
            &package.package_token,
            &package.bucket,
            &package.key,
            event_type,
            fragment_index,
            source_type_name(source.source_type),
            (source.source_type == SourceType::Peer).then_some(source.id.as_str()),
        )
    }

    fn announce_peer_availability(
        &self,
        package: &AccessPackage,
        endpoint: &str,
        available_fragments: &[usize],
    ) -> Result<(), PontemeshError> {
        let derived_peer_id = endpoint
            .split("/p2p/")
            .nth(1)
            .and_then(|tail| tail.split('/').next())
            .filter(|id| !id.is_empty())
            .unwrap_or("sdk-peer");
        self.announce_peer_availability_with_peer_id(
            package,
            derived_peer_id,
            endpoint,
            available_fragments,
        )
    }

    fn announce_peer_availability_with_peer_id(
        &self,
        package: &AccessPackage,
        peer_id: &str,
        endpoint: &str,
        available_fragments: &[usize],
    ) -> Result<(), PontemeshError> {
        let package_id = url_component(&package.id);
        let bucket = url_component(&package.bucket);
        let key = object_path(&package.key);
        let response = self
            .http
            .post(self.url(&format!(
                "/pontemesh/access-packages/{package_id}/peers/{bucket}/{key}"
            )))
            .bearer_auth(&package.package_token)
            .json(&PeerAnnouncement {
                peer_id: peer_id.to_string(),
                endpoint: endpoint.to_string(),
                available_fragments: available_fragments.to_vec(),
            })
            .send()
            .map_err(|error| PontemeshError::OriginRequestFailed(error.to_string()))?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().unwrap_or_default();
            return Err(PontemeshError::OriginRequestFailed(format_http_error(
                status.as_u16(),
                &body,
            )));
        }
        Ok(())
    }

    fn check_software_update(
        &self,
        request: &UpdateCheckRequest,
    ) -> Result<Option<SoftwareUpdateInfo>, PontemeshError> {
        if request.bucket.trim().is_empty() || request.software_id.trim().is_empty() {
            return Err(PontemeshError::InvalidArgument(
                "bucket and software_id are required for update check".to_string(),
            ));
        }

        let bucket = url_component(request.bucket.trim());
        let software_id = url_component(request.software_id.trim());
        let mut query = Vec::new();
        if let Some(current) = &request.current_version {
            if !current.trim().is_empty() {
                query.push(("current", current.trim()));
            }
        }
        if let Some(channel) = &request.channel {
            if !channel.trim().is_empty() {
                query.push(("channel", channel.trim()));
            }
        }

        let url = self.url(&format!("/pontemesh/updates/{bucket}/{software_id}"));
        let response = self
            .http
            .get(&url)
            .query(&query)
            .bearer_auth(&self.application_token)
            .send()
            .map_err(|error| PontemeshError::OriginRequestFailed(error.to_string()))?;

        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if response.status() == reqwest::StatusCode::FORBIDDEN
            || response.status() == reqwest::StatusCode::UNAUTHORIZED
        {
            let status = response.status();
            let body = response.text().unwrap_or_default();
            return Err(PontemeshError::AccessDenied(format_http_error(
                status.as_u16(),
                &body,
            )));
        }
        if response.status() == reqwest::StatusCode::BAD_REQUEST {
            let status = response.status();
            let body = response.text().unwrap_or_default();
            return Err(PontemeshError::InvalidArgument(format_http_error(
                status.as_u16(),
                &body,
            )));
        }
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().unwrap_or_default();
            return Err(PontemeshError::OriginRequestFailed(format_http_error(
                status.as_u16(),
                &body,
            )));
        }

        let update_info: SoftwareUpdateInfo = response
            .json()
            .map_err(|error| PontemeshError::OriginRequestFailed(error.to_string()))?;
        Ok(Some(update_info))
    }

    fn clear_memory_cache(&self) {
        if let Ok(mut cache) = self.manifest_cache.lock() {
            cache.clear();
        }
    }
}

fn object_path(value: &str) -> String {
    value
        .split('/')
        .map(url_path_segment)
        .collect::<Vec<_>>()
        .join("/")
}

fn url_path_segment(value: &str) -> String {
    if value == "." {
        "%2E".to_string()
    } else if value == ".." {
        "%2E%2E".to_string()
    } else {
        url_component(value)
    }
}

fn url_component(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                encoded.push(byte as char);
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

fn format_http_error(status: u16, body: &str) -> String {
    let body = body.trim();
    if body.is_empty() {
        status.to_string()
    } else {
        format!("{status}: {body}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_path_preserves_segments_and_encodes_components() {
        assert_eq!(
            object_path("objects/full stack/agent.bin"),
            "objects/full%20stack/agent.bin"
        );
    }

    #[test]
    fn object_path_neutralizes_dot_segments() {
        assert_eq!(
            object_path("../admin/./secret token"),
            "%2E%2E/admin/%2E/secret%20token"
        );
    }

    /// Answers one request with 201 and returns it.
    fn accept_one(listener: std::net::TcpListener) -> std::thread::JoinHandle<String> {
        use std::io::{BufRead, BufReader, Read, Write};
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let (mut head, mut length) = (String::new(), 0);
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).expect("header");
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().expect("content length");
                }
                head.push_str(&line);
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).expect("body");
            stream
                .write_all(
                    b"HTTP/1.1 201 Created\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                )
                .expect("response");
            head + &String::from_utf8(body).expect("utf8 body")
        })
    }

    #[test]
    fn source_events_name_the_peer_that_served_the_fragment() {
        for (source_type, sent_id) in [
            (SourceType::Peer, Some("availability-1")),
            (SourceType::Origin, None),
        ] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            let url = format!("http://{}", listener.local_addr().expect("address"));
            let server = accept_one(listener);
            let client = HttpOriginClient::new(PontemeshClientConfig::new(url, "app-token"));
            let manifest: Manifest = serde_json::from_value(json!({
                "manifestId": "m1", "objectId": "o1", "bucket": "b", "key": "k", "version": "1",
                "totalSizeBytes": 4, "contentType": "application/octet-stream",
                "objectHashAlgorithm": "SHA-256", "objectSha256": "0".repeat(64),
                "fragmentSizeBytes": 4, "availabilityState": "AVAILABLE",
                "createdAt": "2026-01-01T00:00:00Z",
                "fragments": [{
                    "fragmentId": "f0", "index": 0, "byteRangeStart": 0, "byteRangeEnd": 3,
                    "sizeBytes": 4, "hashAlgorithm": "SHA-256", "sha256": "a".repeat(64),
                    "priority": "NORMAL", "fallbackRangeHeader": "bytes=0-3",
                }],
            }))
            .expect("manifest");
            client
                .manifest_cache
                .lock()
                .expect("cache")
                .insert(("b".to_string(), "k".to_string()), manifest.clone());
            let package: AccessPackage = serde_json::from_value(json!({
                "id": "p1", "packageToken": "package-token", "bucket": "b", "key": "k",
                "version": "1", "manifestId": "m1", "expiresAt": "2099-01-01T00:00:00Z",
                "scope": [], "authorizedSources": [], "sourceSelection": {},
                "fallback": serde_json::to_value(crate::contracts::FallbackContract::default())
                    .expect("fallback"),
                "manifest": manifest,
            }))
            .expect("package");
            let source: AuthorizedSource = serde_json::from_value(json!({
                "id": "availability-1", "sourceType": source_type, "endpoint": "e",
                "priority": 1, "expiresAt": "2099-01-01T00:00:00Z", "availableFragments": [0],
            }))
            .expect("source");

            client
                .record_source_event(&package, "FRAGMENT_VALIDATED", 0, &source)
                .expect("event accepted");

            let request = server.join().expect("server");
            assert!(request.contains("/pontemesh/access-packages/p1/events/b/k"));
            let body: serde_json::Value =
                serde_json::from_str(&request[request.find('{').expect("json body")..])
                    .expect("json");
            assert_eq!(body["sourceType"], source_type_name(source_type));
            assert_eq!(body["peerAvailabilityId"].as_str(), sent_id);
            assert_eq!(body["bytesTransferred"], 4);
        }
    }
}
