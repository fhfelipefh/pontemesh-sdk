use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use futures::prelude::*;
use libp2p::request_response::{
    Config as RequestResponseConfig, Event as RequestResponseEvent,
    Message as RequestResponseMessage, ProtocolSupport, ResponseChannel,
};
use libp2p::swarm::behaviour::toggle::Toggle;
use libp2p::swarm::{NetworkBehaviour, SwarmEvent};
use libp2p::{
    identity, mdns, noise, ping, request_response, yamux, Multiaddr, PeerId, StreamProtocol,
};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc as tokio_mpsc;

use crate::contracts::{
    is_expired_utc, AccessPackage, AuthorizedSource, FragmentDescriptor, Manifest, SourceType,
};
use crate::errors::PontemeshError;
use crate::integrity::sha256_hex;

use super::peer_auth::{peer_proof, PeerAuthorizationCheck, PeerAuthorizer};
use super::peer_protocol::request_nonce;
use super::peer_transport::PeerTransport;

pub const FRAGMENT_PROTOCOL: &str = "/pontemesh/fragment/2";
pub const AVAILABILITY_PROTOCOL: &str = "/pontemesh/availability/1";
pub const LIBP2P_PROTOCOL_VERSION: u16 = 2;
pub const DEFAULT_PEER_TIMEOUT: Duration = Duration::from_millis(1500);
/// How long an Origin approval is reused, so revocation takes at most this long.
const AUTHORIZATION_TTL: Duration = Duration::from_secs(30);
const MAX_AUTHORIZATIONS_IN_FLIGHT: usize = 32;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Libp2pFragmentRequest {
    pub protocol_version: u16,
    pub package_id: String,
    pub bucket: String,
    pub key: String,
    pub manifest_id: String,
    pub fragment_id: String,
    pub fragment_index: usize,
    pub byte_range_start: u64,
    pub byte_range_end: u64,
    pub request_nonce: String,
    /// Proof of possession of the access package, see `peer_proof`.
    pub proof: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Libp2pAvailabilityRequest {
    pub protocol_version: u16,
    pub package_id: String,
    pub manifest_id: String,
    pub request_nonce: String,
    pub proof: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Libp2pAvailabilityResponse {
    pub manifest_id: String,
    pub request_nonce: String,
    /// Bit `i % 8` of byte `i / 8` is set when fragment `i` is held.
    pub bitmap: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Libp2pFragmentResponse {
    pub protocol_version: u16,
    pub package_id: String,
    pub manifest_id: String,
    pub fragment_id: String,
    pub fragment_index: usize,
    pub size_bytes: usize,
    pub sha256: String,
    pub request_nonce: String,
    pub bytes: Vec<u8>,
}

type AvailabilityCodec =
    request_response::cbor::Behaviour<Libp2pAvailabilityRequest, Libp2pAvailabilityResponse>;
type FragmentCodec =
    request_response::cbor::Behaviour<Libp2pFragmentRequest, Libp2pFragmentResponse>;
type AuthorizerSlot = Arc<RwLock<Option<Arc<dyn PeerAuthorizer>>>>;

use behaviour::{FragmentBehaviour, FragmentBehaviourEvent};

/// The mDNS handler never emits events, so newer compilers report the code the
/// derive generates for it as unreachable.
mod behaviour {
    #![allow(unreachable_code)]

    use super::{mdns, ping, AvailabilityCodec, FragmentCodec, NetworkBehaviour, Toggle};

    #[derive(NetworkBehaviour)]
    pub(super) struct FragmentBehaviour {
        pub(super) request_response: FragmentCodec,
        pub(super) availability: AvailabilityCodec,
        /// Finds LAN addresses of peers. Only peers listed by the Origin are
        /// ever dialed, so discovery never adds a source.
        pub(super) mdns: Toggle<mdns::tokio::Behaviour>,
        pub(super) ping: ping::Behaviour,
    }
}

#[derive(Clone)]
struct SharedFragment {
    fragment: FragmentDescriptor,
    bytes: Vec<u8>,
}

/// The serving client's own access package, used to consult the Origin.
#[derive(Clone)]
struct Grant {
    package_id: String,
    package_token: String,
    bucket: String,
    key: String,
    expires_at: String,
}

const MAX_STORED_FRAGMENTS: usize = 10_000;
const MAX_REQUESTS_PER_PEER_PER_WINDOW: u32 = 64;
const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(1);

/// Requester PeerId, requester package, manifest and proof.
type Requester = (PeerId, String, String, String);

#[derive(Default)]
struct PeerStore {
    fragments: HashMap<(String, usize), SharedFragment>,
    grants: HashMap<String, Grant>,
    approved: HashMap<Requester, Instant>,
    in_flight: usize,
    peer_request_counters: HashMap<PeerId, (u32, Instant)>,
}

impl PeerStore {
    fn available(&self, manifest_id: &str) -> Vec<usize> {
        let mut indexes: Vec<usize> = self
            .fragments
            .keys()
            .filter(|(manifest, _)| manifest == manifest_id)
            .map(|(_, index)| *index)
            .collect();
        indexes.sort_unstable();
        indexes
    }

    fn check_and_increment_rate_limit(&mut self, peer_id: PeerId) -> bool {
        let now = Instant::now();
        if self.peer_request_counters.len() > 1024 {
            self.peer_request_counters
                .retain(|_, (_, ts)| now.duration_since(*ts) <= RATE_LIMIT_WINDOW);
        }

        let entry = self
            .peer_request_counters
            .entry(peer_id)
            .or_insert((0, now));
        if now.duration_since(entry.1) > RATE_LIMIT_WINDOW {
            *entry = (1, now);
            true
        } else if entry.0 < MAX_REQUESTS_PER_PEER_PER_WINDOW {
            entry.0 += 1;
            true
        } else {
            false
        }
    }
}

/// An inbound request waiting for authorization.
enum Inbound {
    Fragment(
        Libp2pFragmentRequest,
        ResponseChannel<Libp2pFragmentResponse>,
    ),
    Availability(
        Libp2pAvailabilityRequest,
        ResponseChannel<Libp2pAvailabilityResponse>,
    ),
}

impl Inbound {
    fn requester(&self, peer: PeerId) -> Requester {
        let (package_id, manifest_id, proof) = match self {
            Self::Fragment(request, _) => {
                (&request.package_id, &request.manifest_id, &request.proof)
            }
            Self::Availability(request, _) => {
                (&request.package_id, &request.manifest_id, &request.proof)
            }
        };
        (peer, package_id.clone(), manifest_id.clone(), proof.clone())
    }

    fn protocol_version(&self) -> u16 {
        match self {
            Self::Fragment(request, _) => request.protocol_version,
            Self::Availability(request, _) => request.protocol_version,
        }
    }
}

struct Authorized {
    requester: Requester,
    inbound: Inbound,
    allowed: bool,
}

enum WorkerCommand {
    AddFragment {
        manifest_id: String,
        grant: Grant,
        shared: SharedFragment,
        reply: mpsc::Sender<Result<Vec<usize>, PontemeshError>>,
    },
    Download {
        peer_id: PeerId,
        addr: Multiaddr,
        request: Libp2pFragmentRequest,
        reply: FragmentReply,
    },
    Availability {
        peer_id: PeerId,
        addr: Multiaddr,
        request: Libp2pAvailabilityRequest,
        reply: AvailabilityReply,
    },
    LocalEndpoint {
        reply: mpsc::Sender<Option<String>>,
    },
    Stop,
}

type FragmentReply = mpsc::Sender<Result<(PeerId, Libp2pFragmentResponse), PontemeshError>>;
type PendingRequests = HashMap<request_response::OutboundRequestId, FragmentReply>;
/// `Ok(None)` means the peer does not support fragment maps.
type AvailabilityReply =
    mpsc::Sender<Result<Option<(PeerId, Libp2pAvailabilityResponse)>, PontemeshError>>;
type PendingAvailability = HashMap<request_response::OutboundRequestId, AvailabilityReply>;

pub struct Libp2pTransport {
    peer_id: PeerId,
    command_tx: tokio_mpsc::UnboundedSender<WorkerCommand>,
    handle: Option<JoinHandle<()>>,
    authorizer: AuthorizerSlot,
    timeout_ms: AtomicU64,
}

impl Libp2pTransport {
    pub fn start(
        listen_addrs: &[String],
        announce_addrs: &[String],
    ) -> Result<Self, PontemeshError> {
        let keypair = identity::Keypair::generate_ed25519();
        let peer_id = PeerId::from(keypair.public());
        let listen = parse_multiaddrs(listen_addrs)?;
        let announce = parse_multiaddrs(announce_addrs)?;
        let (command_tx, command_rx) = tokio_mpsc::unbounded_channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let authorizer = AuthorizerSlot::default();
        let slot = authorizer.clone();
        let handle = thread::spawn(move || {
            run_worker(keypair, listen, announce, command_rx, ready_tx, slot)
        });
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(Self {
                peer_id,
                command_tx,
                handle: Some(handle),
                authorizer,
                timeout_ms: AtomicU64::new(DEFAULT_PEER_TIMEOUT.as_millis() as u64),
            }),
            Ok(Err(error)) => {
                let _ = handle.join();
                Err(error)
            }
            Err(_) => Err(PontemeshError::PeerTransportNotEnabled),
        }
    }

    pub fn new() -> Self {
        Self::start(&["/ip4/127.0.0.1/tcp/0".to_string()], &[])
            .expect("start default libp2p transport")
    }

    pub fn endpoint(&self) -> String {
        self.local_endpoint()
            .unwrap_or_else(|| format!("/p2p/{}", self.peer_id))
    }

    /// How long to wait for a peer before moving to the next source.
    pub fn set_peer_timeout(&self, timeout: Duration) {
        self.timeout_ms
            .store(timeout.as_millis().max(1) as u64, Ordering::Relaxed);
    }

    fn peer_timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms.load(Ordering::Relaxed))
    }

    pub fn peer_id_string(&self) -> String {
        self.peer_id.to_string()
    }

    pub fn add_validated_fragment(
        &self,
        package: &AccessPackage,
        manifest: &Manifest,
        fragment: &FragmentDescriptor,
        bytes: &[u8],
    ) -> Result<Vec<usize>, PontemeshError> {
        self.record_validated_fragment(package, manifest, fragment, bytes)?
            .ok_or(PontemeshError::PeerTransportNotEnabled)
    }

    pub fn peer_id(&self) -> PeerId {
        self.peer_id
    }

    pub fn secure_channel(&self) -> &'static str {
        "Noise"
    }

    pub fn multiplexer(&self) -> &'static str {
        "Yamux"
    }

    fn expected_peer_id(source: &AuthorizedSource) -> Option<PeerId> {
        source
            .peer_id
            .as_deref()
            .and_then(|id| id.parse().ok())
            .or_else(|| {
                source
                    .endpoint
                    .split("/p2p/")
                    .nth(1)
                    .and_then(|tail| tail.split('/').next())
                    .and_then(|id| id.parse().ok())
            })
    }

    fn proof_for(&self, package: &AccessPackage, manifest: &Manifest) -> String {
        peer_proof(
            &package.package_token,
            &package.id,
            &self.peer_id.to_string(),
            &manifest.manifest_id,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn validate_response(
        &self,
        source: &AuthorizedSource,
        package: &AccessPackage,
        manifest: &Manifest,
        fragment: &FragmentDescriptor,
        nonce: &str,
        response: &Libp2pFragmentResponse,
        remote_peer: PeerId,
    ) -> Result<(), PontemeshError> {
        let expected = Self::expected_peer_id(source).ok_or_else(|| {
            PontemeshError::AccessDenied("authorized libp2p source is missing PeerId".to_string())
        })?;
        if remote_peer != expected {
            return Err(PontemeshError::AccessDenied(
                "libp2p connection PeerId does not match authorized source".to_string(),
            ));
        }
        if source.source_type != SourceType::Peer
            || source.transport.as_deref() != Some("libp2p")
            || is_expired_utc(&source.expires_at)
        {
            return Err(PontemeshError::AccessDenied(
                "libp2p source is not authorized".to_string(),
            ));
        }
        if response.protocol_version != LIBP2P_PROTOCOL_VERSION
            || response.package_id != package.id
            || response.manifest_id != manifest.manifest_id
            || response.fragment_id != fragment.fragment_id
            || response.fragment_index != fragment.index
            || response.size_bytes != fragment.size_bytes
            || response.request_nonce != nonce
        {
            return Err(PontemeshError::HashMismatch(
                "libp2p fragment response metadata mismatch".to_string(),
            ));
        }
        if response.bytes.len() != response.size_bytes
            || sha256_hex(&response.bytes) != response.sha256
            || !response.sha256.eq_ignore_ascii_case(&fragment.sha256)
        {
            return Err(PontemeshError::HashMismatch(
                "libp2p fragment hash mismatch".to_string(),
            ));
        }
        Ok(())
    }
}

impl Default for Libp2pTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Libp2pTransport {
    fn drop(&mut self) {
        let _ = self.command_tx.send(WorkerCommand::Stop);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl PeerTransport for Libp2pTransport {
    fn can_handle(&self, source: &AuthorizedSource) -> bool {
        source.source_type == SourceType::Peer
            && source.transport.as_deref() == Some("libp2p")
            && !is_expired_utc(&source.expires_at)
            && Self::expected_peer_id(source).is_some()
            && source_endpoint_to_multiaddr(&source.endpoint).is_some()
    }

    fn download_fragment(
        &self,
        source: &AuthorizedSource,
        package: &AccessPackage,
        manifest: &Manifest,
        fragment: &FragmentDescriptor,
    ) -> Result<Vec<u8>, PontemeshError> {
        if !self.can_handle(source) {
            return Err(PontemeshError::AccessDenied(
                "libp2p peer source is not authorized".to_string(),
            ));
        }
        if !source
            .available_fragments
            .contains(&(fragment.index as i64))
        {
            return Err(PontemeshError::AccessDenied(
                "libp2p peer does not advertise fragment".to_string(),
            ));
        }
        let peer_id = Self::expected_peer_id(source).unwrap();
        let addr = source_endpoint_to_multiaddr(&source.endpoint).unwrap();
        let nonce = request_nonce();
        let request = Libp2pFragmentRequest {
            protocol_version: LIBP2P_PROTOCOL_VERSION,
            proof: self.proof_for(package, manifest),
            package_id: package.id.clone(),
            bucket: manifest.bucket.clone(),
            key: manifest.key.clone(),
            manifest_id: manifest.manifest_id.clone(),
            fragment_id: fragment.fragment_id.clone(),
            fragment_index: fragment.index,
            byte_range_start: fragment.byte_range_start,
            byte_range_end: fragment.byte_range_end,
            request_nonce: nonce.clone(),
        };
        let (reply, rx) = mpsc::channel();
        self.command_tx
            .send(WorkerCommand::Download {
                peer_id,
                addr,
                request,
                reply,
            })
            .map_err(|_| PontemeshError::PeerTransportNotEnabled)?;
        let (remote_peer, response) = rx
            .recv_timeout(self.peer_timeout())
            .map_err(|_| PontemeshError::NoSourceAvailable)??;
        self.validate_response(
            source,
            package,
            manifest,
            fragment,
            &nonce,
            &response,
            remote_peer,
        )?;
        Ok(response.bytes)
    }

    fn record_validated_fragment(
        &self,
        package: &AccessPackage,
        manifest: &Manifest,
        fragment: &FragmentDescriptor,
        bytes: &[u8],
    ) -> Result<Option<Vec<usize>>, PontemeshError> {
        if !package.source_selection.allow_peer_sharing {
            return Ok(Some(Vec::new()));
        }
        if bytes.len() != fragment.size_bytes {
            return Err(PontemeshError::HashMismatch(
                "shareable fragment size mismatch".to_string(),
            ));
        }
        if !sha256_hex(bytes).eq_ignore_ascii_case(&fragment.sha256) {
            return Err(PontemeshError::HashMismatch(
                "shareable fragment hash mismatch".to_string(),
            ));
        }
        let shared = SharedFragment {
            fragment: fragment.clone(),
            bytes: bytes.to_vec(),
        };
        let grant = Grant {
            package_id: package.id.clone(),
            package_token: package.package_token.clone(),
            bucket: manifest.bucket.clone(),
            key: manifest.key.clone(),
            expires_at: package.expires_at.clone(),
        };
        let (reply, rx) = mpsc::channel();
        self.command_tx
            .send(WorkerCommand::AddFragment {
                manifest_id: manifest.manifest_id.clone(),
                grant,
                shared,
                reply,
            })
            .map_err(|_| PontemeshError::PeerTransportNotEnabled)?;
        rx.recv_timeout(Duration::from_secs(5))
            .map_err(|_| PontemeshError::PeerTransportNotEnabled)?
            .map(Some)
    }

    fn query_availability(
        &self,
        source: &AuthorizedSource,
        package: &AccessPackage,
        manifest: &Manifest,
    ) -> Result<Option<BTreeSet<usize>>, PontemeshError> {
        if !self.can_handle(source) {
            return Err(PontemeshError::AccessDenied(
                "libp2p peer source is not authorized".to_string(),
            ));
        }
        let peer_id = Self::expected_peer_id(source).unwrap();
        let addr = source_endpoint_to_multiaddr(&source.endpoint).unwrap();
        let nonce = request_nonce();
        let request = Libp2pAvailabilityRequest {
            protocol_version: LIBP2P_PROTOCOL_VERSION,
            package_id: package.id.clone(),
            manifest_id: manifest.manifest_id.clone(),
            request_nonce: nonce.clone(),
            proof: self.proof_for(package, manifest),
        };
        let (reply, rx) = mpsc::channel();
        self.command_tx
            .send(WorkerCommand::Availability {
                peer_id,
                addr,
                request,
                reply,
            })
            .map_err(|_| PontemeshError::PeerTransportNotEnabled)?;
        let Some((remote_peer, response)) = rx
            .recv_timeout(self.peer_timeout())
            .map_err(|_| PontemeshError::NoSourceAvailable)??
        else {
            return Ok(None);
        };
        if remote_peer != peer_id
            || response.manifest_id != manifest.manifest_id
            || response.request_nonce != nonce
        {
            return Err(PontemeshError::AccessDenied(
                "libp2p fragment map does not match the request".to_string(),
            ));
        }
        Ok(Some(
            manifest
                .fragments
                .iter()
                .map(|fragment| fragment.index)
                .filter(|index| {
                    response
                        .bitmap
                        .get(index / 8)
                        .is_some_and(|byte| byte & (1 << (index % 8)) != 0)
                })
                .collect(),
        ))
    }

    fn set_authorizer(&self, authorizer: Arc<dyn PeerAuthorizer>) {
        if let Ok(mut slot) = self.authorizer.write() {
            *slot = Some(authorizer);
        }
    }

    fn local_endpoint(&self) -> Option<String> {
        let (reply, rx) = mpsc::channel();
        self.command_tx
            .send(WorkerCommand::LocalEndpoint { reply })
            .ok()?;
        rx.recv_timeout(Duration::from_secs(2)).ok().flatten()
    }

    fn local_peer_id(&self) -> Option<String> {
        Some(self.peer_id_string())
    }
}

fn run_worker(
    keypair: identity::Keypair,
    listen_addrs: Vec<Multiaddr>,
    announce_addrs: Vec<Multiaddr>,
    command_rx: tokio_mpsc::UnboundedReceiver<WorkerCommand>,
    ready_tx: mpsc::Sender<Result<(), PontemeshError>>,
    authorizer: AuthorizerSlot,
) {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let _ = ready_tx.send(Err(PontemeshError::Internal(error.to_string())));
            return;
        }
    };
    runtime.block_on(async move {
        let startup_error_tx = ready_tx.clone();
        let result = run_swarm(
            keypair,
            listen_addrs,
            announce_addrs,
            command_rx,
            ready_tx,
            authorizer,
        )
        .await;
        if let Err(error) = result {
            let _ = startup_error_tx.send(Err(error));
        }
    });
}

async fn run_swarm(
    keypair: identity::Keypair,
    listen_addrs: Vec<Multiaddr>,
    announce_addrs: Vec<Multiaddr>,
    mut command_rx: tokio_mpsc::UnboundedReceiver<WorkerCommand>,
    ready_tx: mpsc::Sender<Result<(), PontemeshError>>,
    authorizer: AuthorizerSlot,
) -> Result<(), PontemeshError> {
    let local_peer_id = PeerId::from(keypair.public());
    let listen = if listen_addrs.is_empty() {
        vec!["/ip4/127.0.0.1/tcp/0".parse().unwrap()]
    } else {
        listen_addrs
    };
    let reaches_lan = listen.iter().any(|addr| !is_loopback(addr));
    let mut swarm = libp2p::SwarmBuilder::with_existing_identity(keypair)
        .with_tokio()
        .with_tcp(
            Default::default(),
            noise::Config::new,
            yamux::Config::default,
        )
        .map_err(|error| PontemeshError::Internal(error_message(error)))?
        .with_behaviour(|_| {
            let fragments = [(
                StreamProtocol::new(FRAGMENT_PROTOCOL),
                ProtocolSupport::Full,
            )];
            let maps = [(
                StreamProtocol::new(AVAILABILITY_PROTOCOL),
                ProtocolSupport::Full,
            )];
            let config =
                RequestResponseConfig::default().with_request_timeout(Duration::from_secs(10));
            // A host without multicast keeps working with Origin addresses.
            let mdns = reaches_lan
                .then(|| mdns::tokio::Behaviour::new(mdns::Config::default(), local_peer_id).ok())
                .flatten();
            FragmentBehaviour {
                request_response: request_response::cbor::Behaviour::new(fragments, config.clone()),
                availability: request_response::cbor::Behaviour::new(maps, config),
                mdns: mdns.into(),
                ping: ping::Behaviour::default(),
            }
        })
        .unwrap_or_else(|never| match never {})
        .with_swarm_config(|config| config.with_idle_connection_timeout(Duration::from_secs(30)))
        .build();

    for addr in listen {
        swarm
            .listen_on(addr)
            .map_err(|error| PontemeshError::Internal(error_message(error)))?;
    }

    let mut store = PeerStore::default();
    let mut listen_endpoint: Option<Multiaddr> = None;
    let mut pending: PendingRequests = HashMap::new();
    let mut pending_maps: PendingAvailability = HashMap::new();
    let mut ready_tx = Some(ready_tx);
    let (authorized_tx, mut authorized_rx) = tokio_mpsc::unbounded_channel::<Authorized>();

    loop {
        tokio::select! {
            command = command_rx.recv() => match command {
                Some(WorkerCommand::AddFragment { manifest_id, grant, shared, reply }) => {
                    let key = (manifest_id.clone(), shared.fragment.index);
                    store.grants.insert(manifest_id.clone(), grant);
                    if store.fragments.len() < MAX_STORED_FRAGMENTS
                        || store.fragments.contains_key(&key)
                    {
                        store.fragments.insert(key, shared);
                    }
                    let _ = reply.send(Ok(store.available(&manifest_id)));
                }
                Some(WorkerCommand::Download { peer_id, addr, request, reply }) => {
                    swarm.add_peer_address(peer_id, addr);
                    let id = swarm.behaviour_mut().request_response.send_request(&peer_id, request);
                    pending.insert(id, reply);
                }
                Some(WorkerCommand::Availability { peer_id, addr, request, reply }) => {
                    swarm.add_peer_address(peer_id, addr);
                    let id = swarm.behaviour_mut().availability.send_request(&peer_id, request);
                    pending_maps.insert(id, reply);
                }
                Some(WorkerCommand::LocalEndpoint { reply }) => {
                    let address = announce_addrs.last().or(listen_endpoint.as_ref());
                    let _ = reply.send(address.map(|addr| with_peer_id(addr, local_peer_id)));
                }
                Some(WorkerCommand::Stop) | None => return Ok(()),
            },
            Some(done) = authorized_rx.recv() => {
                store.in_flight -= 1;
                if done.allowed {
                    store.approved.insert(done.requester, Instant::now());
                    respond(swarm.behaviour_mut(), &store, done.inbound);
                }
            }
            event = swarm.select_next_some() => match event {
                SwarmEvent::NewListenAddr { address, .. } => {
                    // A LAN address is worth more to others than loopback.
                    if listen_endpoint.as_ref().is_none_or(is_loopback) {
                        listen_endpoint = Some(address);
                    }
                    if let Some(tx) = ready_tx.take() {
                        let _ = tx.send(Ok(()));
                    }
                }
                SwarmEvent::Behaviour(FragmentBehaviourEvent::RequestResponse(event)) => match event {
                    RequestResponseEvent::Message { peer, message, .. } => match message {
                        RequestResponseMessage::Request { request, channel, .. } => {
                            let inbound = Inbound::Fragment(request, channel);
                            admit(swarm.behaviour_mut(), &mut store, &authorizer, &authorized_tx, peer, inbound);
                        }
                        RequestResponseMessage::Response { request_id, response } => {
                            if let Some(reply) = pending.remove(&request_id) {
                                let _ = reply.send(Ok((peer, response)));
                            }
                        }
                    },
                    RequestResponseEvent::OutboundFailure { request_id, error, .. } => {
                        if let Some(reply) = pending.remove(&request_id) {
                            let _ = reply.send(Err(outbound_error(error)));
                        }
                    }
                    _ => {}
                },
                SwarmEvent::Behaviour(FragmentBehaviourEvent::Availability(event)) => match event {
                    RequestResponseEvent::Message { peer, message, .. } => match message {
                        RequestResponseMessage::Request { request, channel, .. } => {
                            let inbound = Inbound::Availability(request, channel);
                            admit(swarm.behaviour_mut(), &mut store, &authorizer, &authorized_tx, peer, inbound);
                        }
                        RequestResponseMessage::Response { request_id, response } => {
                            if let Some(reply) = pending_maps.remove(&request_id) {
                                let _ = reply.send(Ok(Some((peer, response))));
                            }
                        }
                    },
                    RequestResponseEvent::OutboundFailure { request_id, error, .. } => {
                        if let Some(reply) = pending_maps.remove(&request_id) {
                            let _ = reply.send(match error {
                                request_response::OutboundFailure::UnsupportedProtocols => Ok(None),
                                error => Err(outbound_error(error)),
                            });
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }
    }
}

fn outbound_error(error: request_response::OutboundFailure) -> PontemeshError {
    PontemeshError::Internal(format!("libp2p outbound request failed: {error}"))
}

fn is_loopback(addr: &Multiaddr) -> bool {
    addr.iter().any(|part| match part {
        libp2p::multiaddr::Protocol::Ip4(ip) => ip.is_loopback(),
        libp2p::multiaddr::Protocol::Ip6(ip) => ip.is_loopback(),
        _ => false,
    })
}

fn with_peer_id(addr: &Multiaddr, peer_id: PeerId) -> String {
    addr.clone()
        .with_p2p(peer_id)
        .map(|addr| addr.to_string())
        .unwrap_or_else(|addr| format!("{addr}/p2p/{peer_id}"))
}

fn error_message(error: impl std::fmt::Debug + std::fmt::Display) -> String {
    let message = error.to_string();
    if message.trim().is_empty() {
        format!("{error:?}")
    } else {
        message
    }
}

/// Answers a request only after the Origin approved the requester. Refusals
/// get no answer.
fn admit(
    behaviour: &mut FragmentBehaviour,
    store: &mut PeerStore,
    authorizer: &AuthorizerSlot,
    authorized_tx: &tokio_mpsc::UnboundedSender<Authorized>,
    peer: PeerId,
    inbound: Inbound,
) {
    if !store.check_and_increment_rate_limit(peer)
        || inbound.protocol_version() != LIBP2P_PROTOCOL_VERSION
    {
        return;
    }
    let requester = inbound.requester(peer);
    let Some(grant) = store.grants.get(&requester.2) else {
        return;
    };
    if is_expired_utc(&grant.expires_at) {
        return;
    }
    store
        .approved
        .retain(|_, approved| approved.elapsed() < AUTHORIZATION_TTL);
    if store.approved.contains_key(&requester) {
        respond(behaviour, store, inbound);
        return;
    }
    let Some(authorizer) = authorizer.read().ok().and_then(|slot| slot.clone()) else {
        return;
    };
    if store.in_flight >= MAX_AUTHORIZATIONS_IN_FLIGHT {
        return;
    }
    store.in_flight += 1;
    let check = PeerAuthorizationCheck {
        package_id: grant.package_id.clone(),
        package_token: grant.package_token.clone(),
        bucket: grant.bucket.clone(),
        key: grant.key.clone(),
        manifest_id: requester.2.clone(),
        requester_package_id: requester.1.clone(),
        requester_peer_id: peer.to_string(),
        proof: requester.3.clone(),
    };
    let authorized_tx = authorized_tx.clone();
    thread::spawn(move || {
        let allowed = authorizer.authorize(&check).is_ok();
        let _ = authorized_tx.send(Authorized {
            requester,
            inbound,
            allowed,
        });
    });
}

fn respond(behaviour: &mut FragmentBehaviour, store: &PeerStore, inbound: Inbound) {
    match inbound {
        Inbound::Fragment(request, channel) => {
            if let Ok(response) = handle_fragment_request(&request, store) {
                let _ = behaviour.request_response.send_response(channel, response);
            }
        }
        Inbound::Availability(request, channel) => {
            let indexes = store.available(&request.manifest_id);
            let length = indexes.last().map_or(0, |last| last / 8 + 1);
            let mut bitmap = vec![0u8; length];
            for index in indexes {
                bitmap[index / 8] |= 1 << (index % 8);
            }
            let _ = behaviour.availability.send_response(
                channel,
                Libp2pAvailabilityResponse {
                    manifest_id: request.manifest_id,
                    request_nonce: request.request_nonce,
                    bitmap,
                },
            );
        }
    }
}

fn handle_fragment_request(
    request: &Libp2pFragmentRequest,
    store: &PeerStore,
) -> Result<Libp2pFragmentResponse, PontemeshError> {
    let shared = store
        .fragments
        .get(&(request.manifest_id.clone(), request.fragment_index))
        .ok_or(PontemeshError::NoSourceAvailable)?;
    let grant = store
        .grants
        .get(&request.manifest_id)
        .ok_or(PontemeshError::NoSourceAvailable)?;
    if grant.bucket != request.bucket
        || grant.key != request.key
        || shared.fragment.fragment_id != request.fragment_id
        || shared.fragment.byte_range_start != request.byte_range_start
        || shared.fragment.byte_range_end != request.byte_range_end
        || shared.bytes.len() != shared.fragment.size_bytes
        || !sha256_hex(&shared.bytes).eq_ignore_ascii_case(&shared.fragment.sha256)
    {
        return Err(PontemeshError::AccessDenied(
            "libp2p fragment request does not match validated manifest".to_string(),
        ));
    }
    Ok(Libp2pFragmentResponse {
        protocol_version: LIBP2P_PROTOCOL_VERSION,
        package_id: request.package_id.clone(),
        manifest_id: request.manifest_id.clone(),
        fragment_id: shared.fragment.fragment_id.clone(),
        fragment_index: shared.fragment.index,
        size_bytes: shared.bytes.len(),
        sha256: sha256_hex(&shared.bytes),
        request_nonce: request.request_nonce.clone(),
        bytes: shared.bytes.clone(),
    })
}

fn parse_multiaddrs(addrs: &[String]) -> Result<Vec<Multiaddr>, PontemeshError> {
    addrs
        .iter()
        .map(|addr| {
            addr.parse().map_err(|error| {
                PontemeshError::InvalidArgument(format!("invalid libp2p multiaddr {addr}: {error}"))
            })
        })
        .collect()
}

pub fn source_endpoint_to_multiaddr(endpoint: &str) -> Option<Multiaddr> {
    let without_peer_id = endpoint.split("/p2p/").next().unwrap_or(endpoint);
    without_peer_id.parse::<Multiaddr>().ok().or_else(|| {
        if !without_peer_id.starts_with("peer://") {
            return None;
        }
        let socket = without_peer_id.strip_prefix("peer://")?;
        let (host, port) = socket.rsplit_once(':')?;
        format!("/ip4/{host}/tcp/{port}").parse().ok()
    })
}
