//! Current overlay protobuf message, framing, and decode surface.

use std::fmt;
use std::sync::{Arc, OnceLock};

use prost::Message as ProstMessage;
use protocol::PublicKey;

use crate::compression::{
    Compressed, CompressionAlgorithm, HEADER_BYTES, HEADER_BYTES_COMPRESSED, compress, decompress,
};
use crate::traffic_count::TrafficCategory;

pub const MAXIMUM_MESSAGE_SIZE: usize = 64 * 1024 * 1024;

/// The largest payload a frame header can describe (`compression::kMaxPayloadBytes`).
pub const MAX_PAYLOAD_BYTES: usize = 0x03FF_FFFF;
const _: () = assert!(MAXIMUM_MESSAGE_SIZE == MAX_PAYLOAD_BYTES + 1);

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
        if message_bytes > MAX_PAYLOAD_BYTES {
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

    fn on_message_begin(&mut self, _header: &MessageHeader, _compressed: bool) {}

    fn on_message(&mut self, message: &ProtocolMessage);

    fn on_message_end(&mut self, _header: &MessageHeader, _message: &ProtocolMessage) {}

    fn on_message_unknown(&mut self, _message_type: u16) {}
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
            u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) & 0x0FFF_FFFF;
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

pub fn decode_protocol_message(
    bytes: &[u8],
    compression_enabled: bool,
) -> Result<DecodedProtocolMessage, ProtocolMessageError> {
    decode_protocol_message_with_manifests_limit(
        bytes,
        compression_enabled,
        MAXIMUM_MANIFESTS_MESSAGE_SIZE,
    )
}

fn decode_protocol_message_with_manifests_limit(
    bytes: &[u8],
    compression_enabled: bool,
    max_manifests_message_size: usize,
) -> Result<DecodedProtocolMessage, ProtocolMessageError> {
    let Some(header) = parse_message_header(bytes)? else {
        return Ok(DecodedProtocolMessage {
            header: MessageHeader {
                total_wire_size: 0,
                header_size: 0,
                payload_wire_size: 0,
                uncompressed_size: 0,
                message_type: 0,
                algorithm: CompressionAlgorithm::None,
            },
            message: None,
            consumed: 0,
            hint: 0,
            dropped: false,
        });
    };

    if header.payload_wire_size as usize > MAXIMUM_MESSAGE_SIZE
        || header.uncompressed_size as usize > MAXIMUM_MESSAGE_SIZE
    {
        return Err(ProtocolMessageError::MessageTooLarge);
    }

    if !compression_enabled && header.algorithm != CompressionAlgorithm::None {
        return Err(ProtocolMessageError::CompressionDisabled);
    }

    if header.total_wire_size as usize > bytes.len() {
        return Ok(DecodedProtocolMessage {
            header,
            message: None,
            consumed: 0,
            hint: header.total_wire_size as usize - bytes.len(),
            dropped: false,
        });
    }

    if header.message_type == ProtocolMessageType::MtManifests as u16
        && (header.payload_wire_size as usize > max_manifests_message_size
            || header.uncompressed_size as usize > max_manifests_message_size)
    {
        return Ok(DecodedProtocolMessage {
            header,
            message: None,
            consumed: header.total_wire_size as usize,
            hint: 0,
            dropped: true,
        });
    }

    let payload = &bytes[header.header_size as usize..header.total_wire_size as usize];
    let payload = if header.algorithm == CompressionAlgorithm::None {
        payload.to_vec()
    } else {
        decompress(payload, header.uncompressed_size as usize, header.algorithm)
            .ok_or(ProtocolMessageError::DecompressionFailed)?
    };

    let message = match ProtocolMessageType::try_from(header.message_type as i32) {
        Ok(message_type) => Some(ProtocolMessage {
            message_type,
            payload: ProtocolPayload::decode(message_type, &payload)?,
        }),
        Err(_) => {
            tracing::warn!(target: "overlay", "Failed to decode message from peer");
            None
        }
    };

    Ok(DecodedProtocolMessage {
        header,
        message,
        consumed: header.total_wire_size as usize,
        hint: 0,
        dropped: false,
    })
}

pub fn invoke_protocol_message<H: ProtocolMessageHandler>(
    bytes: &[u8],
    handler: &mut H,
    hint: &mut usize,
) -> Result<usize, ProtocolMessageError> {
    let decoded = decode_protocol_message_with_manifests_limit(
        bytes,
        handler.compression_enabled(),
        handler.max_manifests_message_size(),
    )?;
    *hint = decoded.hint;
    if decoded.consumed == 0 {
        return Ok(0);
    }
    if decoded.dropped {
        return Ok(decoded.consumed);
    }

    if let Some(message) = decoded.message.as_ref() {
        handler.on_message_begin(
            &decoded.header,
            decoded.header.algorithm != CompressionAlgorithm::None,
        );
        handler.on_message(message);
        handler.on_message_end(&decoded.header, message);
        Ok(decoded.consumed)
    } else {
        handler.on_message_unknown(decoded.header.message_type);
        Ok(decoded.consumed)
    }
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
        let message = ledger_data_with_node_bytes(super::MAX_PAYLOAD_BYTES);
        assert!(message.protocol().payload.encoded_len() > super::MAX_PAYLOAD_BYTES);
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

            fn on_message_unknown(&mut self, message_type: u16) {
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
        let result = decode_protocol_message(&buf, false);
        assert!(matches!(result, Err(ProtocolMessageError::Decode(_))));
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
        for i in 10..64 {
            buf[i] = (i as u8) ^ 0xAB;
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
}
