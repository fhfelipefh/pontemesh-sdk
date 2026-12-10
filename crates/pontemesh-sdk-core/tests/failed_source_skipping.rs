//! A source that failed must not be retried first for every following fragment.

use std::collections::HashMap;
use std::sync::Mutex;

use pontemesh_sdk_core::client::{OriginClient, SourceClient};
use pontemesh_sdk_core::contracts::*;
use pontemesh_sdk_core::download::{sync_object_with_summary, SyncObjectRequest};
use pontemesh_sdk_core::errors::PontemeshError;
use pontemesh_sdk_core::integrity::sha256_hex;
use pontemesh_sdk_core::p2p::PeerTransport;
use pontemesh_sdk_core::storage::memory_storage::MemoryStorage;

const PAYLOAD: &[u8] = b"aaaabbbbccccdddd";
const FRAGMENT: usize = 4;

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
        Ok(slice(fragment))
    }
}

/// "dead" never answers, "corrupt" returns wrong bytes, any other peer works.
#[derive(Default)]
struct Peers {
    requests: Mutex<HashMap<String, usize>>,
}

impl PeerTransport for Peers {
    fn can_handle(&self, _: &AuthorizedSource) -> bool {
        true
    }
    fn download_fragment(
        &self,
        source: &AuthorizedSource,
        _: &AccessPackage,
        _: &Manifest,
        fragment: &FragmentDescriptor,
    ) -> Result<Vec<u8>, PontemeshError> {
        *self
            .requests
            .lock()
            .unwrap()
            .entry(source.id.clone())
            .or_default() += 1;
        match source.id.as_str() {
            "dead" => Err(PontemeshError::NoSourceAvailable),
            "corrupt" => Ok(vec![b'x'; fragment.size_bytes]),
            _ => Ok(slice(fragment)),
        }
    }
}

fn slice(fragment: &FragmentDescriptor) -> Vec<u8> {
    PAYLOAD[fragment.byte_range_start as usize..=fragment.byte_range_end as usize].to_vec()
}

fn package(peers: &[&str]) -> AccessPackage {
    let fragments: Vec<FragmentDescriptor> = PAYLOAD
        .chunks(FRAGMENT)
        .enumerate()
        .map(|(index, chunk)| {
            let start = (index * FRAGMENT) as u64;
            let end = start + chunk.len() as u64 - 1;
            FragmentDescriptor {
                index,
                fragment_id: format!("f-{index}"),
                byte_range_start: start,
                byte_range_end: end,
                size_bytes: chunk.len(),
                hash_algorithm: "SHA256".to_string(),
                sha256: sha256_hex(chunk),
                priority: "NORMAL".to_string(),
                fallback_range_header: format!("bytes={start}-{end}"),
            }
        })
        .collect();
    let manifest = Manifest {
        manifest_id: "m".to_string(),
        object_id: "o".to_string(),
        bucket: "b".to_string(),
        key: "k".to_string(),
        version: "1".to_string(),
        total_size_bytes: PAYLOAD.len() as i64,
        content_type: "application/octet-stream".to_string(),
        object_hash_algorithm: "SHA256".to_string(),
        object_sha256: sha256_hex(PAYLOAD),
        fragment_size_bytes: FRAGMENT,
        fragments,
        merkle_root: None,
        availability_state: "AVAILABLE".to_string(),
        created_at: "2026-01-01T00:00:00Z".to_string(),
    };
    let source = |id: &str, source_type: SourceType, priority: u8| AuthorizedSource {
        id: id.to_string(),
        source_type,
        endpoint: String::new(),
        peer_id: None,
        transport: None,
        priority,
        expires_at: "2099-01-01T00:00:00Z".to_string(),
        available_fragments: (0..4).collect(),
    };
    let mut sources: Vec<AuthorizedSource> = peers
        .iter()
        .enumerate()
        .map(|(priority, id)| source(id, SourceType::Peer, priority as u8))
        .collect();
    sources.push(source("origin", SourceType::Origin, 9));
    AccessPackage {
        id: "p".to_string(),
        package_token: "t".to_string(),
        bucket: "b".to_string(),
        key: "k".to_string(),
        version: "1".to_string(),
        manifest_id: "m".to_string(),
        expires_at: "2099-01-01T00:00:00Z".to_string(),
        scope: vec!["read".to_string()],
        authorized_sources: sources,
        source_selection: SourceSelectionContract::default(),
        fallback: FallbackContract::default(),
        manifest,
    }
}

fn sync(peer_ids: &[&str]) -> (TransferCounts, HashMap<String, usize>) {
    let peers = Peers::default();
    let result = sync_object_with_summary(
        &Origin(package(peer_ids)),
        &OriginBytes,
        &peers,
        &mut MemoryStorage::new(),
        &SyncObjectRequest {
            bucket: "b".to_string(),
            key: "k".to_string(),
            destination: "unused".into(),
        },
        None,
    )
    .expect("sync");
    assert_eq!(result.bytes, PAYLOAD);
    let counts = TransferCounts {
        from_peer: result.summary.fragments_from_peer,
        from_origin: result.summary.fragments_from_origin,
    };
    (counts, peers.requests.into_inner().unwrap())
}

struct TransferCounts {
    from_peer: u64,
    from_origin: u64,
}

#[test]
fn dead_peer_is_asked_once_and_the_healthy_peer_serves_the_rest() {
    let (counts, requests) = sync(&["dead", "good"]);
    assert_eq!(requests["dead"], 1);
    assert_eq!(requests["good"], 4);
    assert_eq!(counts.from_peer, 4);
}

#[test]
fn corrupt_peer_is_asked_once_and_origin_serves_the_object() {
    let (counts, requests) = sync(&["corrupt"]);
    assert_eq!(requests["corrupt"], 1);
    assert_eq!(counts.from_origin, 4);
}
