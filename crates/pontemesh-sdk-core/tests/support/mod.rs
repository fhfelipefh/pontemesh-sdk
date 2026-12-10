use std::sync::Arc;

use pontemesh_sdk_core::errors::PontemeshError;
use pontemesh_sdk_core::p2p::{
    Libp2pTransport, PeerAuthorizationCheck, PeerAuthorizer, PeerTransport,
};

struct AllowAll;

impl PeerAuthorizer for AllowAll {
    fn authorize(&self, _: &PeerAuthorizationCheck) -> Result<(), PontemeshError> {
        Ok(())
    }
}

/// A loopback peer that serves anyone, standing in for an approving Origin.
pub fn serving_peer() -> Libp2pTransport {
    let peer =
        Libp2pTransport::start(&["/ip4/127.0.0.1/tcp/0".to_string()], &[]).expect("start peer");
    peer.set_authorizer(Arc::new(AllowAll));
    peer
}
