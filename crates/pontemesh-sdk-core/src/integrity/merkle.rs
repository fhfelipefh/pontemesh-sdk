//! Merkle root over the SHA-256 of every fragment, in manifest order.

use sha2::{Digest, Sha256};

use super::sha256_hex;

/// Leaves are the fragment hashes. A parent is `SHA-256(0x01 || left || right)`
/// and an unpaired node moves up unchanged. An empty object hashes to
/// `SHA-256("")`. The Origin implements the same rule.
///
/// Returns `None` when a leaf is not a SHA-256 digest.
pub fn merkle_root<'a>(fragment_hashes: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut level = fragment_hashes
        .map(|hash| {
            let mut leaf = [0u8; 32];
            hex::decode_to_slice(hash, &mut leaf).ok().map(|_| leaf)
        })
        .collect::<Option<Vec<_>>>()?;
    if level.is_empty() {
        return Some(sha256_hex(&[]));
    }
    while level.len() > 1 {
        level = level
            .chunks(2)
            .map(|pair| match pair {
                [left, right] => {
                    let mut hasher = Sha256::new();
                    hasher.update([1u8]);
                    hasher.update(left);
                    hasher.update(right);
                    hasher.finalize().into()
                }
                _ => pair[0],
            })
            .collect();
    }
    Some(hex::encode(level[0]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_the_origin_test_vector() {
        let hashes = [b"a", b"b", b"c"].map(|value| sha256_hex(value));
        assert_eq!(
            merkle_root(hashes.iter().map(String::as_str)).unwrap(),
            "1394b29c3086a6150915a75bd1ab6c5dd7e461ec0c5e7d31939ae192d08eb59a"
        );
        assert!(merkle_root(["xyz"].into_iter()).is_none());
    }
}
