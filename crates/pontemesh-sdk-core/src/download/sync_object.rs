use std::collections::{BTreeSet, HashMap};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Instant;

use crate::client::{OriginClient, SourceClient};
use crate::contracts::{AccessPackage, AuthorizedSource, Manifest, SourceType};
use crate::errors::PontemeshError;
use crate::integrity::{merkle_root, sha256_hex, validate_fragment};
use crate::p2p::PeerTransport;
use crate::storage::{FragmentState, StorageAdapter};
use sha2::{Digest, Sha256};

use super::fallback_coordinator::SourceHealth;
use super::fragment_downloader::download_fragment;
use super::{ProgressMap, SourceSelector};

pub type ProgressCallback<'a> = &'a mut dyn FnMut(u32, u64, u64, &str);
pub type TransferObserver<'a> = &'a mut dyn FnMut(TransferEvent);

#[derive(Debug, Clone, Default)]
pub struct CancellationToken {
    cancelled: Arc<AtomicBool>,
}

impl CancellationToken {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum TransferEvent {
    TransferStarted,
    FragmentDownloadStarted {
        fragment_index: usize,
        source_type: SourceType,
        source_id: String,
    },
    FragmentDownloadFinished {
        fragment_index: usize,
        source_type: SourceType,
        source_id: String,
        duration_ms: u128,
        bytes: u64,
    },
    FragmentValidated {
        fragment_index: usize,
        source_type: SourceType,
        duration_ms: u128,
        bytes: u64,
    },
    FragmentRejected {
        fragment_index: usize,
        source_type: SourceType,
        reason: String,
    },
    FallbackActivated {
        fragment_index: usize,
        source_type: SourceType,
    },
    ObjectAssembled {
        bytes: u64,
    },
    TransferFinished,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TransferSummary {
    pub bytes_from_peer: u64,
    pub bytes_from_replica: u64,
    pub bytes_from_origin: u64,
    pub fragments_from_peer: u64,
    pub fragments_from_replica: u64,
    pub fragments_from_origin: u64,
    pub peer_failures: u64,
    pub peer_hash_failures: u64,
    pub peer_rejected_fragments: u64,
    pub fallback_activations: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncObjectResult {
    pub bytes: Vec<u8>,
    pub summary: TransferSummary,
}

#[derive(Debug, Clone)]
pub struct SyncObjectRequest {
    pub bucket: String,
    pub key: String,
    pub destination: PathBuf,
}

pub fn sync_object(
    origin: &dyn OriginClient,
    source_client: &dyn SourceClient,
    peer: &dyn PeerTransport,
    storage: &mut dyn StorageAdapter,
    request: &SyncObjectRequest,
    progress: Option<ProgressCallback<'_>>,
) -> Result<Vec<u8>, PontemeshError> {
    sync_object_with_summary(origin, source_client, peer, storage, request, progress)
        .map(|result| result.bytes)
}

pub fn sync_object_with_summary(
    origin: &dyn OriginClient,
    source_client: &dyn SourceClient,
    peer: &dyn PeerTransport,
    storage: &mut dyn StorageAdapter,
    request: &SyncObjectRequest,
    progress: Option<ProgressCallback<'_>>,
) -> Result<SyncObjectResult, PontemeshError> {
    sync_object_with_summary_and_observer(
        origin,
        source_client,
        peer,
        storage,
        request,
        progress,
        None,
    )
}

pub fn sync_object_with_summary_and_observer(
    origin: &dyn OriginClient,
    source_client: &dyn SourceClient,
    peer: &dyn PeerTransport,
    storage: &mut dyn StorageAdapter,
    request: &SyncObjectRequest,
    progress: Option<ProgressCallback<'_>>,
    observer: Option<TransferObserver<'_>>,
) -> Result<SyncObjectResult, PontemeshError> {
    sync_object_with_control(
        origin,
        source_client,
        peer,
        storage,
        request,
        progress,
        observer,
        &CancellationToken::default(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn sync_object_with_control(
    origin: &dyn OriginClient,
    source_client: &dyn SourceClient,
    peer: &dyn PeerTransport,
    storage: &mut dyn StorageAdapter,
    request: &SyncObjectRequest,
    progress: Option<ProgressCallback<'_>>,
    observer: Option<TransferObserver<'_>>,
    cancellation: &CancellationToken,
) -> Result<SyncObjectResult, PontemeshError> {
    sync_object_with_control_internal(
        origin,
        source_client,
        peer,
        storage,
        request,
        progress,
        observer,
        cancellation,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn sync_object_with_control_to_writer(
    origin: &dyn OriginClient,
    source_client: &dyn SourceClient,
    peer: &dyn PeerTransport,
    storage: &mut dyn StorageAdapter,
    request: &SyncObjectRequest,
    progress: Option<ProgressCallback<'_>>,
    observer: Option<TransferObserver<'_>>,
    cancellation: &CancellationToken,
    writer: &mut dyn Write,
) -> Result<SyncObjectResult, PontemeshError> {
    sync_object_with_control_internal(
        origin,
        source_client,
        peer,
        storage,
        request,
        progress,
        observer,
        cancellation,
        Some(writer),
    )
}

#[allow(clippy::too_many_arguments)]
fn sync_object_with_control_internal(
    origin: &dyn OriginClient,
    source_client: &dyn SourceClient,
    peer: &dyn PeerTransport,
    storage: &mut dyn StorageAdapter,
    request: &SyncObjectRequest,
    mut progress: Option<ProgressCallback<'_>>,
    mut observer: Option<TransferObserver<'_>>,
    cancellation: &CancellationToken,
    assembly_writer: Option<&mut dyn Write>,
) -> Result<SyncObjectResult, PontemeshError> {
    if request.bucket.trim().is_empty() || request.key.trim().is_empty() {
        return Err(PontemeshError::InvalidArgument(
            "bucket and key are required".to_string(),
        ));
    }
    emit(&mut observer, TransferEvent::TransferStarted);

    let package = origin.create_access_package(&request.bucket, &request.key)?;
    origin.record_event(
        &package.id,
        &package.package_token,
        &request.bucket,
        &request.key,
        "ACCESS_PACKAGE_CREATED",
        None,
        None,
    )?;
    let manifest = origin
        .get_manifest(&request.bucket, &request.key)
        .unwrap_or_else(|_| package.manifest.clone());
    validate_manifest_contract(&package, &manifest)?;
    let selector =
        SourceSelector::new(&package.authorized_sources, &package.source_selection, peer);
    let mut progress_map = ProgressMap::default();
    let mut summary = TransferSummary::default();
    let mut source_health = SourceHealth::default();
    let mut peer_maps: HashMap<String, (Instant, Option<BTreeSet<usize>>)> = HashMap::new();

    let mut fragments = manifest.fragments.clone();
    fragments.sort_by_key(|fragment| fragment.index);
    let object_total_bytes = fragments
        .iter()
        .map(|fragment| fragment.size_bytes as u64)
        .sum();
    for fragment in fragments {
        if cancellation.is_cancelled() {
            return Err(PontemeshError::Cancelled);
        }
        if storage.fragment_state(&manifest, &fragment) == FragmentState::Validated {
            progress_map.mark(fragment.index, fragment.size_bytes as u64);
            if let Some(callback) = progress.as_deref_mut() {
                callback(
                    fragment.index as u32,
                    progress_map.total_bytes_downloaded(),
                    object_total_bytes,
                    "CACHE",
                );
            }
            continue;
        }

        let mut last_error = None;
        let mut fetched = false;
        let candidate_sources = source_health.prioritize(selector.sources_for(&fragment));
        if candidate_sources.is_empty() {
            return Err(PontemeshError::NoSourceAvailable);
        }

        let mut failed_sources = 0_u64;
        for source in candidate_sources {
            if cancellation.is_cancelled() {
                return Err(PontemeshError::Cancelled);
            }
            // Peers exchange fragment maps, which can only narrow what the
            // Origin listed. A map without the fragment is asked again later.
            let advertised = if source.source_type == SourceType::Peer {
                match peer_maps.get(&source.id) {
                    Some((asked, map))
                        if asked.elapsed() < PEER_MAP_TTL
                            || map.as_ref().is_none_or(|map| map.contains(&fragment.index)) =>
                    {
                        Ok(map.clone())
                    }
                    _ => peer
                        .query_availability(&source, &package, &manifest)
                        .inspect(|map| {
                            peer_maps.insert(source.id.clone(), (Instant::now(), map.clone()));
                        }),
                }
            } else {
                Ok(None)
            };
            if matches!(&advertised, Ok(Some(map)) if !map.contains(&fragment.index)) {
                continue;
            }
            emit(
                &mut observer,
                TransferEvent::FragmentDownloadStarted {
                    fragment_index: fragment.index,
                    source_type: source.source_type,
                    source_id: source.id.clone(),
                },
            );
            let download_started = Instant::now();
            match advertised
                .and_then(|_| {
                    download_fragment(&package, source_client, peer, &source, &manifest, &fragment)
                })
                .and_then(|bytes| {
                    emit(
                        &mut observer,
                        TransferEvent::FragmentDownloadFinished {
                            fragment_index: fragment.index,
                            source_type: source.source_type,
                            source_id: source.id.clone(),
                            duration_ms: elapsed_ms_ceil(download_started),
                            bytes: bytes.len() as u64,
                        },
                    );
                    let validation_started = Instant::now();
                    validate_fragment(&fragment, &bytes)?;
                    emit(
                        &mut observer,
                        TransferEvent::FragmentValidated {
                            fragment_index: fragment.index,
                            source_type: source.source_type,
                            duration_ms: elapsed_ms_ceil(validation_started),
                            bytes: bytes.len() as u64,
                        },
                    );
                    Ok(bytes)
                }) {
                Ok(bytes) => {
                    if failed_sources > 0 {
                        summary.fallback_activations += 1;
                        emit(
                            &mut observer,
                            TransferEvent::FallbackActivated {
                                fragment_index: fragment.index,
                                source_type: source.source_type,
                            },
                        );
                    }
                    storage.write_validated_fragment(&manifest, &fragment, &bytes)?;
                    if let Some(available_fragments) =
                        peer.record_validated_fragment(&package, &manifest, &fragment, &bytes)?
                    {
                        if let Some(endpoint) = peer.local_endpoint() {
                            let peer_id = peer
                                .local_peer_id()
                                .or_else(|| {
                                    endpoint
                                        .split("/p2p/")
                                        .nth(1)
                                        .and_then(|tail| tail.split('/').next())
                                        .filter(|id| !id.is_empty())
                                        .map(ToOwned::to_owned)
                                })
                                .unwrap_or_else(|| "sdk-peer".to_string());
                            let _ = origin.announce_peer_availability_with_peer_id(
                                &package,
                                &peer_id,
                                &endpoint,
                                &available_fragments,
                            );
                        }
                    }
                    let _ = origin.record_event(
                        &package.id,
                        &package.package_token,
                        &request.bucket,
                        &request.key,
                        "FRAGMENT_VALIDATED",
                        Some(fragment.index),
                        Some(source_type_name(source.source_type)),
                    );
                    progress_map.mark(fragment.index, bytes.len() as u64);
                    record_summary_success(&mut summary, source.source_type, bytes.len() as u64);
                    if let Some(callback) = progress.as_deref_mut() {
                        callback(
                            fragment.index as u32,
                            progress_map.total_bytes_downloaded(),
                            object_total_bytes,
                            source_type_name(source.source_type),
                        );
                    }
                    last_error = None;
                    fetched = true;
                    break;
                }
                Err(error) => {
                    failed_sources += 1;
                    source_health.record_failure(&source, &error);
                    record_summary_failure(&mut summary, source.source_type, &error);
                    emit(
                        &mut observer,
                        TransferEvent::FragmentRejected {
                            fragment_index: fragment.index,
                            source_type: source.source_type,
                            reason: error.to_string(),
                        },
                    );
                    let _ = origin.record_event(
                        &package.id,
                        &package.package_token,
                        &request.bucket,
                        &request.key,
                        "SOURCE_FAILED",
                        Some(fragment.index),
                        Some(source_type_name(source.source_type)),
                    );
                    last_error = Some(error);
                }
            }
        }

        if !fetched {
            return Err(last_error.unwrap_or(PontemeshError::NoSourceAvailable));
        }
    }

    let (object, object_bytes, digest) = if let Some(writer) = assembly_writer {
        let mut hashing_writer = HashingWriter::new(writer);
        let bytes = storage.assemble_into(&manifest, &mut hashing_writer)?;
        (Vec::new(), bytes, hashing_writer.finish())
    } else {
        let object = storage.assemble(&manifest)?;
        let bytes = object.len() as u64;
        let digest = sha256_hex(&object);
        (object, bytes, digest)
    };
    emit(
        &mut observer,
        TransferEvent::ObjectAssembled {
            bytes: object_bytes,
        },
    );
    if !digest.eq_ignore_ascii_case(&manifest.object_sha256) {
        return Err(PontemeshError::HashMismatch(
            "object sha256 mismatch".to_string(),
        ));
    }
    let _ = origin.record_event(
        &package.id,
        &package.package_token,
        &request.bucket,
        &request.key,
        "OBJECT_SYNCED",
        None,
        None,
    );
    emit(&mut observer, TransferEvent::TransferFinished);
    Ok(SyncObjectResult {
        bytes: object,
        summary,
    })
}

const PEER_MAP_TTL: std::time::Duration = std::time::Duration::from_secs(5);

struct HashingWriter<'a> {
    inner: &'a mut dyn Write,
    hasher: Sha256,
}

impl<'a> HashingWriter<'a> {
    fn new(inner: &'a mut dyn Write) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
        }
    }

    fn finish(self) -> String {
        hex::encode(self.hasher.finalize())
    }
}

impl Write for HashingWriter<'_> {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(buffer)?;
        self.hasher.update(&buffer[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

pub fn source_type_name(source_type: SourceType) -> &'static str {
    match source_type {
        SourceType::Origin => "ORIGIN",
        SourceType::ReplicaEdge => "REPLICA_EDGE",
        SourceType::Peer => "PEER",
    }
}

pub fn order_sources_for_test(sources: &[AuthorizedSource]) -> Vec<SourceType> {
    sources.iter().map(|source| source.source_type).collect()
}

fn record_summary_success(summary: &mut TransferSummary, source_type: SourceType, bytes: u64) {
    match source_type {
        SourceType::Peer => {
            summary.bytes_from_peer += bytes;
            summary.fragments_from_peer += 1;
        }
        SourceType::ReplicaEdge => {
            summary.bytes_from_replica += bytes;
            summary.fragments_from_replica += 1;
        }
        SourceType::Origin => {
            summary.bytes_from_origin += bytes;
            summary.fragments_from_origin += 1;
        }
    }
}

fn record_summary_failure(
    summary: &mut TransferSummary,
    source_type: SourceType,
    error: &PontemeshError,
) {
    if source_type != SourceType::Peer {
        return;
    }
    summary.peer_failures += 1;
    if matches!(error, PontemeshError::HashMismatch(_)) {
        summary.peer_hash_failures += 1;
        summary.peer_rejected_fragments += 1;
    }
}

fn emit(observer: &mut Option<TransferObserver<'_>>, event: TransferEvent) {
    if let Some(callback) = observer.as_deref_mut() {
        callback(event);
    }
}

fn elapsed_ms_ceil(started: Instant) -> u128 {
    let nanos = started.elapsed().as_nanos();
    if nanos == 0 {
        0
    } else {
        nanos.div_ceil(1_000_000)
    }
}

fn validate_manifest_contract(
    package: &AccessPackage,
    manifest: &Manifest,
) -> Result<(), PontemeshError> {
    if manifest.manifest_id != package.manifest_id
        || manifest.bucket != package.bucket
        || manifest.key != package.key
        || manifest.version != package.version
    {
        return Err(PontemeshError::AccessDenied(
            "manifest does not match access package".to_string(),
        ));
    }
    if !is_sha256(&manifest.object_hash_algorithm) {
        return Err(PontemeshError::InvalidArgument(
            "manifest object hash algorithm must be SHA-256".to_string(),
        ));
    }
    if manifest.total_size_bytes < 0 {
        return Err(PontemeshError::InvalidArgument(
            "manifest total size must be non-negative".to_string(),
        ));
    }
    let mut fragments = manifest.fragments.clone();
    fragments.sort_by_key(|fragment| fragment.index);
    let mut next_offset = 0_u64;
    let mut last_index = None;
    for fragment in fragments {
        if last_index == Some(fragment.index) {
            return Err(PontemeshError::InvalidArgument(
                "manifest contains duplicate fragment index".to_string(),
            ));
        }
        last_index = Some(fragment.index);
        if !is_sha256(&fragment.hash_algorithm) {
            return Err(PontemeshError::InvalidArgument(
                "fragment hash algorithm must be SHA-256".to_string(),
            ));
        }
        if fragment.byte_range_start != next_offset {
            return Err(PontemeshError::InvalidArgument(
                "manifest fragment ranges must be contiguous".to_string(),
            ));
        }
        if fragment.byte_range_end < fragment.byte_range_start {
            return Err(PontemeshError::InvalidArgument(
                "manifest fragment range is invalid".to_string(),
            ));
        }
        let range_size = fragment.byte_range_end - fragment.byte_range_start + 1;
        if range_size != fragment.size_bytes as u64 {
            return Err(PontemeshError::InvalidArgument(
                "manifest fragment size does not match byte range".to_string(),
            ));
        }
        next_offset = fragment.byte_range_end + 1;
    }
    if next_offset != manifest.total_size_bytes as u64 {
        return Err(PontemeshError::InvalidArgument(
            "manifest total size does not match fragment ranges".to_string(),
        ));
    }
    if let Some(expected) = &manifest.merkle_root {
        let mut ordered: Vec<_> = manifest.fragments.iter().collect();
        ordered.sort_by_key(|fragment| fragment.index);
        let actual = merkle_root(ordered.iter().map(|fragment| fragment.sha256.as_str()));
        if !actual.is_some_and(|actual| actual.eq_ignore_ascii_case(expected)) {
            return Err(PontemeshError::HashMismatch(
                "manifest Merkle root does not match fragment hashes".to_string(),
            ));
        }
    }
    Ok(())
}

fn is_sha256(value: &str) -> bool {
    value.eq_ignore_ascii_case("SHA-256") || value.eq_ignore_ascii_case("SHA256")
}

#[cfg(test)]
mod tests {
    use super::is_sha256;

    #[test]
    fn accepts_the_server_and_legacy_sha256_spellings() {
        assert!(is_sha256("SHA-256"));
        assert!(is_sha256("sha-256"));
        assert!(is_sha256("SHA256"));
        assert!(!is_sha256("SHA-512"));
    }
}
