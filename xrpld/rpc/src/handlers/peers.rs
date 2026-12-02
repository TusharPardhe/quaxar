//! `peers` handler port of rippled `doPeers`
//! (`xrpld/rpc/handlers/admin/peer/Peers.cpp`).

use std::collections::BTreeMap;
use std::time::SystemTime;

use app::ApplicationRoot;
use basics::chrono::NetClockTimePoint;
use overlay::{Cluster, Overlay};
use protocol::{JsonValue, PublicKey};

use crate::state::context::{RpcRequestContext, RpcRuntime};
use crate::status::Status;

pub struct PeersSource;

pub fn do_peers<Runtime: RpcRuntime>(
    ctx: &RpcRequestContext<'_, PeersSource, Runtime>,
) -> Result<JsonValue, Status> {
    let mut result = ctx.runtime.peers_get();
    // Legacy support: API v1 also reports `sanity`, derived from `track`.
    if ctx.api_version == 1
        && let JsonValue::Object(result) = &mut result
        && let Some(JsonValue::Array(peers)) = result.get_mut("peers")
    {
        for peer in peers {
            let JsonValue::Object(peer) = peer else {
                continue;
            };
            let sanity = match peer.get("track").and_then(JsonValue::as_str) {
                Some("diverged") => "insane",
                Some("unknown") => "unknown",
                _ => continue,
            };
            peer.insert("sanity".to_owned(), JsonValue::String(sanity.to_owned()));
        }
    }
    Ok(result)
}

/// `{"peers": ..., "cluster": ...}`. rippled's `Overlay::json()` starts as a
/// null `Json::Value` and only becomes an array once a peer is appended, so
/// with no active peers `peers` is `null`.
pub fn peers_response(peers: Vec<JsonValue>, cluster: JsonValue) -> JsonValue {
    let peers = if peers.is_empty() {
        JsonValue::Null
    } else {
        JsonValue::Array(peers)
    };
    JsonValue::Object(BTreeMap::from([
        ("peers".to_owned(), peers),
        ("cluster".to_owned(), cluster),
    ]))
}

/// The `cluster` object of `doPeers`: every member but this node, keyed by
/// its node public key, with `tag`, `fee` and `age` under rippled's rules.
pub fn peers_cluster_json(
    cluster: &Cluster,
    self_key: Option<PublicKey>,
    load_base: u32,
    now: NetClockTimePoint,
) -> JsonValue {
    let mut members = BTreeMap::new();
    cluster.for_each(|node| {
        if Some(node.identity()) == self_key {
            return;
        }
        let mut json = BTreeMap::new();
        if !node.name().is_empty() {
            json.insert("tag".to_owned(), JsonValue::String(node.name().to_owned()));
        }
        let load_fee = node.load_fee();
        if load_fee != load_base && load_fee != 0 {
            json.insert(
                "fee".to_owned(),
                crate::state::json_ratio(u64::from(load_fee), u64::from(load_base)),
            );
        }
        // rippled compares against `NetClock::time_point{}`. Quaxar keeps
        // report times as SystemTime: reports carry NetClock seconds (2000
        // epoch) and `[cluster_nodes]` entries start at the Unix epoch, so
        // anything at or before the NetClock epoch is "not set".
        let report = net_clock_seconds(node.report_time());
        if report != 0 {
            let age = now.as_seconds().saturating_sub(report);
            json.insert("age".to_owned(), JsonValue::Unsigned(u64::from(age)));
        }
        members.insert(
            node.identity().to_node_public_base58(),
            JsonValue::Object(json),
        );
    });
    JsonValue::Object(members)
}

/// Seconds since the NetClock epoch (2000-01-01), 0 for earlier times.
fn net_clock_seconds(time: SystemTime) -> u32 {
    let unix = time
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let offset = u64::try_from(basics::chrono::EPOCH_OFFSET_SECONDS).unwrap_or_default();
    u32::try_from(unix.saturating_sub(offset)).unwrap_or(u32::MAX)
}

/// `doPeers` for a running application.
pub fn application_peers_json(app: &ApplicationRoot) -> JsonValue {
    let Some(runtime) = app.overlay_runtime() else {
        return peers_response(Vec::new(), JsonValue::Object(BTreeMap::new()));
    };
    let overlay = runtime.overlay();
    let self_key = app
        .node_identity()
        .map(|(public, _)| public)
        .unwrap_or_else(|| overlay.node_public_key());
    let cluster = peers_cluster_json(
        &overlay.cluster(),
        Some(self_key),
        app.load_fee_track().load_base(),
        app.time_keeper().now(),
    );
    peers_response(overlay.peers_json(), cluster)
}
