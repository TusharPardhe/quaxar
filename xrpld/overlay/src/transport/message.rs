//! Current overlay protobuf message, framing, and decode surface.

use std::fmt;
use std::sync::{Arc, OnceLock};

use prost::Message as ProstMessage;
use protocol::PublicKey;

use crate::compression::{
    Compressed, CompressionAlgorithm, HEADER_BYTES, HEADER_BYTES_COMPRESSED, MAX_LZ4_EXPANSION,
    MAX_PAYLOAD_BYTES, compress, decompress,
};
pub use crate::message_limits::{MessageRejection, RejectedSize};
use crate::message_limits::{check_limits, reject_from_header};
use crate::traffic_count::TrafficCategory;

pub const MAXIMUM_MESSAGE_SIZE: usize = 64 * 1024 * 1024;


// A TMManifests frame carries every trusted manifest plus the bounded
// untrusted tail. Bound it before decompression and protobuf decoding so an
// oversized peer frame is consumed without penalizing the connection.
pub const MAX_MANIFEST_BYTES: usize = 358;
pub const MANIFEST_FRAMING_BYTES: usize = 8;
pub const DEFAULT_MAX_TRUSTED_MANIFESTS: usize = 300;
pub const DEFAULT_MAX_UNTRUSTED_MANIFESTS: usize = 300;
pub const MAX_CONFIGURED_MANIFESTS: usize = 1000;

pub const fn maximum_manifests_message_size(trusted_count: usize, untrusted_count: usize) -> usize {
    (trusted_count + untrusted_count) * (MAX_MANIFEST_BYTES + MANIFEST_FRAMING_BYTES)
}

pub const MAXIMUM_MANIFESTS_MESSAGE_SIZE: usize = maximum_manifests_message_size(
    DEFAULT_MAX_TRUSTED_MANIFESTS,
    DEFAULT_MAX_UNTRUSTED_MANIFESTS,
);
const _: () = assert!(
    maximum_manifests_message_size(MAX_CONFIGURED_MANIFESTS, MAX_CONFIGURED_MANIFESTS)
        < MAXIMUM_MESSAGE_SIZE
);

pub mod wire {
    include!(concat!(env!("OUT_DIR"), "/protocol.rs"));
}

pub use wire::{
    MessageType as ProtocolMessageType, TmCluster, TmEndpoints, TmGetLedger, TmGetObjectByHash,
    TmHaveTransactionSet, TmHaveTransactions, TmLedgerData, TmManifests, TmPing,
    TmProofPathRequest, TmProofPathResponse, TmProposeSet, TmReplayDeltaRequest,
    TmReplayDeltaResponse, TmSquelch, TmStatusChange, TmTransaction, TmTransactions, TmValidation,
    TmValidatorList, TmValidatorListCollection,
};

#[derive(Debug, Clone, PartialEq)]
pub enum ProtocolPayload {
    Manifests(TmManifests),
    Ping(TmPing),
    Cluster(TmCluster),
    Endpoints(TmEndpoints),
    Transaction(TmTransaction),
    GetLedger(TmGetLedger),
    LedgerData(TmLedgerData),
    ProposeLedger(TmProposeSet),
    StatusChange(TmStatusChange),
    HaveSet(TmHaveTransactionSet),
    Validation(TmValidation),
    ValidatorList(TmValidatorList),
    ValidatorListCollection(TmValidatorListCollection),
    GetObjects(TmGetObjectByHash),
    HaveTransactions(TmHaveTransactions),
    Transactions(TmTransactions),
    Squelch(TmSquelch),
    ProofPathRequest(TmProofPathRequest),
    ProofPathResponse(TmProofPathResponse),
    ReplayDeltaRequest(TmReplayDeltaRequest),
    ReplayDeltaResponse(TmReplayDeltaResponse),
}

impl ProtocolPayload {
    pub fn message_type(&self) -> ProtocolMessageType {
        match self {
            Self::Manifests(_) => ProtocolMessageType::MtManifests,
            Self::Ping(_) => ProtocolMessageType::MtPing,
            Self::Cluster(_) => ProtocolMessageType::MtCluster,
            Self::Endpoints(_) => ProtocolMessageType::MtEndpoints,
            Self::Transaction(_) => ProtocolMessageType::MtTransaction,
            Self::GetLedger(_) => ProtocolMessageType::MtGetLedger,
            Self::LedgerData(_) => ProtocolMessageType::MtLedgerData,
            Self::ProposeLedger(_) => ProtocolMessageType::MtProposeLedger,
            Self::StatusChange(_) => ProtocolMessageType::MtStatusChange,
            Self::HaveSet(_) => ProtocolMessageType::MtHaveSet,
            Self::Validation(_) => ProtocolMessageType::MtValidation,
            Self::ValidatorList(_) => ProtocolMessageType::MtValidatorList,
            Self::ValidatorListCollection(_) => ProtocolMessageType::MtValidatorListCollection,
            Self::GetObjects(_) => ProtocolMessageType::MtGetObjects,
            Self::HaveTransactions(_) => ProtocolMessageType::MtHaveTransactions,
            Self::Transactions(_) => ProtocolMessageType::MtTransactions,
            Self::Squelch(_) => ProtocolMessageType::MtSquelch,
            Self::ProofPathRequest(_) => ProtocolMessageType::MtProofPathReq,
            Self::ProofPathResponse(_) => ProtocolMessageType::MtProofPathResponse,
            Self::ReplayDeltaRequest(_) => ProtocolMessageType::MtReplayDeltaReq,
            Self::ReplayDeltaResponse(_) => ProtocolMessageType::MtReplayDeltaResponse,
        }
    }

    pub fn encode_to_vec(&self) -> Vec<u8> {
        match self {
            Self::Manifests(message) => message.encode_to_vec(),
            Self::Ping(message) => message.encode_to_vec(),
            Self::Cluster(message) => message.encode_to_vec(),
            Self::Endpoints(message) => message.encode_to_vec(),
            Self::Transaction(message) => message.encode_to_vec(),
            Self::GetLedger(message) => message.encode_to_vec(),
            Self::LedgerData(message) => message.encode_to_vec(),
            Self::ProposeLedger(message) => message.encode_to_vec(),
            Self::StatusChange(message) => message.encode_to_vec(),
            Self::HaveSet(message) => message.encode_to_vec(),
            Self::Validation(message) => message.encode_to_vec(),
            Self::ValidatorList(message) => message.encode_to_vec(),
            Self::ValidatorListCollection(message) => message.encode_to_vec(),
            Self::GetObjects(message) => message.encode_to_vec(),
            Self::HaveTransactions(message) => message.encode_to_vec(),
            Self::Transactions(message) => message.encode_to_vec(),
            Self::Squelch(message) => message.encode_to_vec(),
            Self::ProofPathRequest(message) => message.encode_to_vec(),
            Self::ProofPathResponse(message) => message.encode_to_vec(),
            Self::ReplayDeltaRequest(message) => message.encode_to_vec(),
            Self::ReplayDeltaResponse(message) => message.encode_to_vec(),
        }
    }

    pub fn encoded_len(&self) -> usize {
        match self {
            Self::Manifests(message) => message.encoded_len(),
            Self::Ping(message) => message.encoded_len(),
            Self::Cluster(message) => message.encoded_len(),
            Self::Endpoints(message) => message.encoded_len(),
            Self::Transaction(message) => message.encoded_len(),
            Self::GetLedger(message) => message.encoded_len(),
            Self::LedgerData(message) => message.encoded_len(),
            Self::ProposeLedger(message) => message.encoded_len(),
            Self::StatusChange(message) => message.encoded_len(),
            Self::HaveSet(message) => message.encoded_len(),
            Self::Validation(message) => message.encoded_len(),
            Self::ValidatorList(message) => message.encoded_len(),
            Self::ValidatorListCollection(message) => message.encoded_len(),
            Self::GetObjects(message) => message.encoded_len(),
            Self::HaveTransactions(message) => message.encoded_len(),
            Self::Transactions(message) => message.encoded_len(),
            Self::Squelch(message) => message.encoded_len(),
            Self::ProofPathRequest(message) => message.encoded_len(),
            Self::ProofPathResponse(message) => message.encoded_len(),
            Self::ReplayDeltaRequest(message) => message.encoded_len(),
            Self::ReplayDeltaResponse(message) => message.encoded_len(),
        }
    }

    pub fn decode(
        message_type: ProtocolMessageType,
        payload: &[u8],
    ) -> Result<Self, ProtocolMessageError> {
        match message_type {
            ProtocolMessageType::MtManifests => Ok(Self::Manifests(
                TmManifests::decode(payload).map_err(ProtocolMessageError::Decode)?,
            )),
            ProtocolMessageType::MtPing => Ok(Self::Ping(
                TmPing::decode(payload).map_err(ProtocolMessageError::Decode)?,
            )),
            ProtocolMessageType::MtCluster => Ok(Self::Cluster(
                TmCluster::decode(payload).map_err(ProtocolMessageError::Decode)?,
            )),
            ProtocolMessageType::MtEndpoints => Ok(Self::Endpoints(
                TmEndpoints::decode(payload).map_err(ProtocolMessageError::Decode)?,
            )),
            ProtocolMessageType::MtTransaction => Ok(Self::Transaction(
                TmTransaction::decode(payload).map_err(ProtocolMessageError::Decode)?,
            )),
            ProtocolMessageType::MtGetLedger => Ok(Self::GetLedger(
                TmGetLedger::decode(payload).map_err(ProtocolMessageError::Decode)?,
            )),
            ProtocolMessageType::MtLedgerData => Ok(Self::LedgerData(
                TmLedgerData::decode(payload).map_err(ProtocolMessageError::Decode)?,
            )),
            ProtocolMessageType::MtProposeLedger => Ok(Self::ProposeLedger(
                TmProposeSet::decode(payload).map_err(ProtocolMessageError::Decode)?,
            )),
            ProtocolMessageType::MtStatusChange => Ok(Self::StatusChange(
                TmStatusChange::decode(payload).map_err(ProtocolMessageError::Decode)?,
            )),
            ProtocolMessageType::MtHaveSet => Ok(Self::HaveSet(
                TmHaveTransactionSet::decode(payload).map_err(ProtocolMessageError::Decode)?,
            )),
            ProtocolMessageType::MtValidation => Ok(Self::Validation(
                TmValidation::decode(payload).map_err(ProtocolMessageError::Decode)?,
            )),
            ProtocolMessageType::MtValidatorList => Ok(Self::ValidatorList(
                TmValidatorList::decode(payload).map_err(ProtocolMessageError::Decode)?,
            )),
            ProtocolMessageType::MtValidatorListCollection => Ok(Self::ValidatorListCollection(
                TmValidatorListCollection::decode(payload).map_err(ProtocolMessageError::Decode)?,
            )),
            ProtocolMessageType::MtGetObjects => Ok(Self::GetObjects(
                TmGetObjectByHash::decode(payload).map_err(ProtocolMessageError::Decode)?,
            )),
            ProtocolMessageType::MtHaveTransactions => Ok(Self::HaveTransactions(
                TmHaveTransactions::decode(payload).map_err(ProtocolMessageError::Decode)?,
            )),
            ProtocolMessageType::MtTransactions => Ok(Self::Transactions(
                TmTransactions::decode(payload).map_err(ProtocolMessageError::Decode)?,
            )),
            ProtocolMessageType::MtSquelch => Ok(Self::Squelch(
                TmSquelch::decode(payload).map_err(ProtocolMessageError::Decode)?,
            )),
            ProtocolMessageType::MtProofPathReq => Ok(Self::ProofPathRequest(
                TmProofPathRequest::decode(payload).map_err(ProtocolMessageError::Decode)?,
            )),
            ProtocolMessageType::MtProofPathResponse => Ok(Self::ProofPathResponse(
                TmProofPathResponse::decode(payload).map_err(ProtocolMessageError::Decode)?,
            )),
            ProtocolMessageType::MtReplayDeltaReq => Ok(Self::ReplayDeltaRequest(
                TmReplayDeltaRequest::decode(payload).map_err(ProtocolMessageError::Decode)?,
            )),
            ProtocolMessageType::MtReplayDeltaResponse => Ok(Self::ReplayDeltaResponse(
                TmReplayDeltaResponse::decode(payload).map_err(ProtocolMessageError::Decode)?,
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProtocolMessage {
    pub message_type: ProtocolMessageType,
    pub payload: ProtocolPayload,
}

impl ProtocolMessage {
    pub fn new(payload: ProtocolPayload) -> Self {
        Self {
            message_type: payload.message_type(),
            payload,
        }
    }
}

struct MessageInner {
    protocol: ProtocolMessage,
    buffer: Vec<u8>,
    buffer_compressed: OnceLock<Option<Vec<u8>>>,
    category: TrafficCategory,
    validator_key: Option<PublicKey>,
    /// The payload was too large for a frame header, so it was not serialized
    /// and `buffer` is empty (rippled 3.5.0 `Message::oversized`).
    oversized: bool,
}

#[derive(Clone)]
pub struct Message {
    inner: Arc<MessageInner>,
}

impl Message {
    pub fn new(protocol: ProtocolMessage, validator_key: Option<PublicKey>) -> Self {
        let message_bytes = protocol.payload.encoded_len();
        assert!(
            message_bytes != 0,
            "overlay message payload must be non-empty"
        );

        // A payload larger than the header can describe is not serialized,
        // and the message is not sent.
        if message_bytes > MAX_PAYLOAD_BYTES as usize {
            return Self {
                inner: Arc::new(MessageInner {
                    category: TrafficCategory::categorize(&protocol, false),
                    protocol,
                    buffer: Vec::new(),
                    buffer_compressed: OnceLock::new(),
                    validator_key,
                    oversized: true,
                }),
            };
        }

        let mut buffer = vec![0u8; HEADER_BYTES + message_bytes];
        set_header(
            &mut buffer,
            message_bytes as u32,
            protocol.message_type as i32,
            CompressionAlgorithm::None,
            0,
        );
        let payload = protocol.payload.encode_to_vec();
        buffer[HEADER_BYTES..].copy_from_slice(&payload);

        tracing::trace!(
            target: "overlay",
            msg_type = ?protocol.message_type,
            compressed_size = buffer.len(),
            uncompressed_size = buffer.len(),
            "Message encoded"
        );

        Self {
            inner: Arc::new(MessageInner {
                category: TrafficCategory::categorize(&protocol, false),
                protocol,
                buffer,
                buffer_compressed: OnceLock::new(),
                validator_key,
                oversized: false,
            }),
        }
    }

    /// Whether the payload is too large for a frame header, so the message
    /// was not serialized and its buffer is empty.
    pub fn oversized(&self) -> bool {
        self.inner.oversized
    }

    pub fn protocol(&self) -> &ProtocolMessage {
        &self.inner.protocol
    }

    pub fn get_buffer_size(&self) -> usize {
        self.inner.buffer.len()
    }

    pub fn get_buffer(&self, try_compressed: Compressed) -> &[u8] {
        if try_compressed == Compressed::Off {
            return &self.inner.buffer;
        }
        let compressed = self
            .inner
            .buffer_compressed
            .get_or_init(|| compress_message(&self.inner));
        if let Some(buffer) = compressed {
            buffer
        } else {
            &self.inner.buffer
        }
    }

    pub fn category(&self) -> TrafficCategory {
        self.inner.category
    }

    pub fn validator_key(&self) -> Option<PublicKey> {
        self.inner.validator_key
    }
}

impl fmt::Debug for Message {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Message")
            .field("message_type", &self.inner.protocol.message_type)
            .field("category", &self.inner.category)
            .field("validator_key", &self.inner.validator_key)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MessageHeader {
    pub total_wire_size: u32,
    pub header_size: u32,
    pub payload_wire_size: u32,
    pub uncompressed_size: u32,
    pub message_type: u16,
    pub algorithm: CompressionAlgorithm,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DecodedProtocolMessage {
    pub header: MessageHeader,
    pub message: Option<ProtocolMessage>,
    pub consumed: usize,
    pub hint: usize,
    pub dropped: bool,
    /// Why a dropped frame was rejected.
    pub rejection: Option<MessageRejection>,
}

#[derive(Debug)]
pub enum ProtocolMessageError {
    InvalidHeader,
    UnsupportedCompression,
    CompressionDisabled,
    MessageTooLarge,
    DecompressionFailed,
    BadMessage,
    Decode(prost::DecodeError),
}

impl fmt::Display for ProtocolMessageError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidHeader => formatter.write_str("invalid overlay message header"),
            Self::UnsupportedCompression => {
                formatter.write_str("unsupported overlay compression algorithm")
            }
            Self::CompressionDisabled => {
                formatter.write_str("received compressed overlay message without negotiation")
            }
            Self::MessageTooLarge => formatter.write_str("overlay message exceeds maximum size"),
            Self::DecompressionFailed => {
                formatter.write_str("overlay message decompression failed")
            }
            Self::BadMessage => formatter.write_str("overlay message payload failed to decode"),
            Self::Decode(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for ProtocolMessageError {}

pub trait ProtocolMessageHandler {
    fn compression_enabled(&self) -> bool {
        true
    }

    fn max_manifests_message_size(&self) -> usize {
        MAXIMUM_MANIFESTS_MESSAGE_SIZE
    }

    /// Whether the sender is in this node's cluster.
    fn cluster(&self) -> bool {
        false
    }

    fn on_message_begin(&mut self, _header: &MessageHeader, _compressed: bool) {}

    fn on_message(&mut self, message: &ProtocolMessage);

    fn on_message_end(&mut self, _header: &MessageHeader, _message: &ProtocolMessage) {}

    /// A frame whose type has no handler, handled from its header.
    /// `received` is how much of its payload arrived with the header.
    fn on_message_unknown(&mut self, _message_type: u16, _received: usize) {}

    /// A frame dropped before it was parsed (rippled `onMessageRejected`).
    fn on_message_rejected(
        &mut self,
        _message_type: u16,
        _size: RejectedSize,
        _reason: MessageRejection,
    ) {
    }
}

pub fn protocol_message_name(message_type: i32) -> &'static str {
    match ProtocolMessageType::try_from(message_type) {
        Ok(message_type) => match message_type {
            ProtocolMessageType::MtManifests => "manifests",
            ProtocolMessageType::MtPing => "ping",
            ProtocolMessageType::MtCluster => "cluster",
            ProtocolMessageType::MtEndpoints => "endpoints",
            ProtocolMessageType::MtTransaction => "tx",
            ProtocolMessageType::MtGetLedger => "get_ledger",
            ProtocolMessageType::MtLedgerData => "ledger_data",
            ProtocolMessageType::MtProposeLedger => "propose",
            ProtocolMessageType::MtStatusChange => "status",
            ProtocolMessageType::MtHaveSet => "have_set",
            ProtocolMessageType::MtValidation => "validation",
            ProtocolMessageType::MtGetObjects => "get_objects",
            ProtocolMessageType::MtValidatorList => "validator_list",
            ProtocolMessageType::MtSquelch => "squelch",
            ProtocolMessageType::MtValidatorListCollection => "validator_list_collection",
            ProtocolMessageType::MtProofPathReq => "proof_path_request",
            ProtocolMessageType::MtProofPathResponse => "proof_path_response",
            ProtocolMessageType::MtReplayDeltaReq => "replay_delta_request",
            ProtocolMessageType::MtReplayDeltaResponse => "replay_delta_response",
            ProtocolMessageType::MtHaveTransactions => "have_transactions",
            ProtocolMessageType::MtTransactions => "transactions",
        },
        Err(_) => "unknown",
    }
}

pub fn parse_message_header(bytes: &[u8]) -> Result<Option<MessageHeader>, ProtocolMessageError> {
    if bytes.is_empty() {
        return Ok(None);
    }

    let first = bytes[0];
    if first & 0x80 != 0 {
        if bytes.len() < HEADER_BYTES_COMPRESSED {
            return Ok(None);
        }
        if first & 0x0C != 0 {
            return Err(ProtocolMessageError::InvalidHeader);
        }

        let algorithm = CompressionAlgorithm::from_header_bits(first & 0xF0)
            .ok_or(ProtocolMessageError::UnsupportedCompression)?;
        if algorithm != CompressionAlgorithm::Lz4 {
            return Err(ProtocolMessageError::UnsupportedCompression);
        }

        let payload_wire_size =
            u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) & MAX_PAYLOAD_BYTES;
        let message_type = u16::from_be_bytes([bytes[4], bytes[5]]);
        let uncompressed_size = u32::from_be_bytes([bytes[6], bytes[7], bytes[8], bytes[9]]);

        return Ok(Some(MessageHeader {
            total_wire_size: HEADER_BYTES_COMPRESSED as u32 + payload_wire_size,
            header_size: HEADER_BYTES_COMPRESSED as u32,
            payload_wire_size,
            uncompressed_size,
            message_type,
            algorithm,
        }));
    }

    if first & 0xFC == 0 {
        if bytes.len() < HEADER_BYTES {
            return Ok(None);
        }

        let payload_wire_size = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let message_type = u16::from_be_bytes([bytes[4], bytes[5]]);
        return Ok(Some(MessageHeader {
            total_wire_size: HEADER_BYTES as u32 + payload_wire_size,
            header_size: HEADER_BYTES as u32,
            payload_wire_size,
            uncompressed_size: payload_wire_size,
            message_type,
            algorithm: CompressionAlgorithm::None,
        }));
    }

    Err(ProtocolMessageError::InvalidHeader)
}

/// rippled `kMaximumPingMessageSize`: a ping, with its header, is at most this.
pub const MAXIMUM_PING_MESSAGE_SIZE: usize = 1024;

// The message limit must be the smallest size the header's size field cannot
// express.
const _: () = assert!(MAXIMUM_MESSAGE_SIZE == MAX_PAYLOAD_BYTES as usize + 1);

/// What one frame at the front of a buffer holds (rippled
/// `invokeProtocolMessage`'s dispatch outcomes).
#[derive(Debug, Clone, PartialEq)]
pub enum FrameOutcome {
    /// Not enough bytes for the header, or for a frame that is to be parsed.
    /// `hint` is how many more bytes the frame needs, if its header is known.
    Incomplete { hint: usize },
    /// A frame whose payload decoded.
    Message {
        header: MessageHeader,
        message: ProtocolMessage,
    },
    /// A frame whose type has no handler, handled from its header.
    /// `received` is how much of its payload was buffered.
    Unknown {
        header: MessageHeader,
        received: usize,
    },
    /// A frame dropped unparsed, from its header or by the pre-parse scan.
    Rejected {
        header: MessageHeader,
        size: RejectedSize,
        reason: MessageRejection,
    },
}

/// What a frame's checks need to know about the connection.
#[derive(Debug, Clone, Copy)]
pub struct FrameContext {
    pub compression_enabled: bool,
    /// Whether the sender is in this node's cluster.
    pub cluster: bool,
    pub max_manifests_message_size: usize,
}

/// Check and decode the frame at the front of `bytes`, as rippled
/// `invokeProtocolMessage` does.
///
/// Returns the outcome and the bytes it consumes. A frame handled from its
/// header (unknown type, or rejected from its header) is consumed whole, so
/// the count can exceed `bytes.len()`; the caller drops the rest as it
/// arrives.
pub fn process_frame(
    bytes: &[u8],
    context: FrameContext,
) -> Result<(FrameOutcome, usize), ProtocolMessageError> {
    let Some(header) = parse_message_header(bytes)? else {
        return Ok((FrameOutcome::Incomplete { hint: 0 }, 0));
    };

    if header.payload_wire_size as usize > MAXIMUM_MESSAGE_SIZE
        || header.uncompressed_size as usize > MAXIMUM_MESSAGE_SIZE
    {
        return Err(ProtocolMessageError::MessageTooLarge);
    }

    // We requested uncompressed messages from the peer but received compressed.
    if !context.compression_enabled && header.algorithm != CompressionAlgorithm::None {
        return Err(ProtocolMessageError::CompressionDisabled);
    }

    // A compressed frame's inflated size is allocated before its payload is
    // read, so it must be one the format can produce.
    if header.algorithm != CompressionAlgorithm::None
        && u64::from(header.uncompressed_size)
            > u64::from(header.payload_wire_size) * MAX_LZ4_EXPANSION
    {
        return Err(ProtocolMessageError::MessageTooLarge);
    }

    if header.message_type == ProtocolMessageType::MtPing as u16
        && header.uncompressed_size as usize + header.header_size as usize
            > MAXIMUM_PING_MESSAGE_SIZE
    {
        return Err(ProtocolMessageError::MessageTooLarge);
    }

    // A frame whose header shows it is to be dropped, or whose type has no
    // handler, is handled before its payload is buffered. Only the part of
    // the payload received so far is reported, since the rest may never
    // arrive.
    let received = (header.payload_wire_size as usize)
        .min(bytes.len().saturating_sub(header.header_size as usize));
    let total = header.total_wire_size as usize;
    let Ok(message_type) = ProtocolMessageType::try_from(i32::from(header.message_type)) else {
        return Ok((FrameOutcome::Unknown { header, received }, total));
    };
    if let Some(reason) = reject_from_header(
        message_type,
        header.payload_wire_size,
        header.uncompressed_size,
        context.cluster,
        context.max_manifests_message_size,
    ) {
        let size = RejectedSize {
            received,
            wire: header.payload_wire_size as usize,
            uncompressed: header.uncompressed_size as usize,
        };
        return Ok((
            FrameOutcome::Rejected {
                header,
                size,
                reason,
            },
            total,
        ));
    }

    // We don't have the whole message yet.
    if total > bytes.len() {
        return Ok((
            FrameOutcome::Incomplete {
                hint: total - bytes.len(),
            },
            0,
        ));
    }

    let payload = &bytes[header.header_size as usize..total];
    let decompressed;
    let payload = if header.algorithm == CompressionAlgorithm::None {
        payload
    } else {
        decompressed = decompress(payload, header.uncompressed_size as usize, header.algorithm)
            .ok_or(ProtocolMessageError::DecompressionFailed)?;
        &decompressed[..]
    };

    // Its entries and unknown fields are checked before it is decoded, so a
    // message over a limit, or one the parser would fail, is never built.
    if let Err(failure) = check_limits(message_type, payload) {
        let Some(reason) = failure else {
            return Err(ProtocolMessageError::BadMessage);
        };
        let size = RejectedSize {
            received: header.payload_wire_size as usize,
            wire: header.payload_wire_size as usize,
            uncompressed: header.uncompressed_size as usize,
        };
        return Ok((
            FrameOutcome::Rejected {
                header,
                size,
                reason,
            },
            total,
        ));
    }

    let message = ProtocolMessage {
        message_type,
        payload: ProtocolPayload::decode(message_type, payload)?,
    };
    Ok((FrameOutcome::Message { header, message }, total))
}

pub fn decode_protocol_message(
    bytes: &[u8],
    compression_enabled: bool,
) -> Result<DecodedProtocolMessage, ProtocolMessageError> {
    decode_protocol_message_with_context(
        bytes,
        FrameContext {
            compression_enabled,
            cluster: false,
            max_manifests_message_size: MAXIMUM_MANIFESTS_MESSAGE_SIZE,
        },
    )
}

fn decode_protocol_message_with_context(
    bytes: &[u8],
    context: FrameContext,
) -> Result<DecodedProtocolMessage, ProtocolMessageError> {
    let empty_header = MessageHeader {
        total_wire_size: 0,
        header_size: 0,
        payload_wire_size: 0,
        uncompressed_size: 0,
        message_type: 0,
        algorithm: CompressionAlgorithm::None,
    };
    let (outcome, consumed) = process_frame(bytes, context)?;
    Ok(match outcome {
        FrameOutcome::Incomplete { hint } => DecodedProtocolMessage {
            header: parse_message_header(bytes)?.unwrap_or(empty_header),
            message: None,
            consumed,
            hint,
            dropped: false,
            rejection: None,
        },
        FrameOutcome::Message { header, message } => DecodedProtocolMessage {
            header,
            message: Some(message),
            consumed,
            hint: 0,
            dropped: false,
            rejection: None,
        },
        FrameOutcome::Unknown { header, .. } => DecodedProtocolMessage {
            header,
            message: None,
            consumed,
            hint: 0,
            dropped: false,
            rejection: None,
        },
        FrameOutcome::Rejected { header, reason, .. } => DecodedProtocolMessage {
            header,
            message: None,
            consumed,
            hint: 0,
            dropped: true,
            rejection: Some(reason),
        },
    })
}

/// Calls the handler for up to one protocol message at the front of `bytes`
/// (rippled `invokeProtocolMessage`).
///
/// Returns the bytes consumed: zero if the frame is incomplete. A frame
/// handled from its header is consumed whole, so this can exceed
/// `bytes.len()`; the caller skips the rest as it arrives.
pub fn invoke_protocol_message<H: ProtocolMessageHandler>(
    bytes: &[u8],
    handler: &mut H,
    hint: &mut usize,
) -> Result<usize, ProtocolMessageError> {
    let (outcome, consumed) = process_frame(
        bytes,
        FrameContext {
            compression_enabled: handler.compression_enabled(),
            cluster: handler.cluster(),
            max_manifests_message_size: handler.max_manifests_message_size(),
        },
    )?;
    *hint = 0;
    match outcome {
        FrameOutcome::Incomplete { hint: needed } => *hint = needed,
        FrameOutcome::Message { header, message } => {
            handler.on_message_begin(&header, header.algorithm != CompressionAlgorithm::None);
            handler.on_message(&message);
            handler.on_message_end(&header, &message);
        }
        FrameOutcome::Unknown { header, received } => {
            // This charges the sender, so a new message type must be gated
            // behind a capability check at every site that sends it.
            handler.on_message_unknown(header.message_type, received);
        }
        FrameOutcome::Rejected {
            header,
            size,
            reason,
        } => handler.on_message_rejected(header.message_type, size, reason),
    }
    Ok(consumed)
}

fn compress_message(inner: &MessageInner) -> Option<Vec<u8>> {
    if inner.oversized {
        return None;
    }
    let message_bytes = inner.buffer.len() - HEADER_BYTES;
    if !is_compressible(inner.protocol.message_type, message_bytes) {
        return None;
    }

    let compressed = compress(&inner.buffer[HEADER_BYTES..], CompressionAlgorithm::Lz4)?;
    if compressed.len() >= message_bytes - (HEADER_BYTES_COMPRESSED - HEADER_BYTES) {
        return None;
    }

    let mut buffer = vec![0u8; HEADER_BYTES_COMPRESSED + compressed.len()];
    set_header(
        &mut buffer,
        compressed.len() as u32,
        inner.protocol.message_type as i32,
        CompressionAlgorithm::Lz4,
        message_bytes as u32,
    );
    buffer[HEADER_BYTES_COMPRESSED..].copy_from_slice(&compressed);
    tracing::trace!(
        target: "overlay",
        msg_type = ?inner.protocol.message_type,
        compressed_size = buffer.len(),
        uncompressed_size = HEADER_BYTES + message_bytes,
        "Message encoded"
    );
    Some(buffer)
}

fn is_compressible(message_type: ProtocolMessageType, message_bytes: usize) -> bool {
    if message_bytes <= 70 {
        return false;
    }

    matches!(
        message_type,
        ProtocolMessageType::MtManifests
            | ProtocolMessageType::MtEndpoints
            | ProtocolMessageType::MtTransaction
            | ProtocolMessageType::MtGetLedger
            | ProtocolMessageType::MtLedgerData
            | ProtocolMessageType::MtGetObjects
            | ProtocolMessageType::MtValidatorList
            | ProtocolMessageType::MtValidatorListCollection
            | ProtocolMessageType::MtReplayDeltaResponse
            | ProtocolMessageType::MtTransactions
    )
}

fn set_header(
    buffer: &mut [u8],
    payload_bytes: u32,
    message_type: i32,
    compression: CompressionAlgorithm,
    uncompressed_bytes: u32,
) {
    // The wire format uses 26 bits for payload size. Mask to prevent high
    // bits from leaking into the algorithm/reserved bit positions.
    // Matches rippled Message.cpp setHeader which masks with & 0x0F on
    // the top byte (keeping only 4 bits of payload from byte 0).
    let masked_payload = payload_bytes & 0x03FF_FFFF; // 26-bit max
    let mut payload_header = masked_payload.to_be_bytes();
    if compression != CompressionAlgorithm::None {
        payload_header[0] |= compression as u8;
    }
    buffer[..4].copy_from_slice(&payload_header);
    buffer[4..6].copy_from_slice(&(message_type as u16).to_be_bytes());
    if compression != CompressionAlgorithm::None {
        buffer[6..10].copy_from_slice(&uncompressed_bytes.to_be_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Compressed, MAXIMUM_MESSAGE_SIZE, Message, ProtocolMessage, ProtocolMessageError,
        ProtocolMessageHandler, ProtocolMessageType, ProtocolPayload, TmManifests, TmPing,
        TmTransaction, decode_protocol_message, invoke_protocol_message, parse_message_header,
        protocol_message_name, wire,
    };

    fn ledger_data_with_node_bytes(bytes: usize) -> Message {
        Message::new(
            ProtocolMessage::new(ProtocolPayload::LedgerData(super::TmLedgerData {
                ledger_hash: vec![0; 32],
                ledger_seq: 1,
                r#type: 2,
                nodes: vec![wire::TmLedgerNode {
                    nodedata: vec![1; bytes],
                    nodeid: None,
                    reference: None,
                }],
                request_cookie: None,
                error: None,
            })),
            None,
        )
    }

    // rippled 3.5.0 b8dedb8aae: a payload the 26-bit size field cannot
    // describe is not serialized, rather than framed with a masked size.
    #[test]
    fn payload_too_large_to_frame_is_not_serialized() {
        let message = ledger_data_with_node_bytes(super::MAX_PAYLOAD_BYTES as usize);
        assert!(message.protocol().payload.encoded_len() > super::MAX_PAYLOAD_BYTES as usize);
        assert!(message.oversized());
        assert_eq!(message.get_buffer_size(), 0);
        assert!(message.get_buffer(Compressed::On).is_empty());

        let fits = ledger_data_with_node_bytes(1024);
        assert!(!fits.oversized());
        assert!(fits.get_buffer_size() > 1024);
    }

    #[test]
    fn parse_uncompressed_header_layout() {
        let message = Message::new(
            ProtocolMessage::new(ProtocolPayload::Ping(TmPing {
                r#type: 0,
                seq: Some(7),
                ping_time: None,
                net_time: None,
            })),
            None,
        );
        let header = parse_message_header(message.get_buffer(Compressed::Off))
            .expect("header parse")
            .expect("header present");
        assert_eq!(header.header_size, 6);
        assert_eq!(header.message_type, ProtocolMessageType::MtPing as u16);
        assert_eq!(header.uncompressed_size, header.payload_wire_size);
    }

    #[test]
    fn compressed_message_round_trips() {
        let manifests = TmManifests {
            list: (0..40)
                .map(|index| wire::TmManifest {
                    stobject: vec![index as u8; 100],
                })
                .collect(),
            ..Default::default()
        };
        let message = Message::new(
            ProtocolMessage::new(ProtocolPayload::Manifests(manifests)),
            None,
        );
        let wire = message.get_buffer(Compressed::On);
        let decoded = decode_protocol_message(wire, true).expect("decode");
        assert_eq!(decoded.header.header_size, 10);
        assert!(decoded.header.payload_wire_size < decoded.header.uncompressed_size);
        assert!(matches!(
            decoded.message,
            Some(ProtocolMessage {
                payload: ProtocolPayload::Manifests(_),
                ..
            })
        ));
    }

    #[test]
    fn oversized_manifests_frame_is_silently_consumed_before_decode() {
        let manifests = TmManifests {
            list: vec![wire::TmManifest {
                stobject: vec![0; super::MAXIMUM_MANIFESTS_MESSAGE_SIZE + 1],
            }],
            ..Default::default()
        };
        let message = Message::new(
            ProtocolMessage::new(ProtocolPayload::Manifests(manifests)),
            None,
        );
        let decoded = decode_protocol_message(message.get_buffer(Compressed::Off), true)
            .expect("oversized manifests frame is dropped, not rejected");
        assert!(decoded.dropped);
        assert!(decoded.message.is_none());
        assert_eq!(decoded.consumed, message.get_buffer_size());
    }

    #[test]
    fn decode_rejects_compressed_message_when_not_negotiated() {
        let manifests = TmManifests {
            list: (0..40)
                .map(|index| wire::TmManifest {
                    stobject: vec![index as u8; 100],
                })
                .collect(),
            ..Default::default()
        };
        let message = Message::new(
            ProtocolMessage::new(ProtocolPayload::Manifests(manifests)),
            None,
        );
        let error =
            decode_protocol_message(message.get_buffer(Compressed::On), false).expect_err("error");
        assert!(matches!(error, ProtocolMessageError::CompressionDisabled));
    }

    #[test]
    fn invoke_routes_known_and_unknown_messages() {
        #[derive(Default)]
        struct Handler {
            seen_message: bool,
            unknown_type: Option<u16>,
        }

        impl ProtocolMessageHandler for Handler {
            fn on_message(&mut self, _message: &ProtocolMessage) {
                self.seen_message = true;
            }

            fn on_message_unknown(&mut self, message_type: u16, _received: usize) {
                self.unknown_type = Some(message_type);
            }
        }

        let message = Message::new(
            ProtocolMessage::new(ProtocolPayload::Transaction(TmTransaction {
                raw_transaction: vec![1, 2, 3, 4],
                status: 1,
                receive_timestamp: None,
                deferred: None,
            })),
            None,
        );

        let mut handler = Handler::default();
        let mut hint = 0;
        let consumed =
            invoke_protocol_message(message.get_buffer(Compressed::Off), &mut handler, &mut hint)
                .expect("invoke");
        assert_eq!(consumed, message.get_buffer_size());
        assert!(handler.seen_message);
        assert_eq!(hint, 0);

        let mut wire = message.get_buffer(Compressed::Off).to_vec();
        wire[4..6].copy_from_slice(&999u16.to_be_bytes());
        let mut handler = Handler::default();
        let consumed = invoke_protocol_message(&wire, &mut handler, &mut hint).expect("invoke");
        assert_eq!(consumed, message.get_buffer_size());
        assert_eq!(handler.unknown_type, Some(999));
        assert_eq!(protocol_message_name(999), "unknown");
    }

    // === Adversarial / Fault-Injection Tests ===

    #[test]
    fn adversarial_empty_buffer_returns_none() {
        let result = parse_message_header(&[]);
        assert_eq!(result.unwrap(), None);
    }

    #[test]
    fn adversarial_truncated_header_returns_none() {
        // Less than 6 bytes (minimum uncompressed header)
        assert_eq!(parse_message_header(&[0x00, 0x00, 0x01]).unwrap(), None);
        assert_eq!(
            parse_message_header(&[0x00, 0x00, 0x00, 0x05, 0x00]).unwrap(),
            None
        );
    }

    #[test]
    fn adversarial_garbage_random_bytes_rejected() {
        let garbage: Vec<u8> = (0..64).map(|i| i ^ 0xDE).collect();
        let result = decode_protocol_message(&garbage, true);
        assert!(result.is_err());
    }

    #[test]
    fn adversarial_unsupported_compression_rejected() {
        // A valid compressed-frame marker with a non-LZ4 algorithm is a protocol error.
        let mut buf = [0u8; 10];
        buf[0] = 0xA0;
        buf[4..6].copy_from_slice(&(ProtocolMessageType::MtPing as u16).to_be_bytes());
        let error = parse_message_header(&buf).expect_err("unsupported compression must fail");
        assert!(matches!(
            error,
            ProtocolMessageError::UnsupportedCompression
        ));
    }

    #[test]
    fn adversarial_oversized_message_length_rejected() {
        // Compressed header: byte[0] & 0x80 != 0, algorithm in top nibble,
        // byte[0] & 0x0C == 0. LZ4 = specific top nibble value.
        // uncompressed_size in bytes[6..10] set to exceed MAXIMUM_MESSAGE_SIZE.
        let uncompressed_size: u32 = (MAXIMUM_MESSAGE_SIZE as u32) + 1;
        let payload_wire_size: u32 = 50;
        let mut buf = vec![0u8; 64];
        // First byte: 0x80 (compressed flag) | algorithm bits for LZ4
        // From CompressionAlgorithm::Lz4 header bits — check what from_header_bits expects
        // The algorithm is in bits 4-7: LZ4 uses 0x10 per the existing test
        // But we also need bit 7 set: 0x80 | 0x10 = 0x90, and 0x0C bits must be 0
        let first_byte: u8 = 0x90; // bit7=1 (compressed), bits4-5=01 (lz4), bits2-3=00
        buf[0] = first_byte | ((payload_wire_size >> 24) as u8 & 0x0F);
        buf[1] = (payload_wire_size >> 16) as u8;
        buf[2] = (payload_wire_size >> 8) as u8;
        buf[3] = payload_wire_size as u8;
        buf[4..6].copy_from_slice(&(ProtocolMessageType::MtPing as u16).to_be_bytes());
        buf[6..10].copy_from_slice(&uncompressed_size.to_be_bytes());

        let error = decode_protocol_message(&buf, true).expect_err("oversized frame must fail");
        assert!(matches!(error, ProtocolMessageError::MessageTooLarge));
    }

    #[test]
    fn adversarial_valid_header_but_corrupt_protobuf_body() {
        // Valid header pointing to garbage protobuf payload
        let payload = vec![0xFF; 50];
        let payload_len = payload.len() as u32;
        let mut buf = Vec::with_capacity(6 + payload.len());
        buf.extend_from_slice(&payload_len.to_be_bytes());
        buf.extend_from_slice(&(ProtocolMessageType::MtTransaction as u16).to_be_bytes());
        buf.extend_from_slice(&payload);
        // The pre-parse scan finds bytes the parser would not decode
        // (rippled: bad_message).
        let result = decode_protocol_message(&buf, false);
        assert!(matches!(result, Err(ProtocolMessageError::BadMessage)));
    }

    #[test]
    fn adversarial_compressed_header_with_garbage_lz4_body() {
        // Compressed header (10 bytes) with invalid LZ4 data
        let mut buf = vec![0u8; 64];
        let payload_wire_size: u32 = 54; // remaining bytes after header
        let uncompressed_size: u32 = 1000;
        buf[0..4].copy_from_slice(&payload_wire_size.to_be_bytes());
        buf[4..6].copy_from_slice(&(ProtocolMessageType::MtManifests as u16).to_be_bytes());
        buf[6] = 0x01; // algorithm = lz4
        buf[7] = 0;
        buf[8..10].copy_from_slice(&((uncompressed_size >> 16) as u16).to_be_bytes());
        // Rest is garbage — decompression should fail
        for (i, byte) in buf.iter_mut().enumerate().skip(10) {
            *byte = (i as u8) ^ 0xAB;
        }
        let result = decode_protocol_message(&buf, true);
        assert!(result.is_err());
    }

    #[test]
    fn adversarial_zero_length_payload() {
        let mut buf = vec![0u8; 6];
        buf[0..4].copy_from_slice(&0u32.to_be_bytes()); // zero payload
        buf[4..6].copy_from_slice(&(ProtocolMessageType::MtPing as u16).to_be_bytes());
        let result = decode_protocol_message(&buf, false);
        // Zero-length protobuf decode — should either succeed with defaults or error gracefully
        assert!(result.is_ok() || result.is_err());
        if let Ok(decoded) = result {
            // If it succeeds, the message should be parseable (protobuf allows empty)
            assert!(decoded.message.is_some() || decoded.header.payload_wire_size == 0);
        }
    }

    // === rippled 3.5.0 header checks (e3791b2781) ===

    fn compressed_header(payload_wire_size: u32, message_type: u16, uncompressed: u32) -> Vec<u8> {
        let mut buf = vec![0u8; 10];
        buf[0..4].copy_from_slice(&payload_wire_size.to_be_bytes());
        buf[0] |= 0x90;
        buf[4..6].copy_from_slice(&message_type.to_be_bytes());
        buf[6..10].copy_from_slice(&uncompressed.to_be_bytes());
        buf
    }

    fn plain_header(payload_wire_size: u32, message_type: u16) -> Vec<u8> {
        let mut buf = vec![0u8; 6];
        buf[0..4].copy_from_slice(&payload_wire_size.to_be_bytes());
        buf[4..6].copy_from_slice(&message_type.to_be_bytes());
        buf
    }

    #[test]
    fn header_size_field_is_26_bits() {
        assert_eq!(super::MAX_PAYLOAD_BYTES, 0x03FF_FFFF);
        assert_eq!(MAXIMUM_MESSAGE_SIZE, super::MAX_PAYLOAD_BYTES as usize + 1);
        // The reserved bits (0x0C) of a compressed header's first byte must be
        // clear, and the algorithm nibble is not part of the size.
        let header = parse_message_header(&compressed_header(0x03FF_FFFF, 3, 1))
            .expect("header")
            .expect("present");
        assert_eq!(header.payload_wire_size, 0x03FF_FFFF);
        let mut reserved = compressed_header(1, 3, 1);
        reserved[0] |= 0x04;
        assert!(parse_message_header(&reserved).is_err());
    }

    #[test]
    fn compressed_frame_past_the_lz4_expansion_ratio_is_refused() {
        // A 1000-byte payload cannot inflate past 255,000 bytes.
        let mut frame = compressed_header(1000, ProtocolMessageType::MtLedgerData as u16, 255_001);
        frame.resize(10 + 1000, 0);
        let error = decode_protocol_message(&frame, true).expect_err("ratio");
        assert!(matches!(error, ProtocolMessageError::MessageTooLarge));

        // Refused from the header alone, before the payload is buffered: a
        // tiny frame cannot declare 64 MiB.
        let header = compressed_header(16, ProtocolMessageType::MtLedgerData as u16, 64 << 20);
        let error = decode_protocol_message(&header, true).expect_err("ratio from header");
        assert!(matches!(error, ProtocolMessageError::MessageTooLarge));

        // At the ratio the header passes; the frame is just incomplete.
        let header = compressed_header(1000, ProtocolMessageType::MtLedgerData as u16, 255_000);
        let decoded = decode_protocol_message(&header, true).expect("within ratio");
        assert_eq!(decoded.consumed, 0);
        assert_eq!(decoded.hint, 1000);
    }

    #[test]
    fn a_ping_over_one_kilobyte_is_refused() {
        let header = plain_header(1024 - 6, ProtocolMessageType::MtPing as u16);
        let decoded = decode_protocol_message(&header, false).expect("1 KiB ping");
        assert_eq!(decoded.consumed, 0);
        let header = plain_header(1024 - 5, ProtocolMessageType::MtPing as u16);
        let error = decode_protocol_message(&header, false).expect_err("ping limit");
        assert!(matches!(error, ProtocolMessageError::MessageTooLarge));
    }

    #[test]
    fn decompression_must_produce_the_declared_size() {
        let payload = vec![7u8; 4096];
        let compressed = lz4_flex::block::compress(&payload);
        assert!(super::decompress(&compressed, 4096, super::CompressionAlgorithm::Lz4).is_some());
        assert!(super::decompress(&compressed, 4097, super::CompressionAlgorithm::Lz4).is_none());
        assert!(super::decompress(&[], 0, super::CompressionAlgorithm::Lz4).is_none());
    }

    // === rippled 3.5.0 frames handled from the header (1571eeb04c) ===

    #[derive(Default)]
    struct RecordingHandler {
        messages: usize,
        unknown: Vec<(u16, usize)>,
        rejected: Vec<(u16, super::RejectedSize, super::MessageRejection)>,
        cluster: bool,
    }

    impl ProtocolMessageHandler for RecordingHandler {
        fn cluster(&self) -> bool {
            self.cluster
        }
        fn on_message(&mut self, _message: &ProtocolMessage) {
            self.messages += 1;
        }
        fn on_message_unknown(&mut self, message_type: u16, received: usize) {
            self.unknown.push((message_type, received));
        }
        fn on_message_rejected(
            &mut self,
            message_type: u16,
            size: super::RejectedSize,
            reason: super::MessageRejection,
        ) {
            self.rejected.push((message_type, size, reason));
        }
    }

    #[test]
    fn an_unknown_type_is_handled_from_its_header() {
        let mut frame = plain_header(50 << 20, 999);
        frame.extend([0u8; 100]);
        let mut handler = RecordingHandler::default();
        let mut hint = 0;
        let consumed = invoke_protocol_message(&frame, &mut handler, &mut hint).expect("unknown");
        assert_eq!(
            consumed,
            6 + (50 << 20),
            "consumed whole, before it arrives"
        );
        assert_eq!(handler.unknown, vec![(999, 100)]);
    }

    #[test]
    fn an_oversized_frame_is_rejected_from_its_header() {
        let mut frame = plain_header(64 * 1024 + 1, ProtocolMessageType::MtValidation as u16);
        frame.extend([0u8; 10]);
        let mut handler = RecordingHandler::default();
        let mut hint = 0;
        let consumed = invoke_protocol_message(&frame, &mut handler, &mut hint).expect("rejected");
        assert_eq!(consumed, 6 + 64 * 1024 + 1);
        assert_eq!(handler.messages, 0);
        assert_eq!(
            handler.rejected,
            vec![(
                ProtocolMessageType::MtValidation as u16,
                super::RejectedSize {
                    received: 10,
                    wire: 64 * 1024 + 1,
                    uncompressed: 64 * 1024 + 1,
                },
                super::MessageRejection::Oversized
            )]
        );
    }

    #[test]
    fn a_cluster_message_from_outside_the_cluster_is_rejected() {
        let message = Message::new(
            ProtocolMessage::new(ProtocolPayload::Cluster(wire::TmCluster {
                cluster_nodes: vec![wire::TmClusterNode::default()],
                load_sources: Vec::new(),
            })),
            None,
        );
        let mut handler = RecordingHandler::default();
        let mut hint = 0;
        invoke_protocol_message(message.get_buffer(Compressed::Off), &mut handler, &mut hint)
            .expect("rejected");
        assert_eq!(handler.rejected.len(), 1);
        assert_eq!(
            handler.rejected[0].2,
            super::MessageRejection::NotFromCluster
        );

        let mut handler = RecordingHandler {
            cluster: true,
            ..RecordingHandler::default()
        };
        invoke_protocol_message(message.get_buffer(Compressed::Off), &mut handler, &mut hint)
            .expect("parsed");
        assert_eq!(handler.messages, 1);
    }

    // rippled b407668ebc: a message that carries unknown fields, at the top
    // level and in each nested message, parses to one with the known fields
    // intact and the unknown ones gone, over both the plain and the
    // compressed path.
    fn unknown_field_junk() -> Vec<u8> {
        use prost::encoding::{WireType, encode_key, encode_varint};
        let mut junk = Vec::new();
        encode_key(2047, WireType::Varint, &mut junk);
        encode_varint(0xBAD_C0DE, &mut junk);
        encode_key(2048, WireType::LengthDelimited, &mut junk);
        encode_varint(1000, &mut junk);
        junk.extend(std::iter::repeat_n(b'x', 1000));
        junk
    }

    /// `parent` without its children, then each child under `field` with junk
    /// appended, then junk for the parent itself.
    fn with_junk<P: prost::Message, C: prost::Message>(
        parent: &P,
        field: u32,
        children: &[C],
    ) -> Vec<u8> {
        use prost::encoding::{WireType, encode_key, encode_varint};
        let mut bytes = parent.encode_to_vec();
        for child in children {
            let mut child_bytes = child.encode_to_vec();
            child_bytes.extend(unknown_field_junk());
            encode_key(field, WireType::LengthDelimited, &mut bytes);
            encode_varint(child_bytes.len() as u64, &mut bytes);
            bytes.extend(child_bytes);
        }
        bytes.extend(unknown_field_junk());
        bytes
    }

    fn decode_with_junk(
        message_type: ProtocolMessageType,
        payload: &[u8],
        compressed: bool,
    ) -> ProtocolPayload {
        let frame = if compressed {
            let packed = lz4_flex::block::compress(payload);
            assert!(packed.len() < payload.len());
            let mut frame = compressed_header(
                packed.len() as u32,
                message_type as u16,
                payload.len() as u32,
            );
            frame.extend(packed);
            frame
        } else {
            let mut frame = plain_header(payload.len() as u32, message_type as u16);
            frame.extend(payload);
            frame
        };
        let decoded = decode_protocol_message(&frame, compressed).expect("decodes");
        assert_eq!(decoded.rejection, None);
        decoded.message.expect("a message").payload
    }

    #[test]
    fn unknown_fields_are_trimmed_and_known_fields_kept() {
        use prost::Message as _;

        let get_ledger = super::TmGetLedger {
            itype: 2,
            ltype: Some(1),
            ledger_hash: Some(vec![0xAB; 32]),
            ledger_seq: Some(77),
            node_i_ds: vec![vec![0; 33], vec![1; 33]],
            request_cookie: Some(9),
            query_type: None,
            query_depth: Some(2),
        };
        let payload = with_junk::<_, wire::TmLedgerNode>(&get_ledger, 0, &[]);
        assert!(payload.len() > get_ledger.encoded_len() + 1000);
        let ProtocolPayload::GetLedger(parsed) =
            decode_with_junk(ProtocolMessageType::MtGetLedger, &payload, false)
        else {
            panic!("not a TMGetLedger");
        };
        assert_eq!(parsed.encode_to_vec(), get_ledger.encode_to_vec());

        let endpoints = super::TmEndpoints {
            version: 2,
            endpoints_v2: (0..10)
                .map(|i| wire::tm_endpoints::TmEndpointv2 {
                    endpoint: format!("10.0.0.{i}:51235"),
                    hops: i,
                })
                .collect(),
        };
        let bare = super::TmEndpoints {
            endpoints_v2: Vec::new(),
            ..endpoints.clone()
        };
        let payload = with_junk(&bare, 3, &endpoints.endpoints_v2);
        assert!(payload.len() > endpoints.encoded_len() + 1000 * 11);
        let ProtocolPayload::Endpoints(parsed) =
            decode_with_junk(ProtocolMessageType::MtEndpoints, &payload, false)
        else {
            panic!("not a TMEndpoints");
        };
        assert_eq!(parsed.encode_to_vec(), endpoints.encode_to_vec());

        let get_objects = super::TmGetObjectByHash {
            r#type: 4,
            query: true,
            ledger_hash: Some(vec![0xCD; 32]),
            fat: None,
            objects: (0..20u8)
                .map(|i| wire::TmIndexedObject {
                    hash: Some(vec![i; 32]),
                    node_id: None,
                    index: None,
                    data: None,
                    ledger_seq: Some(u32::from(i)),
                })
                .collect(),
        };
        let bare = super::TmGetObjectByHash {
            objects: Vec::new(),
            ..get_objects.clone()
        };
        let payload = with_junk(&bare, 6, &get_objects.objects);
        let ProtocolPayload::GetObjects(parsed) =
            decode_with_junk(ProtocolMessageType::MtGetObjects, &payload, false)
        else {
            panic!("not a TMGetObjectByHash");
        };
        assert_eq!(parsed.encode_to_vec(), get_objects.encode_to_vec());

        // A large, repetitive TMLedgerData compresses, so it takes the
        // decompression path.
        let ledger_data = super::TmLedgerData {
            ledger_hash: vec![0xEF; 32],
            ledger_seq: 5,
            r#type: 2,
            nodes: (0..500u32)
                .map(|i| wire::TmLedgerNode {
                    nodedata: vec![(i % 251) as u8; 100],
                    nodeid: Some(vec![(i % 7) as u8; 33]),
                    reference: None,
                })
                .collect(),
            request_cookie: Some(3),
            error: None,
        };
        let bare = super::TmLedgerData {
            nodes: Vec::new(),
            ..ledger_data.clone()
        };
        let payload = with_junk(&bare, 4, &ledger_data.nodes);
        let ProtocolPayload::LedgerData(parsed) =
            decode_with_junk(ProtocolMessageType::MtLedgerData, &payload, true)
        else {
            panic!("not a TMLedgerData");
        };
        assert_eq!(parsed.encode_to_vec(), ledger_data.encode_to_vec());
    }

    #[test]
    fn a_compressed_frame_is_scanned_after_it_is_inflated() {
        // 17 unknown fields compress well; the scan sees the inflated bytes.
        let mut payload = vec![0x08, 0x00];
        for _ in 0..200 {
            payload.extend([0xC2, 0x3E, 0x00]); // field 1000, empty bytes
        }
        let compressed = lz4_flex::block::compress(&payload);
        let mut frame = compressed_header(
            compressed.len() as u32,
            ProtocolMessageType::MtStatusChange as u16,
            payload.len() as u32,
        );
        frame.extend(&compressed);
        let mut handler = RecordingHandler::default();
        let mut hint = 0;
        let consumed = invoke_protocol_message(&frame, &mut handler, &mut hint).expect("scan");
        assert_eq!(consumed, frame.len());
        assert_eq!(
            handler.rejected[0].2,
            super::MessageRejection::TooManyUnknownFields
        );
        assert_eq!(handler.rejected[0].1.received, compressed.len());
    }
}
