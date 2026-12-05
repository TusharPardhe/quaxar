//! Synchronous validation ingress, matching rippled's
//! `PeerImp::checkValidation -> NetworkOPsImp::recvValidation` path.
//!
//! A received `TMValidation` is processed directly on the `JtValidationT`/
//! `JtValidationUt` job thread via [`process_validation_inline`]: the
//! signature is verified, the validation is fed into `NetworkOPs`-equivalent
//! ingress (`receive_validation_to_network_ops_with_accept`, which calls
//! `Validations::add` + `updateTrie` and `checkAccept`), and it is relayed per
//! the resulting report.
//!
//! There is deliberately no intermediate event queue or forwarder thread:
//! the overlay invokes the installed validation router synchronously on
//! receipt (`QueuedInbound::on_validation` early-returns once a router is
//! set), so a trusted validation reaches the validation trie before the next
//! consensus `getPrevLedger` read. An earlier design routed validations
//! through a shared `ConsensusEvent` event loop that also handled ledger
//! completion; that extra hop could delay a trusted validation past the
//! consensus query, transiently skewing the preferred ledger and demoting the
//! node out of `full`. Ledger-completion bookkeeping is owned by the
//! acquisition/durable-handoff completion path, not by this module.

use overlay::{Overlay, QueuedValidation};
use protocol::STValidation;

use crate::state::application_root::ApplicationRoot;

/// Process a single received validation inline: verify its signature, feed it
/// into `NetworkOPs`-equivalent ingress
/// (`receive_validation_to_network_ops_with_accept`), and relay it per the
/// resulting report.
///
/// Runs synchronously on the validation job thread, matching rippled
/// `PeerImp::checkValidation -> recvValidation`. Running it here (rather than
/// forwarding onto a shared event loop) ensures a trusted validation reaches
/// `Validations::add`/`updateTrie` before the next consensus `getPrevLedger`
/// read, keeping the node's preferred ledger aligned with the network
/// regardless of node type.
pub fn process_validation_inline(app: &ApplicationRoot, mut queued: Box<QueuedValidation>) {
    let Some(mut validation) = queued
        .validation
        .take()
        .or_else(|| parse_validation(&queued.message.validation))
    else {
        tracing::warn!(target: "consensus", peer = ?queued.peer_id, "dropped malformed validation");
        return;
    };
    let overlay = app.overlay_runtime().map(|overlay_rt| overlay_rt.overlay());
    let peer = overlay
        .as_ref()
        .and_then(|overlay| overlay.find_peer_by_short_id(queued.peer_id));
    if !validation.is_valid() {
        // rippled 3.5.0 PeerImp::checkValidation (d58e19e42a): the signature
        // depends only on the bytes, so copies are charged as invalid, like
        // copies of bytes that do not parse.
        if let Some(overlay) = overlay.as_ref() {
            overlay.flag_validation_bad(queued.suppression);
        }
        if let Some(peer) = peer.as_ref() {
            peer.charge(
                (*resource::FEE_INVALID_SIGNATURE).clone(),
                "Validation forwarded by peer is invalid".to_owned(),
            );
        }
        tracing::debug!(target: "consensus", peer = ?queued.peer_id, "Validation forwarded by peer is invalid");
        return;
    }
    let report = app.receive_validation_to_network_ops_with_accept(&mut validation, "peer", app);
    let Some(overlay) = overlay else {
        return;
    };
    // rippled checkValidation: relay when recvValidation says to
    // (shouldRelayValidation), or whatever it says when a cluster peer sent
    // the validation.
    let from_cluster = peer.as_ref().is_some_and(|peer| peer.cluster());
    let relay = report.as_ref().is_some_and(|report| report.relay);
    if relay || from_cluster {
        overlay.relay_validation(
            queued.message.clone(),
            queued.suppression,
            *validation.get_signer_public(),
        );
    }
    // rippled 3.5.0 handleNewValidation (3d0dfea2bf): a validation from an
    // unlisted signer that promoted its manifest out of probation, or
    // released a throttled update, relays that manifest once to every peer.
    if let Some(serialized) = report.and_then(|report| report.manifest_relay) {
        relay_manifest_to_all_peers(&overlay, serialized);
    }
}

/// Send one manifest to every active peer, as rippled's `handleNewValidation`
/// does with `Overlay::foreach(send)` after `noteKeyUse`.
pub fn relay_manifest_to_all_peers(overlay: &overlay::OverlayImpl, serialized: Vec<u8>) {
    let message = overlay::Message::new(
        overlay::ProtocolMessage::new(overlay::ProtocolPayload::Manifests(overlay::TmManifests {
            list: vec![overlay::message::wire::TmManifest {
                stobject: serialized,
            }],
            ..Default::default()
        })),
        None,
    );
    for peer in overlay.active_peers() {
        peer.send(message.clone());
    }
}

/// Parse a wire-format validation payload (`TMValidation.validation`) into
/// an `STValidation`, resolving the signer's node id via `calc_node_id`
/// (matching the reference's default lookup when no local manifest cache
/// override applies). Returns `None` on malformed input, matching the
/// reference's `invalid_argument` catch-and-drop behavior in
/// `NetworkOPsImp::recvValidation`.
fn parse_validation(bytes: &[u8]) -> Option<STValidation> {
    let mut sit = protocol::SerialIter::new(bytes);
    match STValidation::from_serial_iter_default_node_id(&mut sit, true) {
        Ok(v) => Some(v),
        Err(err) => {
            tracing::warn!(target: "consensus", ?err, "validation parse failed");
            None
        }
    }
}
