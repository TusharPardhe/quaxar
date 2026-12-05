//! Validator-list peer messages and their relay (rippled
//! `ValidatorList::broadcastBlobs`, `sendValidatorList` and
//! `PeerImp::onValidatorListMessage`).
//!
//! rippled puts the publisher site's TEXT on the wire: `manifest`, `blob` and
//! a blob's `manifest` are the base64 strings, and `signature` is the hex
//! string (`ValidatorList.cpp` `buildValidatorListMessage`, and `applyLists`
//! base64-decodes and hex-decodes what `PeerImp` passes it). These functions
//! carry those bytes unchanged in both directions.

use std::collections::BTreeMap;
use std::sync::Arc;

use basics::base_uint::Uint256;
use overlay::message::wire::ValidatorBlobInfo as WireBlobInfo;
use overlay::{Peer, ProtocolFeature, TmValidatorList, TmValidatorListCollection};
use resource::Charge;
use xrpl_core::HashRouter;

use crate::validator::validator_list::{
    ListDisposition, MAX_MANIFEST_BASE64_BYTES, MAX_SUPPORTED_BLOBS, ValidatorBlobInfo,
    ValidatorListCollectionForBroadcast,
};

/// A peer message field as the text rippled stores. Honest fields are ASCII
/// base64 or hex. A field that is not UTF-8 can never decode, so the lossy
/// conversion only changes data `applyLists` would reject as Invalid anyway.
pub fn wire_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// A received validator-list message after the checks `PeerImp` makes
/// before hashing it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerListIntake {
    /// No blobs, or more than `kMaxSupportedBlobs` (rippled `parseBlobs`
    /// returns none). Charged `kFeeHeavyBurdenPeer` "no blobs".
    NoBlobs,
    /// A collection or blob manifest over `kMaxManifestBase64`. Charged
    /// `kFeeMalformedData` "oversized manifest".
    OversizedManifest,
    /// The text fields to hash and pass to `applyLists`.
    Ready {
        manifest: String,
        version: u32,
        blobs: Vec<ValidatorBlobInfo>,
    },
}

/// Whether a manifest field is longer than `kMaxManifestBase64`. The field is
/// the base64 text, so this measures what rippled measures.
pub fn manifest_oversized<'a>(
    manifest: &[u8],
    mut blob_manifests: impl Iterator<Item = &'a [u8]>,
) -> bool {
    manifest.len() > MAX_MANIFEST_BASE64_BYTES
        || blob_manifests.any(|blob_manifest| blob_manifest.len() > MAX_MANIFEST_BASE64_BYTES)
}

/// A v1 `TMValidatorList` (rippled before 2adffaef72, still spoken by peers
/// on protocol 2.1): one blob, no blob manifest.
pub fn intake_v1(message: &TmValidatorList) -> PeerListIntake {
    if manifest_oversized(&message.manifest, std::iter::empty()) {
        return PeerListIntake::OversizedManifest;
    }
    PeerListIntake::Ready {
        manifest: wire_text(&message.manifest),
        version: message.version,
        blobs: vec![ValidatorBlobInfo {
            blob: wire_text(&message.blob),
            signature: wire_text(&message.signature),
            manifest: None,
        }],
    }
}

/// A `TMValidatorListCollection`, parsed by rippled's `parseBlobs` rules.
pub fn intake_collection(message: &TmValidatorListCollection) -> PeerListIntake {
    if message.blobs.is_empty() || message.blobs.len() > MAX_SUPPORTED_BLOBS {
        return PeerListIntake::NoBlobs;
    }
    if manifest_oversized(
        &message.manifest,
        message
            .blobs
            .iter()
            .filter_map(|blob| blob.manifest.as_deref()),
    ) {
        return PeerListIntake::OversizedManifest;
    }
    PeerListIntake::Ready {
        manifest: wire_text(&message.manifest),
        version: message.version,
        blobs: message
            .blobs
            .iter()
            .map(|blob| ValidatorBlobInfo {
                blob: wire_text(&blob.blob),
                signature: wire_text(&blob.signature),
                manifest: blob.manifest.as_deref().map(wire_text),
            })
            .collect(),
    }
}

/// The charge `PeerImp::onValidatorListMessage` applies for the worst
/// disposition of a received list, with its reason text.
pub fn disposition_charge(worst: ListDisposition) -> Option<(&'static Charge, &'static str)> {
    match worst {
        ListDisposition::Accepted | ListDisposition::Expired | ListDisposition::Pending => None,
        ListDisposition::SameSequence | ListDisposition::KnownSequence => Some((
            &resource::FEE_USELESS_DATA,
            " duplicate (same_sequence or known_sequence)",
        )),
        ListDisposition::Stale => Some((&resource::FEE_INVALID_DATA, "expired")),
        ListDisposition::Untrusted => Some((&resource::FEE_USELESS_DATA, "untrusted")),
        ListDisposition::Invalid => {
            Some((&resource::FEE_INVALID_SIGNATURE, "invalid list disposition"))
        }
        ListDisposition::UnsupportedVersion => Some((&resource::FEE_INVALID_DATA, "version")),
    }
}

/// One built message and the hash recorded for each peer it is sent to
/// (rippled `ValidatorList::MessageWithHash`).
#[derive(Debug, Clone)]
pub struct ListMessage {
    pub message: overlay::Message,
    pub hash: Uint256,
}

fn list_message(payload: overlay::ProtocolPayload) -> ListMessage {
    let hash = protocol::sha512_half(payload.encode_to_vec());
    ListMessage {
        message: overlay::Message::new(overlay::ProtocolMessage::new(payload), None),
        hash,
    }
}

/// rippled 3.2.0 v1 `buildValidatorListMessage`: the current list only, with
/// its own manifest if it has one, as version 1.
pub fn build_v1_message(collection: &ValidatorListCollectionForBroadcast) -> Option<ListMessage> {
    let current = collection.blobs.first()?;
    let manifest = current
        .blob
        .manifest
        .as_deref()
        .unwrap_or(&collection.manifest);
    Some(list_message(overlay::ProtocolPayload::ValidatorList(
        TmValidatorList {
            manifest: manifest.as_bytes().to_vec(),
            blob: current.blob.blob.as_bytes().to_vec(),
            signature: current.blob.signature.as_bytes().to_vec(),
            version: 1,
        },
    )))
}

/// rippled v2 `buildValidatorListMessage`: every list with a sequence above
/// the peer's, split in halves until each part fits `max_message_size`. A
/// single blob that cannot fit is dropped, leaving no message.
pub fn build_v2_messages(
    collection: &ValidatorListCollectionForBroadcast,
    peer_sequence: usize,
    max_message_size: usize,
) -> Vec<ListMessage> {
    let blobs = collection
        .blobs
        .iter()
        .filter(|entry| entry.sequence > peer_sequence)
        .map(|entry| WireBlobInfo {
            manifest: entry
                .blob
                .manifest
                .as_ref()
                .map(|manifest| manifest.as_bytes().to_vec()),
            blob: entry.blob.blob.as_bytes().to_vec(),
            signature: entry.blob.signature.as_bytes().to_vec(),
        })
        .collect::<Vec<_>>();
    if blobs.is_empty() {
        return Vec::new();
    }

    fn build_part(
        version: u32,
        manifest: &[u8],
        blobs: &[WireBlobInfo],
        max_message_size: usize,
        messages: &mut Vec<ListMessage>,
    ) {
        let payload =
            overlay::ProtocolPayload::ValidatorListCollection(TmValidatorListCollection {
                version,
                manifest: manifest.to_vec(),
                blobs: blobs.to_vec(),
            });
        if overlay::HEADER_BYTES.saturating_add(payload.encoded_len()) <= max_message_size {
            messages.push(list_message(payload));
        } else if blobs.len() > 1 {
            let middle = blobs.len() / 2;
            build_part(
                version,
                manifest,
                &blobs[..middle],
                max_message_size,
                messages,
            );
            build_part(
                version,
                manifest,
                &blobs[middle..],
                max_message_size,
                messages,
            );
        }
    }

    let mut messages = Vec::new();
    build_part(
        collection.version.max(2),
        collection.manifest.as_bytes(),
        &blobs,
        max_message_size,
        &mut messages,
    );
    messages
}

/// The message version a peer takes: v2 collections on protocol 2.2 and
/// later, v1 on 2.1, nothing otherwise (rippled 3.2.0 `sendValidatorList`).
/// rippled 3.4.0 2adffaef72 dropped 2.1 and v1; every rippled 3.5.0 peer
/// negotiates 2.2 or later and so always gets v2 here.
fn message_version<P: Peer + ?Sized>(peer: &P) -> Option<u8> {
    if peer.supports_feature(ProtocolFeature::ValidatorList2Propagation) {
        Some(2)
    } else if peer.supports_feature(ProtocolFeature::ValidatorListPropagation) {
        Some(1)
    } else {
        None
    }
}

/// rippled `ValidatorList::sendValidatorList` for one peer. `cache` holds the
/// messages already built for peers in the same position; an empty vector is
/// the placeholder for "built, nothing sendable".
fn send_validator_list<P: Peer + ?Sized>(
    peer: &P,
    peer_sequence: usize,
    collection: &ValidatorListCollectionForBroadcast,
    version: u8,
    cache: &mut Option<Vec<ListMessage>>,
    hash_router: &HashRouter,
) {
    let new_sequence = match version {
        2 if peer_sequence < collection.max_sequence => collection.max_sequence,
        1 => match collection.blobs.first() {
            Some(current) if peer_sequence < current.sequence => current.sequence,
            _ => return,
        },
        _ => return,
    };
    let messages = cache.get_or_insert_with(|| match version {
        2 => build_v2_messages(collection, peer_sequence, overlay::MAXIMUM_MESSAGE_SIZE),
        _ => build_v1_message(collection).into_iter().collect(),
    });
    // Don't send it next time, even when nothing fit in a message.
    peer.set_publisher_list_sequence(collection.publisher_key, new_sequence);
    for message in messages.iter() {
        peer.send(message.message.clone());
        hash_router.add_suppression_peer(message.hash, peer.id());
    }
}

/// rippled `ValidatorList::broadcastBlobs`. One `shouldRelay` decides for
/// every peer and message version; each peer behind the publisher's latest
/// sequence gets the version it negotiated, and every peer considered is
/// added to `hash`'s suppression set, even one that takes no version.
pub fn broadcast_blobs<P: Peer + ?Sized>(
    peers: &[Arc<P>],
    collection: &ValidatorListCollectionForBroadcast,
    hash: Uint256,
    hash_router: &HashRouter,
) {
    let Some(to_skip) = hash_router.should_relay(hash) else {
        return;
    };
    let mut messages1: Option<Vec<ListMessage>> = None;
    let mut messages2: BTreeMap<usize, Option<Vec<ListMessage>>> = BTreeMap::new();
    for peer in peers {
        if to_skip.contains(&peer.id()) {
            continue;
        }
        let peer_sequence = peer
            .publisher_list_sequence(collection.publisher_key)
            .unwrap_or_default();
        if peer_sequence >= collection.max_sequence {
            continue;
        }
        if let Some(version) = message_version(peer.as_ref()) {
            let cache = if version == 2 {
                messages2.entry(peer_sequence).or_default()
            } else {
                &mut messages1
            };
            send_validator_list(
                peer.as_ref(),
                peer_sequence,
                collection,
                version,
                cache,
                hash_router,
            );
        }
        hash_router.add_suppression_peer(hash, peer.id());
    }
}

#[cfg(test)]
mod tests;
