//! Two clients, each holding its own access package, as issued by a real Origin.

use std::collections::HashMap;
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pontemesh_sdk_core::client::{OriginClient, SourceClient};
use pontemesh_sdk_core::contracts::*;
use pontemesh_sdk_core::download::{sync_object_with_summary, SyncObjectRequest, TransferSummary};
use pontemesh_sdk_core::errors::PontemeshError;
use pontemesh_sdk_core::integrity::{merkle_root, sha256_hex};
use pontemesh_sdk_core::p2p::{
    peer_proof, Libp2pTransport, PeerAuthorizationCheck, PeerAuthorizer, PeerTransport,
};
use pontemesh_sdk_core::storage::MemoryStorage;

const PAYLOAD: &[u8] = b"aaaabbbbccccdddd";

/// Applies the Origin rule: the proof must match the requester's package token.
#[derive(Default)]
struct IssuedPackages {
    tokens: HashMap<String, String>,
    checks: Mutex<usize>,
}

impl PeerAuthorizer for IssuedPackages {
    fn authorize(&self, check: &PeerAuthorizationCheck) -> Result<(), PontemeshError> {
        *self.checks.lock().unwrap() += 1;
        let denied = || PontemeshError::AccessDenied("not authorized".to_string());
        let token = self
            .tokens
            .get(&check.requester_package_id)
            .ok_or_else(denied)?;
        let expected = peer_proof(
            token,
            &check.requester_package_id,
            &check.requester_peer_id,
            &check.manifest_id,
        );
        (expected == check.proof).then_some(()).ok_or_else(denied)
    }
}

struct Origin(AccessPackage);

impl OriginClient for Origin {
    fn create_access_package(&self, _: &str, _: &str) -> Result<AccessPackage, PontemeshError> {
        Ok(self.0.clone())
    }
    fn get_manifest(&self, _: &str, _: &str) -> Result<Manifest, PontemeshError> {
        Ok(self.0.manifest.clone())
    }
    fn record_event(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
        _: Option<usize>,
        _: Option<&str>,
    ) -> Result<(), PontemeshError> {
        Ok(())
    }
    fn announce_peer_availability(
        &self,
        _: &AccessPackage,
        _: &str,
        _: &[usize],
    ) -> Result<(), PontemeshError> {
        Ok(())
    }
}

struct OriginBytes;

impl SourceClient for OriginBytes {
    fn download_fragment(
        &self,
        _: &AccessPackage,
        _: &AuthorizedSource,
        fragment: &FragmentDescriptor,
    ) -> Result<Vec<u8>, PontemeshError> {
        Ok(bytes_of(fragment))
    }
}

fn bytes_of(fragment: &FragmentDescriptor) -> Vec<u8> {
    PAYLOAD[fragment.byte_range_start as usize..=fragment.byte_range_end as usize].to_vec()
}

fn manifest() -> Manifest {
    manifest_of(PAYLOAD)
}

fn manifest_of(payload: &[u8]) -> Manifest {
    let fragments: Vec<FragmentDescriptor> = payload
        .chunks(4)
        .enumerate()
        .map(|(index, chunk)| FragmentDescriptor {
            index,
            fragment_id: format!("f-{index}"),
            byte_range_start: index as u64 * 4,
            byte_range_end: index as u64 * 4 + 3,
            size_bytes: chunk.len(),
            hash_algorithm: "SHA256".to_string(),
            sha256: sha256_hex(chunk),
            priority: "NORMAL".to_string(),
            fallback_range_header: String::new(),
        })
        .collect();
    Manifest {
        manifest_id: "m".to_string(),
        object_id: "o".to_string(),
        bucket: "b".to_string(),
        key: "k".to_string(),
        version: "1".to_string(),
        total_size_bytes: payload.len() as i64,
        content_type: "application/octet-stream".to_string(),
        object_hash_algorithm: "SHA256".to_string(),
        object_sha256: sha256_hex(payload),
        fragment_size_bytes: 4,
        merkle_root: merkle_root(fragments.iter().map(|f| f.sha256.as_str())),
        fragments,
        availability_state: "AVAILABLE".to_string(),
        created_at: "2026-01-01T00:00:00Z".to_string(),
    }
}

fn source(id: &str, source_type: SourceType, endpoint: String, priority: u8) -> AuthorizedSource {
    let peer_id = endpoint.rsplit_once("/p2p/").map(|(_, id)| id.to_string());
    AuthorizedSource {
        id: id.to_string(),
        source_type,
        transport: peer_id.as_ref().map(|_| "libp2p".to_string()),
        peer_id,
        endpoint,
        priority,
        expires_at: "2099-01-01T00:00:00Z".to_string(),
        available_fragments: (0..4).collect(),
    }
}

fn package(id: &str, peers: &[String]) -> AccessPackage {
    let manifest = manifest();
    let mut sources: Vec<_> = peers
        .iter()
        .enumerate()
        .map(|(i, endpoint)| {
            source(
                &format!("peer-{i}"),
                SourceType::Peer,
                endpoint.clone(),
                i as u8,
            )
        })
        .collect();
    sources.push(source(
        "origin",
        SourceType::Origin,
        "http://o".to_string(),
        9,
    ));
    AccessPackage {
        id: id.to_string(),
        package_token: format!("token-of-{id}"),
        bucket: manifest.bucket.clone(),
        key: manifest.key.clone(),
        version: manifest.version.clone(),
        manifest_id: manifest.manifest_id.clone(),
        expires_at: "2099-01-01T00:00:00Z".to_string(),
        scope: vec!["object:read".to_string()],
        authorized_sources: sources,
        source_selection: SourceSelectionContract::default(),
        fallback: FallbackContract::default(),
        manifest,
    }
}

fn start() -> Libp2pTransport {
    Libp2pTransport::start(&["/ip4/127.0.0.1/tcp/0".to_string()], &[]).expect("start peer")
}

/// A seeder holding the first `held` fragments under its own package.
fn seeder(held: usize, authorizer: Arc<IssuedPackages>) -> Libp2pTransport {
    let peer = start();
    peer.set_authorizer(authorizer);
    let own = package("package-of-the-seeder", &[]);
    for fragment in own.manifest.fragments.iter().take(held) {
        peer.add_validated_fragment(&own, &own.manifest, fragment, &bytes_of(fragment))
            .expect("seed");
    }
    peer
}

fn issued(ids: &[&str]) -> Arc<IssuedPackages> {
    Arc::new(IssuedPackages {
        tokens: ids
            .iter()
            .map(|id| (id.to_string(), format!("token-of-{id}")))
            .collect(),
        checks: Mutex::new(0),
    })
}

fn download(package: AccessPackage) -> Result<TransferSummary, PontemeshError> {
    let result = sync_object_with_summary(
        &Origin(package),
        &OriginBytes,
        &start(),
        &mut MemoryStorage::new(),
        &SyncObjectRequest {
            bucket: "b".to_string(),
            key: "k".to_string(),
            destination: "unused".into(),
        },
        None,
    )?;
    assert_eq!(result.bytes, PAYLOAD);
    Ok(result.summary)
}

#[test]
fn client_with_another_package_is_served_after_one_origin_check() {
    let authorizer = issued(&["package-of-the-downloader"]);
    let peer = seeder(4, authorizer.clone());
    let summary = download(package("package-of-the-downloader", &[peer.endpoint()])).unwrap();
    assert_eq!(summary.fragments_from_peer, 4);
    assert_eq!(*authorizer.checks.lock().unwrap(), 1);
}

#[test]
fn unknown_package_gets_nothing_from_the_peer() {
    let peer = seeder(4, issued(&["somebody-else"]));
    let summary = download(package("revoked-package", &[peer.endpoint()])).unwrap();
    assert_eq!(summary.fragments_from_peer, 0);
    assert_eq!(summary.fragments_from_origin, 4);
}

#[test]
fn fragment_map_skips_requests_for_missing_fragments() {
    let peer = seeder(2, issued(&["downloader"]));
    let summary = download(package("downloader", &[peer.endpoint()])).unwrap();
    assert_eq!(summary.fragments_from_peer, 2);
    assert_eq!(summary.fragments_from_origin, 2);
    assert_eq!(summary.peer_failures, 0);
}

#[test]
fn silent_peer_costs_one_short_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!(
        "/ip4/127.0.0.1/tcp/{}/p2p/{}",
        listener.local_addr().unwrap().port(),
        start().peer_id_string()
    );
    let started = Instant::now();
    let summary = download(package("downloader", &[endpoint])).unwrap();
    assert_eq!(summary.fragments_from_origin, 4);
    assert_eq!(summary.peer_failures, 1);
    assert!(started.elapsed() < Duration::from_secs(4));
}

#[test]
fn manifest_with_wrong_merkle_root_is_rejected() {
    let mut tampered = package("downloader", &[]);
    tampered.manifest.merkle_root = Some("0".repeat(64));
    assert!(matches!(
        download(tampered),
        Err(PontemeshError::HashMismatch(_))
    ));
}

/// A LAN download asks for far more than 64 small fragments in one second.
#[test]
fn one_peer_serves_many_small_fragments_without_dropping_requests() {
    let payload: Vec<u8> = (0..1200u32).map(|i| i as u8).collect();
    let manifest = manifest_of(&payload);
    let seeder = start();
    seeder.set_authorizer(issued(&["downloader"]));
    let mut own = package("package-of-the-seeder", &[]);
    own.manifest = manifest.clone();
    for (fragment, bytes) in manifest.fragments.iter().zip(payload.chunks(4)) {
        seeder
            .add_validated_fragment(&own, &manifest, fragment, bytes)
            .unwrap();
    }
    let mut wanted = package("downloader", &[seeder.endpoint()]);
    wanted.manifest = manifest.clone();
    for source in &mut wanted.authorized_sources {
        source.available_fragments = (0..manifest.fragments.len() as i64).collect();
    }

    let downloader = start();
    let source = wanted.authorized_sources[0].clone();
    for (fragment, bytes) in manifest.fragments.iter().zip(payload.chunks(4)) {
        let received = downloader
            .download_fragment(&source, &wanted, &manifest, fragment)
            .unwrap_or_else(|error| panic!("fragment {}: {error}", fragment.index));
        assert_eq!(received, bytes);
    }
}
