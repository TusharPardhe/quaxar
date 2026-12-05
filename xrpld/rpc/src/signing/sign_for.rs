//! `sign_for` handler port from `xrpld/rpc/handlers/admin/signing/the reference source`.

use crate::commands::rpc_helpers::{check_signing_supported, transaction_sign_for};
use crate::state::context::{RpcRequestContext, RpcRuntime};
use crate::status::Status;
use protocol::JsonValue;

pub struct SignForSource;

pub fn do_sign_for<Runtime: RpcRuntime>(
    ctx: &RpcRequestContext<'_, SignForSource, Runtime>,
) -> Result<JsonValue, Status> {
    check_signing_supported(ctx)?;
    // rippled `doSignFor`: `context.loadType = kFeeHeavyBurdenRpc` after the
    // `canSign` check.
    crate::state::request_load::set_load_type(crate::state::context::RpcLoadType::HeavyBurden);
    // rippled 3.5.0 (8241d09073): `getFailHard` rejects a non-boolean
    // `fail_hard`.
    crate::handlers::submit::get_fail_hard(ctx.params)?;
    transaction_sign_for(ctx)
}
