//! `channel_authorize` handler port from `xrpld/rpc/handlers/admin/signing/the reference source`.

use crate::commands::rpc_helpers::{channel_authorize, check_signing_supported};
use crate::state::context::{RpcRequestContext, RpcRuntime};
use crate::status::Status;
use protocol::JsonValue;

pub struct ChannelAuthorizeSource;

/// rippled `doChannelAuthorize` (src/xrpld/rpc/handlers/admin/signing/
/// ChannelAuthorize.cpp): non-admin callers need signing support, then
/// `context.loadType = kFeeHeavyBurdenRpc`.
pub fn do_channel_authorize<Runtime: RpcRuntime>(
    ctx: &RpcRequestContext<'_, ChannelAuthorizeSource, Runtime>,
) -> Result<JsonValue, Status> {
    check_signing_supported(ctx)?;
    crate::state::request_load::set_load_type(crate::state::context::RpcLoadType::HeavyBurden);
    channel_authorize(ctx)
}
