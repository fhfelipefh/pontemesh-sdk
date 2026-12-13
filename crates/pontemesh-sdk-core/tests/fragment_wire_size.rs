use pontemesh_sdk_core::p2p::Libp2pFragmentResponse;

#[test]
fn fragment_bytes_are_not_expanded_on_the_wire() {
    let size = 1024 * 1024;
    let response = Libp2pFragmentResponse {
        protocol_version: 2,
        package_id: "package".to_string(),
        manifest_id: "manifest".to_string(),
        fragment_id: "fragment".to_string(),
        fragment_index: 0,
        size_bytes: size,
        sha256: "a".repeat(64),
        request_nonce: "nonce".to_string(),
        bytes: (0..=255).cycle().take(size).collect(),
    };

    // The codec libp2p request-response uses for `cbor::Behaviour`.
    let encoded = cbor4ii::serde::to_vec(Vec::new(), &response).expect("encode");
    let decoded: Libp2pFragmentResponse = cbor4ii::serde::from_slice(&encoded).expect("decode");

    assert_eq!(decoded, response);
    assert!(
        encoded.len() < size + 512,
        "{} bytes on the wire for a {size} byte fragment",
        encoded.len()
    );
}
