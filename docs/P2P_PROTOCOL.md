# P2P Protocol

The current production P2P protocol is libp2p request-response over authenticated encrypted channels. The SDK uses a real libp2p `PeerId`, Noise secure channel, Yamux multiplexing, and CBOR-framed requests on `/pontemesh/fragment/3` (fragments, with the content as a CBOR byte string) and `/pontemesh/availability/1` (fragment maps).

```text
P2P funcional local: pronto
P2P seguro de produção: pronto
```

Endpoints use:

```text
/ip4/127.0.0.1/tcp/4001/p2p/<peerId>
```

Origin must authorize peers with `authorizedSources[].peerId`, `transport=libp2p`, and a libp2p multiaddr endpoint containing `/p2p/<PeerId>`.

## Request

CBOR payload:

- `protocolVersion`
- `packageId`
- `bucket`
- `key`
- `manifestId`
- `fragmentId`
- `fragmentIndex`
- `byteRangeStart`
- `byteRangeEnd`
- `requestNonce`
- `proof`

## Response

CBOR payload:

- `protocolVersion`
- `packageId`
- `manifestId`
- `fragmentId`
- `fragmentIndex`
- `sizeBytes`
- `sha256`
- `requestNonce`
- `bytes`

## Authorization between clients

Each client holds its own access package. The requester proves possession of it without sending the token:

```text
proof = HMAC-SHA256(key = sha256_hex(packageToken),
  "pontemesh.peer-proof.v1
" packageId "
" requesterPeerId "
" manifestId)
```

The serving peer sends `requesterPackageId`, the PeerId authenticated by Noise and the proof to `POST /pontemesh/access-packages/{ownPackageId}/peer-authorizations/{bucket}/{key}`. The Origin approves only a live package of the same manifest. An approval is reused for 30 seconds, so a revocation takes at most that long to reach a peer. A transport without an authorizer serves nobody.

## Fragment maps

Before using a peer, the downloader asks which fragments it holds (bit `i % 8` of byte `i / 8`). The map only narrows the sources listed by the Origin.

## Local discovery

When listening on a non-loopback address, the transport uses mDNS to learn LAN addresses. It dials only PeerIds listed by the Origin, so discovery never adds a source. The default listen address is loopback: set `listen_addrs` (for example `/ip4/0.0.0.0/tcp/0`) to share across machines.

## Failed peers

A failed peer goes behind every other source for 30 seconds. A peer that sends a wrong hash is not used again in that transfer.

## Manifest integrity

When the manifest carries `merkleRoot`, the SDK checks it against the fragment hashes before downloading. Leaves are the fragment SHA-256 values; a parent is `SHA-256(0x01 || left || right)`; an unpaired node moves up unchanged.

## Limits

- Peer response timeout: 1.5 seconds by default (`P2pConfig::request_timeout`). A 4 MiB fragment needs about 23 Mbps to fit; raise it on slower links.
- libp2p idle connection timeout: 30 seconds.
- Origin and Replica/Edge fallback remains available.

## Validation

Before serving, the peer checks:

- `allowPeerSharing=true`.
- Package is not expired.
- Fragment is locally validated.
- Manifest, bucket, key, fragment id, index, and byte range match.
- Local bytes match the manifest SHA-256.

Before accepting, the downloader checks:

- Source is authorized by Origin.
- `sourceType=PEER`.
- `transport=libp2p`.
- Source is not expired.
- Authenticated remote `PeerId` from the libp2p connection matches the authorized source.
- Protocol version and nonce match.
- Fragment metadata, size, and SHA-256 match the manifest.

No P2P message contains `applicationToken`, `packageToken`, credentials, or local file paths. The `proof` is bound to one PeerId and one manifest.
