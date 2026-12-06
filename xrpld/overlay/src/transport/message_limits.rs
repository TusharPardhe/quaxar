//! Per-type limits checked before a peer message is parsed, ported from
//! rippled 3.5.0 `overlay/detail/MessageLimits.h` and `MessageRejection.h`
//! (rippled 1571eeb04c, b93a7249f2, a67732e9d0).
//!
//! Each message type has a largest payload, checked from the header before
//! the payload is buffered, and caps on its repeated fields and on the
//! unknown fields it and the messages nested in it hold, checked by scanning
//! the serialized payload before it is decoded. The scan walks the payload by
//! field number and wire type against the protobuf descriptors, as
//! `MessageLimitsBase::checkFields` does.

use std::collections::HashMap;
use std::sync::LazyLock;

use prost::Message as _;
use prost_types::field_descriptor_proto::{Label, Type};
use prost_types::{DescriptorProto, FileDescriptorSet};

use crate::message::{
    MAX_CONFIGURED_MANIFESTS, MAXIMUM_MESSAGE_SIZE, ProtocolMessageType,
    maximum_manifests_message_size,
};
use crate::slot::MAX_TX_QUEUE_SIZE;
use crate::tuning::HARD_MAX_REPLY_NODES;

/// Why a message was dropped before it was parsed (rippled `MessageRejection`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageRejection {
    /// Its payload is larger than its type can carry.
    Oversized,
    /// Its payload is larger than this node is configured to accept, but no
    /// larger than a peer configured otherwise may send.
    OverConfiguredSize,
    /// It lists more entries in a repeated field than its type can carry.
    TooManyEntries,
    /// It lists an entry smaller than any its type holds.
    EntryTooSmall,
    /// It holds a group, or unknown fields, undefined enum values and repeats
    /// of singular fields took it past its allowance, and the last one counted
    /// was not a repeat.
    TooManyUnknownFields,
    /// A repeat of a singular field took it past the allowance it shares with
    /// unknown fields.
    RepeatedSingularField,
    /// Only a peer in this node's cluster may send it, and its sender is not.
    NotFromCluster,
}

impl MessageRejection {
    /// The reason rippled `PeerImp::onMessageRejected` logs and charges with.
    pub fn reason(self) -> &'static str {
        match self {
            Self::Oversized => "oversized message",
            Self::OverConfiguredSize => "over configured size",
            Self::TooManyEntries => "too many entries",
            Self::EntryTooSmall => "entry too small",
            Self::TooManyUnknownFields => "too many unknown fields",
            Self::RepeatedSingularField => "repeated singular field",
            Self::NotFromCluster => "unknown cluster",
        }
    }
}

/// The sizes of a message dropped before it was parsed (rippled `RejectedSize`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RejectedSize {
    /// The payload bytes received with the header; the traffic counters count these.
    pub received: usize,
    /// The payload size the header declares on the wire.
    pub wire: usize,
    /// The payload size the header declares uncompressed.
    pub uncompressed: usize,
}

/// Why a payload was not parsed: `None` if it would not decode, otherwise the
/// rejection found before decoding it (rippled `ParseFailure`).
pub type ParseFailure = Option<MessageRejection>;

/// rippled `MessageLimitsBase::kMaxUnknownFields`.
pub const MAX_UNKNOWN_FIELDS: usize = 16;
/// rippled `MessageLimitsBase::kMaxNesting`: the parser's default recursion limit.
pub const MAX_NESTING: i32 = 100;
/// rippled `MessageLimitsBase::kMaxFieldsPerType`.
pub const MAX_FIELDS_PER_TYPE: usize = 64;
/// rippled `MessageLimitsBase::kSmallMessageBytes`.
pub const SMALL_MESSAGE_BYTES: usize = 1024;
/// rippled `MessageLimitsBase::kMaxEndpoints`.
pub const MAX_ENDPOINTS: usize = 1023;
/// rippled `MessageLimitsBase::kMaxGetObjectsEntries`.
pub const MAX_GET_OBJECTS_ENTRIES: usize = 2 * HARD_MAX_REPLY_NODES;
/// rippled `MessageLimitsBase::kMaxProofPathNodes`: `SHAMap::kLeafDepth + 1`.
pub const MAX_PROOF_PATH_NODES: usize = 64 + 1;
/// rippled `MessageLimitsBase::kMaxValidatorListBlobs` (`ValidatorList::kMaxSupportedBlobs`).
pub const MAX_VALIDATOR_LIST_BLOBS: usize = 5;
/// rippled `MessageLimitsBase::kMinReplayDeltaEntryBytes`.
pub const MIN_REPLAY_DELTA_ENTRY_BYTES: usize = 48;
/// rippled `MessageLimitsBase::kMinManifestEntryBytes`: the smallest manifest
/// that can verify, a secp256k1-signed revocation, with its tag and length.
pub const MIN_MANIFEST_ENTRY_BYTES: usize = 2 + (1 + 4) + (2 + 33) + (3 + 8);
/// rippled `MessageLimitsBase::kMaxTagOrLengthBytes`.
const MAX_TAG_OR_LENGTH_BYTES: usize = 5;

/// The most times a repeated field may appear in one message.
#[derive(Debug, Clone, Copy)]
pub struct RepeatedLimit {
    /// The field's name in xrpl.proto.
    pub field: &'static str,
    pub max: usize,
    /// The fewest bytes each entry may hold; 0 for any.
    pub min_bytes: usize,
}

/// What one message of a type may carry (rippled `MessageLimits<T>`).
#[derive(Debug, Clone, Copy)]
pub struct MessageLimits {
    /// The message's name in xrpl.proto.
    pub proto_name: &'static str,
    pub max_payload_bytes: usize,
    pub max_nested_unknown_fields: usize,
    pub from_cluster_only: bool,
    pub repeated: &'static [RepeatedLimit],
}

const fn limits(
    proto_name: &'static str,
    max_payload_bytes: usize,
    repeated: &'static [RepeatedLimit],
) -> MessageLimits {
    MessageLimits {
        proto_name,
        max_payload_bytes,
        max_nested_unknown_fields: MAX_UNKNOWN_FIELDS,
        from_cluster_only: false,
        repeated,
    }
}

const fn small(proto_name: &'static str) -> MessageLimits {
    limits(proto_name, SMALL_MESSAGE_BYTES, &[])
}

const fn one(field: &'static str, max: usize, min_bytes: usize) -> [RepeatedLimit; 1] {
    [RepeatedLimit {
        field,
        max,
        min_bytes,
    }]
}

static MANIFESTS_REPEATED: [RepeatedLimit; 1] = one("list", usize::MAX, MIN_MANIFEST_ENTRY_BYTES);
static VALIDATOR_LIST_COLLECTION_REPEATED: [RepeatedLimit; 1] =
    one("blobs", MAX_VALIDATOR_LIST_BLOBS, 0);
static REPLAY_DELTA_RESPONSE_REPEATED: [RepeatedLimit; 1] =
    one("transaction", usize::MAX, MIN_REPLAY_DELTA_ENTRY_BYTES);
static ENDPOINTS_REPEATED: [RepeatedLimit; 1] = one("endpoints_v2", MAX_ENDPOINTS, 0);
static HAVE_TRANSACTIONS_REPEATED: [RepeatedLimit; 1] = one("hashes", MAX_TX_QUEUE_SIZE, 0);
static GET_LEDGER_REPEATED: [RepeatedLimit; 1] = one("nodeIDs", HARD_MAX_REPLY_NODES, 0);
static LEDGER_DATA_REPEATED: [RepeatedLimit; 1] = one("nodes", HARD_MAX_REPLY_NODES, 0);
static GET_OBJECTS_REPEATED: [RepeatedLimit; 1] = one("objects", MAX_GET_OBJECTS_ENTRIES, 0);
static TRANSACTIONS_REPEATED: [RepeatedLimit; 1] = one("transactions", MAX_TX_QUEUE_SIZE, 0);
static PROOF_PATH_RESPONSE_REPEATED: [RepeatedLimit; 1] = one("path", MAX_PROOF_PATH_NODES, 0);

// A TMHaveTransactions of the most hashes and a TMGetLedger of the most node
// IDs must fit their limits.
const _: () = assert!(MAX_TX_QUEUE_SIZE * (32 + 2) < 512 * 1024);
const _: () = assert!(HARD_MAX_REPLY_NODES * (32 + 1 + 2) + SMALL_MESSAGE_BYTES < 512 * 1024);
// A proof path to the largest transaction leaf must fit its limit. rippled
// uses kTxMaxSizeBytes (918,744 at 3.5.0); quaxar's protocol constant is used
// below so the limit follows it.
const _: () = assert!(
    MAX_PROOF_PATH_NODES * (16 * 32 + 8) + protocol::TX_MAX_SIZE_BYTES * 2 < 4 * 1024 * 1024
);

/// The limits for a message type (rippled's `MessageLimits<T>` specializations).
pub fn message_limits(message_type: ProtocolMessageType) -> MessageLimits {
    use ProtocolMessageType as Mt;
    match message_type {
        // A ping is also checked against MAXIMUM_PING_MESSAGE_SIZE before this.
        Mt::MtPing => small("TMPing"),
        // The most manifests any node may be configured to send. A TMManifest
        // holds only its manifest, so no unknown fields are allowed in one.
        Mt::MtManifests => MessageLimits {
            max_nested_unknown_fields: 0,
            ..limits(
                "TMManifests",
                maximum_manifests_message_size(MAX_CONFIGURED_MANIFESTS, MAX_CONFIGURED_MANIFESTS),
                &MANIFESTS_REPEATED,
            )
        },
        // Only a cluster peer may send one, so its lists are not capped.
        Mt::MtCluster => MessageLimits {
            from_cluster_only: true,
            ..limits("TMCluster", MAXIMUM_MESSAGE_SIZE, &[])
        },
        Mt::MtValidatorListCollection => limits(
            "TMValidatorListCollection",
            MAXIMUM_MESSAGE_SIZE,
            &VALIDATOR_LIST_COLLECTION_REPEATED,
        ),
        // rippled no longer defines mtVALIDATOR_LIST; quaxar still handles it.
        Mt::MtValidatorList => limits("TMValidatorList", MAXIMUM_MESSAGE_SIZE, &[]),
        Mt::MtReplayDeltaResponse => limits(
            "TMReplayDeltaResponse",
            MAXIMUM_MESSAGE_SIZE,
            &REPLAY_DELTA_RESPONSE_REPEATED,
        ),
        Mt::MtStatusChange => small("TMStatusChange"),
        Mt::MtHaveSet => small("TMHaveTransactionSet"),
        Mt::MtSquelch => small("TMSquelch"),
        Mt::MtProofPathReq => small("TMProofPathRequest"),
        Mt::MtReplayDeltaReq => small("TMReplayDeltaRequest"),
        Mt::MtProposeLedger => small("TMProposeSet"),
        // One validation; its amendment list is the largest part, a few KB.
        Mt::MtValidation => limits("TMValidation", 64 * 1024, &[]),
        Mt::MtTransaction => limits(
            "TMTransaction",
            protocol::TX_MAX_SIZE_BYTES + SMALL_MESSAGE_BYTES,
            &[],
        ),
        Mt::MtEndpoints => limits("TMEndpoints", 128 * 1024, &ENDPOINTS_REPEATED),
        Mt::MtHaveTransactions => limits(
            "TMHaveTransactions",
            512 * 1024,
            &HAVE_TRANSACTIONS_REPEATED,
        ),
        Mt::MtGetLedger => limits("TMGetLedger", 512 * 1024, &GET_LEDGER_REPEATED),
        Mt::MtLedgerData => limits("TMLedgerData", MAXIMUM_MESSAGE_SIZE, &LEDGER_DATA_REPEATED),
        Mt::MtGetObjects => limits(
            "TMGetObjectByHash",
            MAXIMUM_MESSAGE_SIZE,
            &GET_OBJECTS_REPEATED,
        ),
        Mt::MtTransactions => limits(
            "TMTransactions",
            MAXIMUM_MESSAGE_SIZE,
            &TRANSACTIONS_REPEATED,
        ),
        Mt::MtProofPathResponse => limits(
            "TMProofPathResponse",
            4 * 1024 * 1024,
            &PROOF_PATH_RESPONSE_REPEATED,
        ),
    }
}

/// Whether a message's header alone shows it is to be dropped unparsed
/// (rippled `rejectFromHeader`).
pub fn reject_from_header(
    message_type: ProtocolMessageType,
    payload_wire_size: u32,
    uncompressed_size: u32,
    from_cluster: bool,
    max_manifests_message_size: usize,
) -> Option<MessageRejection> {
    let limits = message_limits(message_type);
    if limits.from_cluster_only && !from_cluster {
        return Some(MessageRejection::NotFromCluster);
    }

    let size = payload_wire_size.max(uncompressed_size) as usize;
    if size > limits.max_payload_bytes {
        return Some(MessageRejection::Oversized);
    }

    // A TMManifests is also held to this node's configured count of manifests
    // per message, which a relay configured with larger counts may exceed.
    if message_type == ProtocolMessageType::MtManifests && size > max_manifests_message_size {
        return Some(MessageRejection::OverConfiguredSize);
    }
    None
}

/// Check a serialized payload against its type's limits without decoding it
/// (rippled `MessageLimitsBase::checkLimits`).
///
/// Returns `Err(None)` at the first bytes the parser would not decode, so a
/// payload is malformed whichever limit it would also break.
pub fn check_limits(message_type: ProtocolMessageType, payload: &[u8]) -> Result<(), ParseFailure> {
    let schema = &*SCHEMA;
    let limits = message_limits(message_type);
    let Some(&index) = schema.by_name.get(limits.proto_name) else {
        unreachable!("xrpl.proto must define {}", limits.proto_name);
    };
    let repeated = schema.repeated_limits(index, &limits);
    let mut counts = vec![0usize; repeated.len()];
    let mut scan = Scan {
        bytes: payload,
        pos: 0,
        limit: payload.len(),
    };
    check_fields(
        &mut scan,
        schema,
        index,
        &repeated,
        &mut counts,
        limits.max_nested_unknown_fields,
        0,
    )
}

/// Fields rippled 3.5.0 removed from xrpl.proto and reserved (rippled
/// 2c63f99ecf, and `TMPing` 3 and 4 earlier). quaxar's generated structs keep
/// them, but the scan treats them as unknown fields, as rippled does.
const RESERVED_IN_RIPPLED: &[(&str, &[u32])] = &[
    ("TMManifests", &[2]),
    ("TMProposeSet", &[7, 10, 11, 12]),
    ("TMValidation", &[2, 3]),
    ("TMIndexedObject", &[2, 3]),
    ("TMGetObjectByHash", &[5]),
    ("TMPing", &[3, 4]),
];

const WIRETYPE_VARINT: u8 = 0;
const WIRETYPE_FIXED64: u8 = 1;
const WIRETYPE_LENGTH_DELIMITED: u8 = 2;
const WIRETYPE_START_GROUP: u8 = 3;
const WIRETYPE_FIXED32: u8 = 5;

#[derive(Debug, Clone, Copy)]
enum FieldKind {
    Scalar,
    /// Index into `Schema::enums`.
    Enum(usize),
    /// Index into `Schema::messages`.
    Message(usize),
}

#[derive(Debug, Clone)]
struct FieldSchema {
    name: String,
    /// The field's index among its message's fields.
    index: usize,
    wire_type: u8,
    repeated: bool,
    #[cfg_attr(not(test), allow(dead_code))]
    packed: bool,
    kind: FieldKind,
}

#[derive(Debug, Default)]
struct MessageSchema {
    fields: HashMap<u32, FieldSchema>,
}

#[derive(Debug, Default)]
struct Schema {
    messages: Vec<MessageSchema>,
    message_names: Vec<String>,
    by_name: HashMap<String, usize>,
    enums: Vec<Vec<i32>>,
}

impl Schema {
    fn repeated_limits(&self, index: usize, limits: &MessageLimits) -> Vec<(u32, RepeatedLimit)> {
        limits
            .repeated
            .iter()
            .map(|limit| {
                let number = self.messages[index]
                    .fields
                    .iter()
                    .find(|(_, field)| field.name == limit.field)
                    .map(|(number, _)| *number)
                    .unwrap_or_else(|| {
                        unreachable!("{} must define {}", limits.proto_name, limit.field)
                    });
                (number, *limit)
            })
            .collect()
    }
}

static SCHEMA: LazyLock<Schema> = LazyLock::new(|| {
    let bytes = include_bytes!(concat!(env!("OUT_DIR"), "/xrpl_descriptor_set.bin"));
    let set = FileDescriptorSet::decode(&bytes[..]).expect("xrpl.proto descriptor set decodes");
    build_schema(&set)
});

fn wire_type_for(field_type: Type) -> u8 {
    match field_type {
        Type::Double | Type::Fixed64 | Type::Sfixed64 => WIRETYPE_FIXED64,
        Type::Float | Type::Fixed32 | Type::Sfixed32 => WIRETYPE_FIXED32,
        Type::String | Type::Bytes | Type::Message => WIRETYPE_LENGTH_DELIMITED,
        Type::Group => WIRETYPE_START_GROUP,
        Type::Int64
        | Type::Uint64
        | Type::Int32
        | Type::Bool
        | Type::Uint32
        | Type::Enum
        | Type::Sint32
        | Type::Sint64 => WIRETYPE_VARINT,
    }
}

fn build_schema(set: &FileDescriptorSet) -> Schema {
    let mut schema = Schema::default();
    // Full names (".protocol.TMLedgerNode") of every message and enum, so
    // field type names resolve.
    let mut message_full_names = HashMap::new();
    let mut enum_full_names = HashMap::new();
    let mut pending = Vec::new();

    fn collect<'a>(
        prefix: &str,
        message: &'a DescriptorProto,
        schema: &mut Schema,
        message_full_names: &mut HashMap<String, usize>,
        enum_full_names: &mut HashMap<String, usize>,
        pending: &mut Vec<(usize, &'a DescriptorProto)>,
    ) {
        let full = format!("{prefix}.{}", message.name());
        let index = schema.messages.len();
        schema.messages.push(MessageSchema::default());
        schema.message_names.push(message.name().to_owned());
        schema.by_name.insert(message.name().to_owned(), index);
        message_full_names.insert(full.clone(), index);
        pending.push((index, message));
        for nested in &message.enum_type {
            enum_full_names.insert(format!("{full}.{}", nested.name()), schema.enums.len());
            schema
                .enums
                .push(nested.value.iter().map(|value| value.number()).collect());
        }
        for nested in &message.nested_type {
            collect(
                &full,
                nested,
                schema,
                message_full_names,
                enum_full_names,
                pending,
            );
        }
    }

    for file in &set.file {
        let prefix = format!(".{}", file.package());
        for enumeration in &file.enum_type {
            enum_full_names.insert(
                format!("{prefix}.{}", enumeration.name()),
                schema.enums.len(),
            );
            schema.enums.push(
                enumeration
                    .value
                    .iter()
                    .map(|value| value.number())
                    .collect(),
            );
        }
        for message in &file.message_type {
            collect(
                &prefix,
                message,
                &mut schema,
                &mut message_full_names,
                &mut enum_full_names,
                &mut pending,
            );
        }
    }

    for (index, message) in pending {
        let reserved = RESERVED_IN_RIPPLED
            .iter()
            .find(|(name, _)| *name == message.name())
            .map_or(&[][..], |(_, numbers)| *numbers);
        let mut fields = HashMap::new();
        for field in &message.field {
            let number = field.number() as u32;
            if reserved.contains(&number) {
                continue;
            }
            let field_type = field.r#type();
            let kind = match field_type {
                Type::Enum => FieldKind::Enum(enum_full_names[field.type_name()]),
                Type::Message | Type::Group => {
                    FieldKind::Message(message_full_names[field.type_name()])
                }
                _ => FieldKind::Scalar,
            };
            let position = fields.len();
            fields.insert(
                number,
                FieldSchema {
                    name: field.name().to_owned(),
                    index: position,
                    wire_type: wire_type_for(field_type),
                    repeated: field.label() == Label::Repeated,
                    packed: field
                        .options
                        .as_ref()
                        .is_some_and(|options| options.packed()),
                    kind,
                },
            );
        }
        schema.messages[index].fields = fields;
    }
    schema
}

/// A cursor over a payload with a parser-style limit.
struct Scan<'a> {
    bytes: &'a [u8],
    pos: usize,
    limit: usize,
}

impl Scan<'_> {
    fn bytes_until_limit(&self) -> usize {
        self.limit - self.pos
    }

    /// `CodedInputStream::ReadVarint64`: at most ten bytes, within the limit.
    /// Returns the value and how many bytes it took.
    fn read_varint64(&mut self) -> Option<(u64, usize)> {
        let start = self.pos;
        let mut value = 0u64;
        for shift in 0..10 {
            if self.pos >= self.limit {
                self.pos = start;
                return None;
            }
            let byte = self.bytes[self.pos];
            self.pos += 1;
            value |= u64::from(byte & 0x7F) << (7 * shift);
            if byte & 0x80 == 0 {
                return Some((value, self.pos - start));
            }
        }
        None
    }

    /// rippled `readTag`: the tag, `Some(0)` at the end of the message, or
    /// `None` for bytes the parser does not decode.
    fn read_tag(&mut self) -> Option<u32> {
        if self.pos == self.limit {
            return Some(0);
        }
        let (tag, length) = self.read_varint64()?;
        // ReadTag keeps the low 32 bits.
        let tag = tag as u32;
        if length > MAX_TAG_OR_LENGTH_BYTES || tag == 0 {
            return None;
        }
        Some(tag)
    }

    /// rippled `readLength`: read in full, at most five bytes, ending within
    /// the current limit.
    fn read_length(&mut self) -> Option<usize> {
        let (length, bytes) = self.read_varint64()?;
        if bytes > MAX_TAG_OR_LENGTH_BYTES || length > self.bytes_until_limit() as u64 {
            return None;
        }
        Some(length as usize)
    }

    fn skip(&mut self, count: usize) -> bool {
        if count > self.bytes_until_limit() {
            return false;
        }
        self.pos += count;
        true
    }

    /// rippled `skipField`: skip a field that is not a group.
    fn skip_field(&mut self, wire_type: u8) -> bool {
        match wire_type {
            WIRETYPE_VARINT => self.read_varint64().is_some(),
            WIRETYPE_FIXED64 => self.skip(8),
            WIRETYPE_FIXED32 => self.skip(4),
            WIRETYPE_LENGTH_DELIMITED => self.read_length().is_some_and(|length| self.skip(length)),
            _ => false,
        }
    }
}

/// rippled `MessageLimitsBase::checkFields`.
#[allow(clippy::too_many_arguments)]
fn check_fields(
    scan: &mut Scan<'_>,
    schema: &Schema,
    message: usize,
    repeated: &[(u32, RepeatedLimit)],
    counts: &mut [usize],
    max_nested_unknown: usize,
    depth: i32,
) -> Result<(), ParseFailure> {
    let limits: &[(u32, RepeatedLimit)] = if depth == 0 { repeated } else { &[] };
    let max_unknown = if depth == 0 {
        MAX_UNKNOWN_FIELDS
    } else {
        max_nested_unknown
    };
    let fields = &schema.messages[message].fields;

    let mut unknown = 0usize;
    let mut seen = [false; MAX_FIELDS_PER_TYPE];
    // Marks `field` seen and returns whether it already was: true only for a
    // repeat of a singular field.
    let mut mark_seen = |field: &FieldSchema| {
        if field.repeated {
            return false;
        }
        let repeat = seen[field.index];
        seen[field.index] = true;
        repeat
    };

    loop {
        let tag = scan.read_tag().ok_or(None)?;
        if tag == 0 {
            break;
        }
        let number = tag >> 3;
        let wire_type = (tag & 0x7) as u8;

        // A field the type does not define, or one sent as another wire type,
        // is kept by the parser as unknown.
        let field = fields
            .get(&number)
            .filter(|field| field.wire_type == wire_type);
        let Some(field) = field else {
            // Field 0 does not exist.
            if number == 0 {
                return Err(None);
            }
            // xrpl.proto defines no group, so one is rejected unread.
            if wire_type == WIRETYPE_START_GROUP {
                return Err(Some(MessageRejection::TooManyUnknownFields));
            }
            if !scan.skip_field(wire_type) {
                return Err(None);
            }
            unknown += 1;
            if unknown > max_unknown {
                return Err(Some(MessageRejection::TooManyUnknownFields));
            }
            continue;
        };

        let mut limit = None;
        for (i, (limited, entry)) in limits.iter().enumerate() {
            if *limited != number {
                continue;
            }
            counts[i] += 1;
            if counts[i] > entry.max {
                return Err(Some(MessageRejection::TooManyEntries));
            }
            limit = Some(entry);
            break;
        }

        // xrpl.proto's enums are closed, so the parser keeps a value its enum
        // does not define as an unknown field. Such a value is not an
        // occurrence of the field, so it does not mark the field seen.
        if let FieldKind::Enum(enumeration) = field.kind {
            let (value, _) = scan.read_varint64().ok_or(None)?;
            if !schema.enums[enumeration].contains(&(value as i32)) {
                unknown += 1;
                if unknown > max_unknown {
                    return Err(Some(MessageRejection::TooManyUnknownFields));
                }
                continue;
            }
            if mark_seen(field) {
                unknown += 1;
                if unknown > max_unknown {
                    return Err(Some(MessageRejection::RepeatedSingularField));
                }
            }
            continue;
        }

        // A repeat, or a value that is not length-delimited, is skipped. A
        // repeat is counted only once its value decodes.
        let repeat = mark_seen(field);
        if repeat || wire_type != WIRETYPE_LENGTH_DELIMITED {
            if !scan.skip_field(wire_type) {
                return Err(None);
            }
            if repeat {
                unknown += 1;
                if unknown > max_unknown {
                    return Err(Some(MessageRejection::RepeatedSingularField));
                }
            }
            continue;
        }

        let length = scan.read_length().ok_or(None)?;
        if limit.is_some_and(|limit| length < limit.min_bytes) {
            return Err(Some(MessageRejection::EntryTooSmall));
        }

        let FieldKind::Message(nested) = field.kind else {
            if !scan.skip(length) {
                return Err(None);
            }
            continue;
        };

        // Nested deeper than the parser accepts, it is malformed.
        if depth >= MAX_NESTING {
            return Err(None);
        }
        let outer = scan.limit;
        scan.limit = scan.pos + length;
        check_fields(
            scan,
            schema,
            nested,
            repeated,
            counts,
            max_nested_unknown,
            depth + 1,
        )?;
        scan.limit = outer;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::{
        ProtocolPayload, TmEndpoints, TmGetLedger, TmLedgerData, TmManifests, TmPing,
        TmReplayDeltaResponse, TmSquelch, TmTransaction, TmValidation,
        wire::{TmLedgerNode, TmManifest, tm_endpoints::TmEndpointv2},
    };

    fn all_types() -> Vec<ProtocolMessageType> {
        (0..=u16::MAX as i32)
            .filter_map(|value| ProtocolMessageType::try_from(value).ok())
            .collect()
    }

    fn varint(mut value: u64, out: &mut Vec<u8>) {
        loop {
            let byte = (value & 0x7F) as u8;
            value >>= 7;
            if value == 0 {
                out.push(byte);
                return;
            }
            out.push(byte | 0x80);
        }
    }

    fn unknown_fields(count: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for _ in 0..count {
            // Field 1000, length-delimited, empty.
            varint((1000 << 3) | 2, &mut out);
            out.push(0);
        }
        out
    }

    fn check(
        message_type: ProtocolMessageType,
        payload: &ProtocolPayload,
    ) -> Result<(), ParseFailure> {
        check_limits(message_type, &payload.encode_to_vec())
    }

    // ProtocolMessage_test: every dispatched type's descriptor is checkable,
    // defines no group, no packed field and no singular message field, keeps
    // under MAX_FIELDS_PER_TYPE fields, and caps every repeated field (TMCluster
    // is exempt), and only types no other message holds have repeated fields.
    #[test]
    fn every_type_in_xrpl_proto_fits_the_scan() {
        let schema = &*SCHEMA;
        let mut held = std::collections::HashSet::new();
        for message in &schema.messages {
            assert!(message.fields.len() <= MAX_FIELDS_PER_TYPE);
            for field in message.fields.values() {
                assert_ne!(field.wire_type, WIRETYPE_START_GROUP, "{}", field.name);
                assert!(!field.packed, "{}", field.name);
                if let FieldKind::Message(nested) = field.kind {
                    assert!(field.repeated, "singular message field {}", field.name);
                    held.insert(nested);
                }
                if field.repeated {
                    assert!(
                        !matches!(field.kind, FieldKind::Scalar | FieldKind::Enum(_))
                            || field.wire_type == WIRETYPE_LENGTH_DELIMITED,
                        "packable repeated field {}",
                        field.name
                    );
                }
            }
        }
        for message_type in all_types() {
            let limits = message_limits(message_type);
            let index = schema.by_name[limits.proto_name];
            let has_repeated = schema.messages[index]
                .fields
                .values()
                .any(|field| field.repeated);
            assert!(
                !has_repeated || !held.contains(&index),
                "{} has repeated fields and is nested elsewhere",
                limits.proto_name
            );
            let capped = schema
                .repeated_limits(index, &limits)
                .into_iter()
                .map(|(number, _)| number)
                .collect::<Vec<_>>();
            for (number, field) in &schema.messages[index].fields {
                if field.repeated && message_type != ProtocolMessageType::MtCluster {
                    assert!(
                        capped.contains(number),
                        "{}.{} is not capped",
                        limits.proto_name,
                        field.name
                    );
                }
            }
        }
    }

    #[test]
    fn constants_match_rippled_3_5_0() {
        assert_eq!(MIN_MANIFEST_ENTRY_BYTES, 53);
        assert_eq!(MAX_GET_OBJECTS_ENTRIES, 24_576);
        assert_eq!(MAX_PROOF_PATH_NODES, 65);
        assert_eq!(
            message_limits(ProtocolMessageType::MtManifests).max_payload_bytes,
            (1000 + 1000) * (358 + 8)
        );
        assert_eq!(
            message_limits(ProtocolMessageType::MtValidation).max_payload_bytes,
            65_536
        );
        assert_eq!(
            message_limits(ProtocolMessageType::MtPing).max_payload_bytes,
            1024
        );
        assert_eq!(
            message_limits(ProtocolMessageType::MtEndpoints).max_payload_bytes,
            131_072
        );
        assert_eq!(
            message_limits(ProtocolMessageType::MtGetLedger).max_payload_bytes,
            524_288
        );
        assert_eq!(
            message_limits(ProtocolMessageType::MtProofPathResponse).max_payload_bytes,
            4 * 1024 * 1024
        );
    }

    #[test]
    fn header_rejections_follow_type_limits() {
        use ProtocolMessageType as Mt;
        assert_eq!(
            reject_from_header(Mt::MtCluster, 10, 10, false, usize::MAX),
            Some(MessageRejection::NotFromCluster)
        );
        assert_eq!(
            reject_from_header(Mt::MtCluster, 10, 10, true, usize::MAX),
            None
        );
        assert_eq!(
            reject_from_header(Mt::MtPing, 1024, 1024, false, usize::MAX),
            None
        );
        assert_eq!(
            reject_from_header(Mt::MtPing, 100, 1025, false, usize::MAX),
            Some(MessageRejection::Oversized)
        );
        assert_eq!(
            reject_from_header(Mt::MtValidation, 65_537, 0, false, usize::MAX),
            Some(MessageRejection::Oversized)
        );
        assert_eq!(
            reject_from_header(Mt::MtManifests, 1000, 1000, false, 999),
            Some(MessageRejection::OverConfiguredSize)
        );
        assert_eq!(
            reject_from_header(Mt::MtManifests, 732_001, 732_001, false, usize::MAX),
            Some(MessageRejection::Oversized)
        );
    }

    // rippled 3.5.0 `MessageLimits<TMTransaction>`: `kTxMaxSizeBytes` (918,744
    // since c1e6c265f6) plus `kSmallMessageBytes`. A transaction an older
    // release accepts (up to 1 MiB) is dropped from its header.
    #[test]
    fn transaction_limit_is_the_largest_transaction_plus_one_kilobyte() {
        use ProtocolMessageType as Mt;
        assert_eq!(protocol::TX_MAX_SIZE_BYTES, 918_744);
        assert_eq!(
            message_limits(Mt::MtTransaction).max_payload_bytes,
            918_744 + 1024
        );
        assert_eq!(
            reject_from_header(Mt::MtTransaction, 919_768, 919_768, false, usize::MAX),
            None
        );
        assert_eq!(
            reject_from_header(Mt::MtTransaction, 919_769, 0, false, usize::MAX),
            Some(MessageRejection::Oversized)
        );
        assert_eq!(
            reject_from_header(Mt::MtTransaction, 1024 * 1024, 0, false, usize::MAX),
            Some(MessageRejection::Oversized)
        );
    }

    #[test]
    fn unknown_fields_are_capped_at_sixteen() {
        let ping = TmPing {
            r#type: 0,
            seq: Some(1),
            ping_time: None,
            net_time: None,
        };
        let mut payload = ProtocolPayload::Ping(ping).encode_to_vec();
        payload.extend(unknown_fields(MAX_UNKNOWN_FIELDS));
        assert_eq!(check_limits(ProtocolMessageType::MtPing, &payload), Ok(()));
        payload.extend(unknown_fields(1));
        assert_eq!(
            check_limits(ProtocolMessageType::MtPing, &payload),
            Err(Some(MessageRejection::TooManyUnknownFields))
        );
    }

    #[test]
    fn fields_rippled_reserved_count_as_unknown() {
        // TMPing pingTime (3) is reserved at rippled 3.5.0.
        let mut payload = Vec::new();
        payload.push(0x08); // type = 0
        payload.push(0x00);
        for _ in 0..=MAX_UNKNOWN_FIELDS {
            payload.push(0x18); // field 3 varint
            payload.push(0x01);
        }
        assert_eq!(
            check_limits(ProtocolMessageType::MtPing, &payload),
            Err(Some(MessageRejection::TooManyUnknownFields))
        );
    }

    #[test]
    fn repeated_singular_fields_share_the_unknown_allowance() {
        // TMSquelch.squelch (1) is a singular bool.
        let mut payload = Vec::new();
        for _ in 0..=MAX_UNKNOWN_FIELDS {
            payload.extend([0x08, 0x01]);
        }
        assert_eq!(
            check_limits(ProtocolMessageType::MtSquelch, &payload),
            Ok(())
        );
        payload.extend([0x08, 0x01]);
        assert_eq!(
            check_limits(ProtocolMessageType::MtSquelch, &payload),
            Err(Some(MessageRejection::RepeatedSingularField))
        );
        let _ = TmSquelch::default();
    }

    #[test]
    fn undefined_enum_values_count_as_unknown() {
        // TMPing.type (1) is an enum with values 0 and 1.
        let mut payload = Vec::new();
        for _ in 0..=MAX_UNKNOWN_FIELDS {
            payload.extend([0x08, 0x07]);
        }
        assert_eq!(
            check_limits(ProtocolMessageType::MtPing, &payload),
            Err(Some(MessageRejection::TooManyUnknownFields))
        );
    }

    #[test]
    fn groups_are_rejected_unread() {
        let payload = [0x0B_u8 | (5 << 3), 0x00];
        assert_eq!(
            check_limits(ProtocolMessageType::MtPing, &payload),
            Err(Some(MessageRejection::TooManyUnknownFields))
        );
    }

    #[test]
    fn malformed_bytes_are_reported_as_parse_failures() {
        // A zero tag, a truncated varint, a length past the end, and a
        // six-byte tag.
        for payload in [
            &[0x00][..],
            &[0x08, 0x80][..],
            &[0x12, 0x05, 0x00][..],
            &[0x88, 0x80, 0x80, 0x80, 0x80, 0x00][..],
        ] {
            assert_eq!(
                check_limits(ProtocolMessageType::MtPing, payload),
                Err(None)
            );
        }
    }

    #[test]
    fn repeated_entries_over_the_cap_are_rejected() {
        let request = TmGetLedger {
            node_i_ds: vec![vec![0u8; 33]; HARD_MAX_REPLY_NODES],
            ..TmGetLedger::default()
        };
        assert_eq!(
            check(
                ProtocolMessageType::MtGetLedger,
                &ProtocolPayload::GetLedger(request.clone())
            ),
            Ok(())
        );
        let mut over = request;
        over.node_i_ds.push(vec![0u8; 33]);
        assert_eq!(
            check(
                ProtocolMessageType::MtGetLedger,
                &ProtocolPayload::GetLedger(over)
            ),
            Err(Some(MessageRejection::TooManyEntries))
        );

        let endpoints = TmEndpoints {
            version: 2,
            endpoints_v2: vec![TmEndpointv2::default(); MAX_ENDPOINTS + 1],
        };
        assert_eq!(
            check(
                ProtocolMessageType::MtEndpoints,
                &ProtocolPayload::Endpoints(endpoints)
            ),
            Err(Some(MessageRejection::TooManyEntries))
        );

        let data = TmLedgerData {
            nodes: vec![TmLedgerNode::default(); HARD_MAX_REPLY_NODES + 1],
            ..TmLedgerData::default()
        };
        assert_eq!(
            check(
                ProtocolMessageType::MtLedgerData,
                &ProtocolPayload::LedgerData(data)
            ),
            Err(Some(MessageRejection::TooManyEntries))
        );
    }

    #[test]
    fn entries_under_the_minimum_size_are_rejected() {
        // The entry's size counts the manifest's own tag and length.
        let manifests = TmManifests {
            list: vec![TmManifest {
                stobject: vec![0u8; MIN_MANIFEST_ENTRY_BYTES - 2 - 1],
            }],
            ..TmManifests::default()
        };
        assert_eq!(
            check(
                ProtocolMessageType::MtManifests,
                &ProtocolPayload::Manifests(manifests)
            ),
            Err(Some(MessageRejection::EntryTooSmall))
        );
        let manifests = TmManifests {
            list: vec![TmManifest {
                stobject: vec![0u8; MIN_MANIFEST_ENTRY_BYTES - 2],
            }],
            ..TmManifests::default()
        };
        assert_eq!(
            check(
                ProtocolMessageType::MtManifests,
                &ProtocolPayload::Manifests(manifests)
            ),
            Ok(())
        );

        let replay = TmReplayDeltaResponse {
            transaction: vec![vec![0u8; MIN_REPLAY_DELTA_ENTRY_BYTES - 1]],
            ..TmReplayDeltaResponse::default()
        };
        assert_eq!(
            check(
                ProtocolMessageType::MtReplayDeltaResponse,
                &ProtocolPayload::ReplayDeltaResponse(replay)
            ),
            Err(Some(MessageRejection::EntryTooSmall))
        );
    }

    #[test]
    fn nested_unknown_fields_use_the_nested_allowance() {
        // A TMManifest may hold no unknown fields.
        let mut entry = Vec::new();
        entry.push(0x0A); // stobject
        entry.push(60);
        entry.extend([0u8; 60]);
        entry.extend(unknown_fields(1));
        let mut payload = vec![0x0A, entry.len() as u8];
        payload.extend(&entry);
        assert_eq!(
            check_limits(ProtocolMessageType::MtManifests, &payload),
            Err(Some(MessageRejection::TooManyUnknownFields))
        );

        // A TMLedgerNode may hold sixteen.
        let mut node = unknown_fields(MAX_UNKNOWN_FIELDS);
        let mut payload = vec![0x22, node.len() as u8];
        payload.extend(&node);
        assert_eq!(
            check_limits(ProtocolMessageType::MtLedgerData, &payload),
            Ok(())
        );
        node.extend(unknown_fields(1));
        let mut payload = vec![0x22, node.len() as u8];
        payload.extend(&node);
        assert_eq!(
            check_limits(ProtocolMessageType::MtLedgerData, &payload),
            Err(Some(MessageRejection::TooManyUnknownFields))
        );
    }

    #[test]
    fn ordinary_messages_pass() {
        let tx = TmTransaction {
            raw_transaction: vec![1u8; 200],
            status: 1,
            ..TmTransaction::default()
        };
        assert_eq!(
            check(
                ProtocolMessageType::MtTransaction,
                &ProtocolPayload::Transaction(tx)
            ),
            Ok(())
        );
        let validation = TmValidation {
            validation: vec![2u8; 300],
            ..TmValidation::default()
        };
        assert_eq!(
            check(
                ProtocolMessageType::MtValidation,
                &ProtocolPayload::Validation(validation)
            ),
            Ok(())
        );
    }
}
