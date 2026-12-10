//! Authorization of one client by another that is serving fragments.
//!
//! The requester never sends its package token. It sends a proof bound to its
//! libp2p PeerId, and the serving peer asks the Origin to check it.

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

use crate::errors::PontemeshError;
use crate::integrity::sha256_hex;

/// What a serving peer asks the Origin: may this requester be served?
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerAuthorizationCheck {
    /// Access package of the serving peer.
    pub package_id: String,
    pub package_token: String,
    pub bucket: String,
    pub key: String,
    pub manifest_id: String,
    pub requester_package_id: String,
    /// PeerId authenticated by the secure channel, not a claimed value.
    pub requester_peer_id: String,
    pub proof: String,
}

pub trait PeerAuthorizer: Send + Sync {
    /// `Ok(())` only when the requester may receive fragments of the manifest.
    fn authorize(&self, check: &PeerAuthorizationCheck) -> Result<(), PontemeshError>;
}

/// `HMAC-SHA256(key = SHA-256 hex of the package token, message)`.
pub fn peer_proof(
    package_token: &str,
    package_id: &str,
    peer_id: &str,
    manifest_id: &str,
) -> String {
    let key = sha256_hex(package_token.as_bytes());
    let mut mac =
        Hmac::<Sha256>::new_from_slice(key.as_bytes()).expect("HMAC accepts keys of any size");
    mac.update(
        format!("pontemesh.peer-proof.v1\n{package_id}\n{peer_id}\n{manifest_id}").as_bytes(),
    );
    hex::encode(mac.finalize().into_bytes())
}

#[cfg(test)]
mod tests {
    use super::peer_proof;

    #[test]
    fn matches_the_origin_test_vector() {
        assert_eq!(
            peer_proof("pm_ap_example", "package-b", "12D3peer", "manifest-1"),
            "1fd06ac09d8d1df88d4d997b7b64f601a0a4311c26ebd07ba72104c21d827f9c"
        );
    }
}
