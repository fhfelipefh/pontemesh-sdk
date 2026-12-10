use crate::contracts::{AccessPackage, AuthorizedSource, FragmentDescriptor, Manifest};
use crate::errors::PontemeshError;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use super::peer_auth::PeerAuthorizer;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum P2pTransportKind {
    Libp2p,
    Disabled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct P2pConfig {
    pub enabled: bool,
    pub required: bool,
    pub transport: P2pTransportKind,
    pub listen_addrs: Vec<String>,
    pub announce_addrs: Vec<String>,
    pub listen_addr: Option<String>,
    pub announce_addr: Option<String>,
    /// How long to wait for a peer before moving to the next source.
    pub request_timeout: Duration,
}

impl Default for P2pConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            required: false,
            transport: P2pTransportKind::Disabled,
            listen_addrs: Vec::new(),
            announce_addrs: Vec::new(),
            listen_addr: None,
            announce_addr: None,
            request_timeout: super::libp2p_transport::DEFAULT_PEER_TIMEOUT,
        }
    }
}

pub trait PeerTransport: Send + Sync {
    fn can_handle(&self, source: &AuthorizedSource) -> bool;

    fn download_fragment(
        &self,
        source: &AuthorizedSource,
        package: &AccessPackage,
        manifest: &Manifest,
        fragment: &FragmentDescriptor,
    ) -> Result<Vec<u8>, PontemeshError>;

    fn record_validated_fragment(
        &self,
        _package: &AccessPackage,
        _manifest: &Manifest,
        _fragment: &FragmentDescriptor,
        _bytes: &[u8],
    ) -> Result<Option<Vec<usize>>, PontemeshError> {
        Ok(None)
    }

    /// Asks a peer which fragments of the manifest it holds. `None` means the
    /// peer cannot tell and the sources listed by the Origin are used as is.
    fn query_availability(
        &self,
        _source: &AuthorizedSource,
        _package: &AccessPackage,
        _manifest: &Manifest,
    ) -> Result<Option<BTreeSet<usize>>, PontemeshError> {
        Ok(None)
    }

    /// Sets who decides whether other clients may be served. A transport
    /// without an authorizer serves nobody.
    fn set_authorizer(&self, _authorizer: Arc<dyn PeerAuthorizer>) {}

    fn local_endpoint(&self) -> Option<String> {
        None
    }

    fn local_peer_id(&self) -> Option<String> {
        None
    }
}
