//! rippled JSON-RPC batch: `POST /` with `"method": "batch"` and the entries
//! in `params` (rippled `ServerHandler::processRequest`, as tidied in 3.5.0
//! by c26b553f02).
//!
//! Each entry is itself the request: its fields are the handler's parameters
//! and `method` names the command. Credentials come from the entry's
//! `params[0]` when that is an object (or null), and `api_version` from
//! `params[0]` or, failing that, from the entry. A batch holds at most
//! `MAX_BATCH_ENTRIES` entries, for admin clients too, and stops at the first
//! entry the client is too loaded to serve.
//!
//! quaxar's own `POST /v2/batch` (a JSON array of JSON-RPC envelopes) keeps
//! its shape and gets the same limits in `router.rs`.

use std::collections::BTreeMap;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use protocol::JsonValue;
use rpc::RpcRole;
use rpc::resource::Consumer;

use super::{RpcServer, charge_request, http_text_reply};
use crate::auth::request_role;
use crate::session::RequestMetadata;
use crate::transport::{RpcDispatcher, RpcReply};

/// rippled `rpc::tuning::kMaxBatchEntries`.
pub(super) const MAX_BATCH_ENTRIES: usize = 100;

/// rippled `ServerHandler.cpp` JSON-RPC error codes.
const METHOD_NOT_FOUND: i64 = -32601;
const SERVER_OVERLOADED: i64 = -32604;
const FORBIDDEN: i64 = -32605;
const WRONG_VERSION: i64 = -32606;

fn object(entries: impl IntoIterator<Item = (&'static str, JsonValue)>) -> JsonValue {
    JsonValue::Object(
        entries
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect(),
    )
}

/// rippled `makeJsonError(code, message)`: `{"error": {"code", "message"}}`.
fn make_json_error(code: i64, message: &str) -> JsonValue {
    object([(
        "error",
        object([
            ("code", JsonValue::Signed(code)),
            ("message", JsonValue::String(message.to_owned())),
        ]),
    )])
}

/// `r[jss::request] = jsonRPC; r[jss::error] = makeJsonError(..)`.
fn request_error(request: &JsonValue, code: i64, message: &str) -> JsonValue {
    object([
        ("request", request.clone()),
        ("error", make_json_error(code, message)),
    ])
}

/// `json::Value r = jsonRPC; r[jss::error] = makeJsonError(..)`.
fn entry_error(entry: &BTreeMap<String, JsonValue>, code: i64, message: &str) -> JsonValue {
    let mut entry = entry.clone();
    entry.insert("error".to_owned(), make_json_error(code, message));
    JsonValue::Object(entry)
}

/// The parameter object `requestRole` reads credentials from: the entry's
/// `params[0]` when it is an object or null, else an empty object.
fn credentials(entry: &BTreeMap<String, JsonValue>) -> JsonValue {
    match entry.get("params") {
        Some(JsonValue::Array(params)) => match params.first() {
            Some(first @ (JsonValue::Object(_) | JsonValue::Null)) => first.clone(),
            _ => JsonValue::Object(BTreeMap::new()),
        },
        _ => JsonValue::Object(BTreeMap::new()),
    }
}

/// rippled: `api_version` from `params[0]` when it is an object; for a
/// batch, an unspecified version is then read from the entry itself.
fn entry_api_version(entry: &BTreeMap<String, JsonValue>) -> u32 {
    let beta = protocol::beta_rpc_api();
    let mut version = protocol::API_VERSION_IF_UNSPECIFIED;
    if let Some(JsonValue::Array(params)) = entry.get("params")
        && let Some(first @ JsonValue::Object(_)) = params.first()
    {
        version = protocol::get_api_version_number(first, beta);
    }
    if version == protocol::API_VERSION_IF_UNSPECIFIED {
        version = protocol::get_api_version_number(&JsonValue::Object(entry.clone()), beta);
    }
    version
}

/// rippled masks these in the echoed request of an error reply.
fn masked(params: &BTreeMap<String, JsonValue>) -> JsonValue {
    let mut params = params.clone();
    for key in ["passphrase", "secret", "seed", "seed_hex"] {
        if params.contains_key(key) {
            params.insert(key.to_owned(), JsonValue::String("<masked>".to_owned()));
        }
    }
    JsonValue::Object(params)
}

/// The handler's result as a JSON object, as rippled's `result`.
fn reply_object(reply: RpcReply) -> BTreeMap<String, JsonValue> {
    match reply {
        RpcReply::Result(JsonValue::Object(object)) => object,
        RpcReply::Result(other) => BTreeMap::from([("result".to_owned(), other)]),
        RpcReply::Error(error) => BTreeMap::from([
            ("error".to_owned(), JsonValue::String(error.token)),
            (
                "error_code".to_owned(),
                JsonValue::Signed(i64::from(error.code)),
            ),
            ("error_message".to_owned(), JsonValue::String(error.message)),
        ]),
        RpcReply::PreRendered(bytes) => match crate::json::RawRequest::parse(&bytes) {
            Ok(crate::json::RawRequest::Object { fields, .. }) => fields,
            _ => BTreeMap::new(),
        },
    }
}

impl<D> RpcServer<D>
where
    D: RpcDispatcher + 'static,
{
    /// rippled `chargeMalformed`: charge `kFeeMalformedRpc` to the consumer
    /// for the role the port, the remote address and `credentials` give
    /// (`requestRole(Role::GUEST, ..)`), without `disconnect()`. Returns the
    /// consumer and whether it is unlimited.
    pub(super) fn charge_malformed(
        &self,
        metadata: &RequestMetadata,
        credentials: &JsonValue,
    ) -> (Consumer, bool) {
        let mut metadata = metadata.clone();
        metadata.role = request_role(
            RpcRole::Guest,
            &self.auth,
            &metadata,
            credentials,
            &metadata.user,
        );
        let consumer = self.request_consumer(&metadata);
        consumer.charge(rpc::resource::FEE_MALFORMED_RPC.clone());
        (consumer, rpc::is_unlimited(metadata.role))
    }

    /// `chargeMalformed(..).disconnect(journal_)`: true when the client is now
    /// over the drop threshold and the batch must stop.
    pub(super) fn charge_malformed_and_check_drop(
        &self,
        metadata: &RequestMetadata,
        credentials: &JsonValue,
    ) -> bool {
        let (consumer, unlimited) = self.charge_malformed(metadata, credentials);
        !unlimited && consumer.disconnect_with_manager_journal()
    }

    /// rippled `processRequest` for `{"method": "batch", "params": [..]}`.
    pub(super) async fn handle_rippled_batch(
        &self,
        metadata: RequestMetadata,
        fields: BTreeMap<String, JsonValue>,
    ) -> Response {
        let no_params = JsonValue::Object(BTreeMap::new());
        let Some(JsonValue::Array(entries)) = fields.get("params") else {
            self.charge_malformed(&metadata, &no_params);
            return http_text_reply(StatusCode::BAD_REQUEST, "Malformed batch request");
        };
        if entries.len() > MAX_BATCH_ENTRIES {
            self.charge_malformed(&metadata, &no_params);
            return http_text_reply(StatusCode::BAD_REQUEST, "Batch has too many entries");
        }

        let mut reply = Vec::with_capacity(entries.len());
        for entry_value in entries {
            let JsonValue::Object(entry) = entry_value else {
                let dropped = self.charge_malformed_and_check_drop(&metadata, &no_params);
                reply.push(request_error(
                    entry_value,
                    METHOD_NOT_FOUND,
                    "Method not found",
                ));
                if dropped {
                    break;
                }
                continue;
            };

            let credentials = credentials(entry);
            let api_version = entry_api_version(entry);
            if api_version == protocol::API_INVALID_VERSION {
                let dropped = self.charge_malformed_and_check_drop(&metadata, &credentials);
                reply.push(request_error(
                    entry_value,
                    WRONG_VERSION,
                    "invalid_API_version",
                ));
                if dropped {
                    break;
                }
                continue;
            }

            let method = entry.get("method");
            let required = match method {
                Some(JsonValue::String(method)) => {
                    rpc::role_required(api_version, protocol::beta_rpc_api(), method)
                }
                _ => RpcRole::Forbid,
            };
            let mut entry_metadata = metadata.clone();
            entry_metadata.api_version = api_version;
            entry_metadata.role = request_role(
                required,
                &self.auth,
                &entry_metadata,
                &credentials,
                &entry_metadata.user,
            );
            let role = entry_metadata.role;
            let consumer = self.request_consumer(&entry_metadata);
            if !rpc::is_unlimited(role) && consumer.disconnect_with_manager_journal() {
                tracing::debug!(target: "server", client_ip = %metadata.remote_addr.ip(), "RPC client over the resource drop threshold; batch stopped");
                reply.push(entry_error(
                    entry,
                    SERVER_OVERLOADED,
                    "Server is overloaded",
                ));
                break;
            }

            let malformed = |message: &str| {
                consumer.charge(rpc::resource::FEE_MALFORMED_RPC.clone());
                entry_error(entry, METHOD_NOT_FOUND, message)
            };
            if role == RpcRole::Forbid {
                consumer.charge(rpc::resource::FEE_MALFORMED_RPC.clone());
                reply.push(entry_error(entry, FORBIDDEN, "Forbidden"));
                continue;
            }
            let method = match method {
                None | Some(JsonValue::Null) => {
                    reply.push(malformed("Null method"));
                    continue;
                }
                Some(JsonValue::String(method)) if method.is_empty() => {
                    reply.push(malformed("method is empty"));
                    continue;
                }
                Some(JsonValue::String(method)) => method.clone(),
                Some(_) => {
                    reply.push(malformed("method is not string"));
                    continue;
                }
            };
            let ripplerpc = match entry.get("ripplerpc") {
                None => "1.0".to_owned(),
                Some(JsonValue::String(version)) => version.clone(),
                Some(_) => {
                    reply.push(malformed("ripplerpc is not a string"));
                    continue;
                }
            };

            if !matches!(role, RpcRole::Identified | RpcRole::Proxy) {
                entry_metadata.user.clear();
                entry_metadata.forwarded_for.clear();
            }
            entry_metadata.unlimited = matches!(role, RpcRole::Admin | RpcRole::Identified);

            // The entry is the handler's parameters, with `command` set.
            let mut params = entry.clone();
            params.insert("command".to_owned(), JsonValue::String(method.clone()));
            let (result, _, load_type) = self
                .dispatch_async(method, JsonValue::Object(params.clone()), entry_metadata)
                .await;
            let mut result = reply_object(result);
            if charge_request(&consumer, load_type) {
                result.insert("warning".to_owned(), JsonValue::String("load".to_owned()));
            }

            let mut r = BTreeMap::new();
            let is_error = result.contains_key("error");
            if ripplerpc.as_str() >= "2.0" {
                if is_error {
                    result.insert("status".to_owned(), JsonValue::String("error".to_owned()));
                    if let Some(code) = result.get("error_code").cloned() {
                        result.insert("code".to_owned(), code);
                    }
                    if let Some(message) = result.remove("error_message") {
                        result.insert("message".to_owned(), message);
                    }
                    r.insert("error".to_owned(), JsonValue::Object(result));
                } else {
                    result.insert("status".to_owned(), JsonValue::String("success".to_owned()));
                    r.insert("result".to_owned(), JsonValue::Object(result));
                }
            } else {
                if is_error {
                    result.insert("status".to_owned(), JsonValue::String("error".to_owned()));
                    result.insert("request".to_owned(), masked(&params));
                } else {
                    result.insert("status".to_owned(), JsonValue::String("success".to_owned()));
                }
                r.insert("result".to_owned(), JsonValue::Object(result));
            }
            for key in ["jsonrpc", "ripplerpc", "id"] {
                if let Some(value) = params.get(key) {
                    r.insert(key.to_owned(), value.clone());
                }
            }
            reply.push(JsonValue::Object(r));
        }

        let body = sonic_rs::to_vec(&crate::json::from_protocol_json(&JsonValue::Array(reply)))
            .unwrap_or_default();
        (
            StatusCode::OK,
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            body,
        )
            .into_response()
    }
}
