//! Per-request load types and the `JtClient` busy count.
//!
//! rippled handlers assign `context.loadType` (src/xrpld/rpc/Context.h) and
//! `ServerHandler` charges the client's resource consumer with it after the
//! command. `fillHandler` (src/xrpld/rpc/detail/RPCHandler.cpp) answers
//! `tooBusy` from `getJobCountGE(JtClient)`, which counts RPC requests that are
//! waiting to run because every RPC request is a `JtClient` coroutine job.

use std::collections::BTreeMap;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::{Mutex, MutexGuard};

use app::{ApplicationRoot, ApplicationRootOptions, ServiceRegistry};
use protocol::{JsonValue, json};
use rpc::handlers::book_offers::BookOffersSource;
use rpc::state::context::JsonContextHeaders;
use rpc::state::request_load::{
    LoadTypeScope, RpcLaneWaitGuard, current_load_type, mark_handler_exception, set_load_type,
    waiting_rpc_requests, with_load_type_scope,
};
use rpc::{
    ApplicationServerInfo, ChannelAuthorizeSource, LedgerRequestSource, OwnedApplicationServerInfo,
    RpcErrorCode, RpcLoadType, RpcRequestContext, RpcRole, RpcRuntime, SignForSource, SignSource,
    SimulateSource, SubmitMultiSignedSource, SubmitSource, do_black_list, do_channel_authorize,
    do_channel_verify, do_ledger_request, do_sign, do_sign_for, do_simulate, do_submit,
    do_submit_multisigned,
};

/// The waiting counter is process-wide; tests that read it exactly run one at
/// a time.
static WAITING_COUNTER: Mutex<()> = Mutex::new(());

fn waiting_counter_lock() -> MutexGuard<'static, ()> {
    WAITING_COUNTER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn app() -> ApplicationRoot {
    ApplicationRoot::with_options(ApplicationRootOptions {
        standalone: true,
        ..ApplicationRootOptions::default()
    })
    .expect("app")
}

fn context<'a, Source>(
    app: &'a ApplicationRoot,
    params: &'a JsonValue,
    env: &'a Source,
    role: RpcRole,
) -> RpcRequestContext<'a, Source, ApplicationRoot> {
    RpcRequestContext {
        params,
        env,
        runtime: app,
        role,
        api_version: 2,
        headers: JsonContextHeaders::default(),
        request_headers: BTreeMap::new(),
        unlimited: role == RpcRole::Admin,
        remote_ip: None,
        load_type: RpcLoadType::Reference,
    }
}

fn empty() -> JsonValue {
    JsonValue::Object(BTreeMap::new())
}

#[test]
fn load_type_scope_starts_at_reference_and_restores_on_drop() {
    assert_eq!(current_load_type(), None);
    set_load_type(RpcLoadType::HeavyBurden);
    assert_eq!(current_load_type(), None, "no scope: set is ignored");

    let ((), outer) = with_load_type_scope(|| {
        assert_eq!(current_load_type(), Some(RpcLoadType::Reference));
        set_load_type(RpcLoadType::MediumBurden);
        let ((), inner) = with_load_type_scope(|| set_load_type(RpcLoadType::HeavyBurden));
        assert_eq!(inner, RpcLoadType::HeavyBurden);
        assert_eq!(current_load_type(), Some(RpcLoadType::MediumBurden));
    });
    assert_eq!(outer, RpcLoadType::MediumBurden);
    assert_eq!(current_load_type(), None);

    let unwound = std::panic::catch_unwind(|| {
        let _scope = LoadTypeScope::enter();
        panic!("handler failure");
    });
    assert!(unwound.is_err());
    assert_eq!(current_load_type(), None, "unwinding restores the slot");
}

/// rippled 3.5.0 `callMethod` (97b6019519): an exception raises the load
/// type to at least Exception and leaves a costlier one alone.
#[test]
fn handler_exception_charges_exception_only_over_reference() {
    let ((), load_type) = with_load_type_scope(mark_handler_exception);
    assert_eq!(load_type, RpcLoadType::Exception);
    for kept in [
        RpcLoadType::Exception,
        RpcLoadType::MediumBurden,
        RpcLoadType::HeavyBurden,
    ] {
        let ((), load_type) = with_load_type_scope(|| {
            set_load_type(kept);
            mark_handler_exception();
        });
        assert_eq!(load_type, kept);
    }
}

#[test]
fn load_types_map_to_rippled_fee_values() {
    assert_eq!(RpcLoadType::Reference.charge().cost(), 20);
    assert_eq!(RpcLoadType::MediumBurden.charge().cost(), 400);
    assert_eq!(RpcLoadType::HeavyBurden.charge().cost(), 3_000);
    assert_eq!(RpcLoadType::Exception.charge().cost(), 100);
}

/// rippled `doSubmit`: `context.loadType = kFeeMediumBurdenRpc` first.
#[test]
fn submit_charges_medium_burden() {
    let app = app();
    let params = empty();
    let ctx = context(&app, &params, &SubmitSource, RpcRole::Admin);
    let (_, load_type) = with_load_type_scope(|| do_submit(&ctx));
    assert_eq!(load_type, RpcLoadType::MediumBurden);
}

/// rippled `doSubmitMultiSigned`: `kFeeHeavyBurdenRpc` first.
#[test]
fn submit_multisigned_charges_heavy_burden() {
    let app = app();
    let params = empty();
    let ctx = context(&app, &params, &SubmitMultiSignedSource, RpcRole::User);
    let (_, load_type) = with_load_type_scope(|| do_submit_multisigned(&ctx));
    assert_eq!(load_type, RpcLoadType::HeavyBurden);
}

/// rippled `doSimulate`: `kFeeHeavyBurdenRpc` first.
#[test]
fn simulate_charges_heavy_burden() {
    let app = app();
    let params = empty();
    let ctx = context(&app, &params, &SimulateSource, RpcRole::User);
    let (_, load_type) = with_load_type_scope(|| do_simulate(&ctx));
    assert_eq!(load_type, RpcLoadType::HeavyBurden);
}

/// rippled `doLedgerRequest`: `kFeeHeavyBurdenRpc` first.
#[test]
fn ledger_request_charges_heavy_burden() {
    let app = app();
    let params = empty();
    let ctx = context(&app, &params, &LedgerRequestSource, RpcRole::Admin);
    let (_, load_type) = with_load_type_scope(|| do_ledger_request(&ctx));
    assert_eq!(load_type, RpcLoadType::HeavyBurden);
}

/// rippled `doSign` / `doSignFor`: heavy after the `canSign` check; a
/// rejected non-admin request keeps the Reference charge.
#[test]
fn sign_and_sign_for_charge_heavy_after_the_signing_check() {
    let app = app();
    assert!(!app.can_sign());
    let params = empty();

    let ctx = context(&app, &params, &SignSource, RpcRole::Admin);
    let (_, load_type) = with_load_type_scope(|| do_sign(&ctx));
    assert_eq!(load_type, RpcLoadType::HeavyBurden);

    let ctx = context(&app, &params, &SignSource, RpcRole::User);
    let (result, load_type) = with_load_type_scope(|| do_sign(&ctx));
    assert!(result.is_err());
    assert_eq!(load_type, RpcLoadType::Reference);

    let ctx = context(&app, &params, &SignForSource, RpcRole::Admin);
    let (_, load_type) = with_load_type_scope(|| do_sign_for(&ctx));
    assert_eq!(load_type, RpcLoadType::HeavyBurden);
}

/// rippled `doChannelAuthorize` rejects non-admin callers when signing is
/// disabled (`rpcNOT_SUPPORTED`, "Signing is not supported by this server.")
/// before charging `kFeeHeavyBurdenRpc`.
#[test]
fn channel_authorize_requires_signing_support_then_charges_heavy() {
    let app = app();
    assert!(!app.can_sign());
    let params = empty();

    let ctx = context(&app, &params, &ChannelAuthorizeSource, RpcRole::User);
    let (result, load_type) = with_load_type_scope(|| do_channel_authorize(&ctx));
    let status = result.expect_err("non-admin channel_authorize without signing support");
    assert_eq!(status.error_code(), Some(RpcErrorCode::NotSupported));
    assert_eq!(load_type, RpcLoadType::Reference);

    let ctx = context(&app, &params, &ChannelAuthorizeSource, RpcRole::Admin);
    let (_, load_type) = with_load_type_scope(|| do_channel_authorize(&ctx));
    assert_eq!(load_type, RpcLoadType::HeavyBurden);
}

/// rippled `doChannelVerify`: heavy once the four required fields are
/// present.
#[test]
fn channel_verify_charges_heavy_after_required_fields() {
    let missing = json!({"public_key": "x"});
    let (_, load_type) = with_load_type_scope(|| do_channel_verify(&missing));
    assert_eq!(load_type, RpcLoadType::Reference);

    let present = json!({
        "public_key": "x",
        "channel_id": "y",
        "amount": "1",
        "signature": "z",
    });
    let (_, load_type) = with_load_type_scope(|| do_channel_verify(&present));
    assert_eq!(load_type, RpcLoadType::HeavyBurden);
}

/// RPC requests waiting for a handler lane are part of the `JtClient` count
/// used by `fill_handler` and `book_offers`.
#[test]
fn client_job_count_includes_rpc_requests_waiting_for_a_lane() {
    let _lock = waiting_counter_lock();
    let app = app();
    let source =
        ApplicationServerInfo::new(OwnedApplicationServerInfo::from_application_root(&app));
    let before = RpcRuntime::client_job_count(&source);
    let waiting_before = waiting_rpc_requests();

    let guards: Vec<_> = (0..3).map(|_| RpcLaneWaitGuard::new()).collect();
    assert_eq!(waiting_rpc_requests(), waiting_before + 3);
    assert_eq!(RpcRuntime::client_job_count(&source), before + 3);
    assert_eq!(RpcRuntime::client_job_count(&app), before + 3);
    assert!(source.client_job_count_gt(before + 2));

    drop(guards);
    assert_eq!(waiting_rpc_requests(), waiting_before);
    assert_eq!(RpcRuntime::client_job_count(&source), before);
}

/// A waiting request whose future is dropped before it gets a lane must not
/// leave the count raised.
#[test]
fn cancelled_lane_wait_releases_the_count() {
    let _lock = waiting_counter_lock();
    let before = waiting_rpc_requests();
    let lane = tokio::sync::Semaphore::new(0);
    {
        let wait = std::pin::pin!(async {
            let _waiting = RpcLaneWaitGuard::new();
            let _permit = lane.acquire().await;
        });
        let mut wait = wait;
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(
            wait.as_mut().poll(&mut cx).is_pending(),
            "the lane has no permits"
        );
        assert_eq!(waiting_rpc_requests(), before + 1);
    }
    assert_eq!(waiting_rpc_requests(), before);
}

/// rippled `doBlackList` returns `ResourceManager::getJson` of the app-wide
/// manager; the server's source returned an empty object.
#[test]
fn blacklist_reports_the_application_resource_manager() {
    let app = app();
    let manager = app.get_resource_manager();
    let address: SocketAddr = "192.0.2.77:51234".parse().expect("address");
    let consumer = manager.new_inbound_endpoint(address);
    for _ in 0..200 {
        consumer.charge(resource::FEE_HEAVY_BURDEN_RPC.clone());
    }
    let source =
        ApplicationServerInfo::new(OwnedApplicationServerInfo::from_application_root(&app));

    let JsonValue::Object(listed) = do_black_list(&empty(), &source) else {
        panic!("blacklist result must be an object");
    };
    assert!(
        listed.keys().any(|key| key.contains("192.0.2.77")),
        "heavy consumer must be listed: {listed:?}"
    );

    let JsonValue::Object(all) = do_black_list(&json!({"threshold": 0}), &source) else {
        panic!("blacklist result must be an object");
    };
    assert!(all.keys().any(|key| key.contains("192.0.2.77")));
    drop(consumer);
}
