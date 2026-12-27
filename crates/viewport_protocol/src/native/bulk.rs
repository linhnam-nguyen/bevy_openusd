//! Shared binary frame codec and wire metadata contracts for bulk native
//! read-model delivery between the local host and frontend client.

use std::error::Error;
use std::fmt;
use std::io;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::NativeReply;
use crate::{PROTOCOL_VERSION, SessionId};

/// Four-byte magic prefix identifying a portable bulk native reply frame.
pub const BULK_FRAME_MAGIC: [u8; 4] = *b"NMB1";
/// Local schema version of the bulk binary frame header and descriptor wire contract.
pub const BULK_FRAME_VERSION: u16 = 1;
/// Fixed byte length of the little-endian binary frame header.
pub const BULK_HEADER_BYTES: usize = 32;
/// Numeric codec identifier for UTF-8 JSON `NativeReply` frame bodies.
pub const BULK_CODEC_NATIVE_REPLY_JSON_UTF8_V1: u16 = 1;
/// Minimum encoded frame size eligible for bulk transfer instead of inline JSON.
pub const BULK_MIN_BYTES: usize = 256 * 1024;
/// Maximum permitted total frame length (header plus payload).
pub const MAX_BULK_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// Maximum permitted byte length of a serialized `BulkDescriptor` JSON envelope.
pub const MAX_BULK_DESCRIPTOR_BYTES: usize = 4 * 1024;
/// Maximum unsigned integer representable without precision loss in JavaScript `Number`.
pub const MAX_SAFE_JS_INTEGER: u64 = 9_007_199_254_740_991;
const MAX_BULK_SCOPE_STRING_BYTES: usize = 256;
const MAX_BULK_OFFER_ID_BYTES: usize = 64;
/// Application protocol version carried in bulk frame headers and descriptors.
pub const BULK_APP_PROTOCOL_VERSION: u32 = PROTOCOL_VERSION as u32;

const MAX_U64_DECIMAL_LEN: usize = 20;

/// Transport route negotiated or selected for bulk native read-model delivery.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BulkMode {
    #[default]
    LegacyJson,
    RawBytes,
    SharedReadOnly,
}

/// Payload encoding carried inside a bulk binary frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BulkCodec {
    NativeReplyJsonUtf8V1,
}

/// Wire error codes returned by bulk transport validation and host commands.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BulkErrorCode {
    NotSupported,
    WrongScope,
    BadVersion,
    BadSize,
    Budget,
    BadDescriptor,
    StaleOffer,
    Timeout,
    TransportFailure,
    DecodeFailure,
    Closing,
}

impl fmt::Display for BulkErrorCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::NotSupported => "bulk transport is not supported",
            Self::WrongScope => "bulk transfer scope does not match active host state",
            Self::BadVersion => "bulk schema or protocol version mismatch",
            Self::BadSize => "bulk payload size is outside allowed bounds",
            Self::Budget => "bulk transport memory budget exceeded",
            Self::BadDescriptor => "bulk transfer descriptor is invalid",
            Self::StaleOffer => "bulk offer is stale or expired",
            Self::Timeout => "bulk transfer deadline expired",
            Self::TransportFailure => "bulk transport operation failed",
            Self::DecodeFailure => "bulk frame decode failed",
            Self::Closing => "native host is closing",
        };
        formatter.write_str(label)
    }
}

impl Error for BulkErrorCode {}

/// Client cancellation intent for an in-flight bulk transfer or offer lease.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BulkCancelAction {
    CancelSharedAttempt,
    CancelOffer,
}

/// Correlation scope binding an offer to a single attachment, session,
/// document generation, and retained mailbox ticket.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BulkScope {
    pub attachment: String,
    pub session: SessionId,
    #[serde(with = "decimal_u64")]
    pub document_epoch: u64,
    #[serde(with = "decimal_u64")]
    pub ticket: u64,
}

/// Wire metadata describing a single offered bulk binary frame.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BulkDescriptor {
    pub schema_version: u16,
    pub app_protocol_version: u32,
    pub offer_id: String,
    pub scope: BulkScope,
    pub codec: BulkCodec,
    pub payload_bytes: u32,
    pub route: BulkMode,
}

/// Host-reported bulk transport capabilities and effective route selection.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct NativeBulkCapabilities {
    pub supported_versions: Vec<u16>,
    pub raw: bool,
    pub shared_read_only: bool,
    pub max_payload_bytes: u32,
    pub preferred_min_bytes: u32,
    pub effective: BulkMode,
    pub unavailable_reason: Option<BulkErrorCode>,
    #[serde(with = "decimal_u64")]
    pub document_epoch: u64,
}

/// Response from a bulk-capable live poll: either an inline reply or an offer
/// descriptor referencing a retained binary frame.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BulkPollResult<Activation> {
    Inline { reply: Box<NativeReply<Activation>> },
    Offer { descriptor: BulkDescriptor },
}

/// Outcome of scheduling a one-shot read-only shared-buffer post.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BulkPostResult {
    Posted { offer_id: String },
    Unavailable { code: BulkErrorCode },
}

/// Parsed fields of the fixed 32-byte little-endian bulk frame header.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct BulkFrameHeader {
    magic: [u8; 4],
    schema_version: u16,
    header_len: u16,
    app_protocol_version: u32,
    codec: u16,
    reserved_flags: u16,
    body_len: u32,
    reserved: u32,
    ticket: u64,
}

/// Returns `true` when `value` is representable without precision loss as a
/// JavaScript `Number`.
#[must_use]
pub const fn is_safe_js_u64(value: u64) -> bool {
    value <= MAX_SAFE_JS_INTEGER
}

/// Parses a canonical unsigned decimal string representing a `u64`.
/// Rejects empty strings, leading zeros (`"00"`, `"01"`), signs, whitespace,
/// strings longer than 20 digits, and values overflowing `u64::MAX`.
fn parse_canonical_u64(raw: &str) -> Result<u64, BulkErrorCode> {
    if raw.is_empty() || raw.len() > MAX_U64_DECIMAL_LEN {
        return Err(BulkErrorCode::BadDescriptor);
    }
    let bytes = raw.as_bytes();
    if bytes.len() > 1 && bytes[0] == b'0' {
        return Err(BulkErrorCode::BadDescriptor);
    }
    if !bytes.iter().all(u8::is_ascii_digit) {
        return Err(BulkErrorCode::BadDescriptor);
    }
    raw.parse::<u64>().map_err(|_| BulkErrorCode::BadDescriptor)
}

/// Validates that a `BulkScope` contains non-empty bounded identifiers and a
/// nonzero document epoch.
pub fn validate_scope(scope: &BulkScope) -> Result<(), BulkErrorCode> {
    if scope.attachment.is_empty()
        || scope.attachment.len() > MAX_BULK_SCOPE_STRING_BYTES
        || scope.session.0.is_empty()
        || scope.session.0.len() > MAX_BULK_SCOPE_STRING_BYTES
        || scope.document_epoch == 0
    {
        return Err(BulkErrorCode::BadDescriptor);
    }
    Ok(())
}

/// Validates descriptor versions, identifiers, route, and checked frame length
/// bounds against `max_frame_bytes`.
fn validate_descriptor(
    descriptor: &BulkDescriptor,
    max_frame_bytes: usize,
) -> Result<(), BulkErrorCode> {
    if descriptor.schema_version != BULK_FRAME_VERSION
        || descriptor.app_protocol_version != BULK_APP_PROTOCOL_VERSION
    {
        return Err(BulkErrorCode::BadVersion);
    }
    if descriptor.offer_id.is_empty() || descriptor.offer_id.len() > MAX_BULK_OFFER_ID_BYTES {
        return Err(BulkErrorCode::BadDescriptor);
    }
    validate_scope(&descriptor.scope)?;
    if descriptor.route == BulkMode::LegacyJson {
        return Err(BulkErrorCode::BadDescriptor);
    }
    let payload_len =
        usize::try_from(descriptor.payload_bytes).map_err(|_| BulkErrorCode::BadSize)?;
    if payload_len == 0 {
        return Err(BulkErrorCode::BadSize);
    }
    let total_len = BULK_HEADER_BYTES
        .checked_add(payload_len)
        .ok_or(BulkErrorCode::BadSize)?;
    if total_len > max_frame_bytes {
        return Err(BulkErrorCode::BadSize);
    }
    Ok(())
}

/// Validates and serializes a `BulkDescriptor` to bounded JSON.
pub fn encode_descriptor_json(descriptor: &BulkDescriptor) -> Result<String, BulkErrorCode> {
    validate_descriptor(descriptor, MAX_BULK_FRAME_BYTES)?;
    let encoded = serde_json::to_string(descriptor).map_err(|_| BulkErrorCode::BadDescriptor)?;
    if encoded.len() > MAX_BULK_DESCRIPTOR_BYTES {
        return Err(BulkErrorCode::BadDescriptor);
    }
    Ok(encoded)
}

/// Parses and validates a bounded JSON `BulkDescriptor`.
pub fn parse_descriptor_json(raw: &str) -> Result<BulkDescriptor, BulkErrorCode> {
    if raw.is_empty() || raw.len() > MAX_BULK_DESCRIPTOR_BYTES {
        return Err(BulkErrorCode::BadDescriptor);
    }
    let descriptor: BulkDescriptor =
        serde_json::from_str(raw).map_err(|_| BulkErrorCode::BadDescriptor)?;
    validate_descriptor(&descriptor, MAX_BULK_FRAME_BYTES)?;
    Ok(descriptor)
}

/// Validates that `reply` is an eligible retained live `Polled` delivery
/// matching `ticket`.
fn require_eligible_live_polled_wrapper<Activation>(
    reply: &NativeReply<Activation>,
    ticket: u64,
) -> Result<(), BulkErrorCode> {
    match reply {
        NativeReply::RetirementDelivery {
            ticket: actual_ticket,
            reply: inner,
        } if *actual_ticket == ticket && matches!(inner.as_ref(), NativeReply::Polled { .. }) => {
            Ok(())
        }
        _ => Err(BulkErrorCode::BadDescriptor),
    }
}

/// Writes the 32-byte little-endian bulk header into the start of `dst`.
fn write_frame_header(
    dst: &mut [u8],
    app_protocol_version: u32,
    body_len: u32,
    ticket: u64,
) -> Result<(), BulkErrorCode> {
    let header = dst
        .get_mut(..BULK_HEADER_BYTES)
        .ok_or(BulkErrorCode::BadSize)?;
    let header_len_u16 = u16::try_from(BULK_HEADER_BYTES).map_err(|_| BulkErrorCode::BadSize)?;
    header[0..4].copy_from_slice(&BULK_FRAME_MAGIC);
    header[4..6].copy_from_slice(&BULK_FRAME_VERSION.to_le_bytes());
    header[6..8].copy_from_slice(&header_len_u16.to_le_bytes());
    header[8..12].copy_from_slice(&app_protocol_version.to_le_bytes());
    header[12..14].copy_from_slice(&BULK_CODEC_NATIVE_REPLY_JSON_UTF8_V1.to_le_bytes());
    header[14..16].copy_from_slice(&0u16.to_le_bytes());
    header[16..20].copy_from_slice(&body_len.to_le_bytes());
    header[20..24].copy_from_slice(&0u32.to_le_bytes());
    header[24..32].copy_from_slice(&ticket.to_le_bytes());
    Ok(())
}

/// Parses the 32-byte little-endian bulk header from a bounded frame slice.
fn parse_frame_header(bytes: &[u8]) -> Result<BulkFrameHeader, BulkErrorCode> {
    if bytes.len() < BULK_HEADER_BYTES || bytes.len() > MAX_BULK_FRAME_BYTES {
        return Err(BulkErrorCode::BadSize);
    }
    let magic_slice = bytes.get(0..4).ok_or(BulkErrorCode::BadSize)?;
    let magic: [u8; 4] = magic_slice.try_into().map_err(|_| BulkErrorCode::BadSize)?;
    Ok(BulkFrameHeader {
        magic,
        schema_version: read_u16_le(bytes, 4)?,
        header_len: read_u16_le(bytes, 6)?,
        app_protocol_version: read_u32_le(bytes, 8)?,
        codec: read_u16_le(bytes, 12)?,
        reserved_flags: read_u16_le(bytes, 14)?,
        body_len: read_u32_le(bytes, 16)?,
        reserved: read_u32_le(bytes, 20)?,
        ticket: read_u64_le(bytes, 24)?,
    })
}

/// Encodes one retained `NativeReply::RetirementDelivery { ticket, reply: Polled { .. } }`
/// into the portable 32-byte header + UTF-8 JSON binary frame with checked
/// arithmetic and fallible memory reservation.
pub fn encode_retained_frame<Activation: Serialize>(
    reply: &NativeReply<Activation>,
    ticket: u64,
    app_protocol_version: u32,
    max_frame_bytes: usize,
) -> Result<Vec<u8>, BulkErrorCode> {
    require_eligible_live_polled_wrapper(reply, ticket)?;
    let body_limit = max_frame_bytes
        .checked_sub(BULK_HEADER_BYTES)
        .ok_or(BulkErrorCode::BadSize)?;
    if body_limit == 0 || body_limit > u32::MAX as usize {
        return Err(BulkErrorCode::BadSize);
    }
    let mut writer = CappedWriter::new_with_zero_header(BULK_HEADER_BYTES, max_frame_bytes)?;
    if serde_json::to_writer(&mut writer, reply).is_err() {
        return Err(if writer.overflowed {
            BulkErrorCode::BadSize
        } else if writer.allocation_failed {
            BulkErrorCode::Budget
        } else {
            BulkErrorCode::TransportFailure
        });
    }
    let body_len = writer
        .len()
        .checked_sub(BULK_HEADER_BYTES)
        .ok_or(BulkErrorCode::BadSize)?;
    if body_len == 0 || body_len > body_limit {
        return Err(BulkErrorCode::BadSize);
    }
    let body_len_u32 = u32::try_from(body_len).map_err(|_| BulkErrorCode::BadSize)?;
    write_frame_header(
        &mut writer.bytes,
        app_protocol_version,
        body_len_u32,
        ticket,
    )?;
    Ok(writer.into_vec())
}

/// Validates and decodes an owned portable `NMB1` frame into the retained
/// `NativeReply::RetirementDelivery { ticket, reply: Polled { .. } }`.
pub fn decode_retained_frame<Activation: DeserializeOwned>(
    bytes: &[u8],
    expected: &BulkDescriptor,
) -> Result<NativeReply<Activation>, BulkErrorCode> {
    validate_descriptor(expected, MAX_BULK_FRAME_BYTES)?;
    let header = parse_frame_header(bytes)?;
    if header.magic != BULK_FRAME_MAGIC
        || header.schema_version != BULK_FRAME_VERSION
        || usize::from(header.header_len) != BULK_HEADER_BYTES
        || header.app_protocol_version != expected.app_protocol_version
        || header.codec != BULK_CODEC_NATIVE_REPLY_JSON_UTF8_V1
        || header.reserved_flags != 0
        || header.reserved != 0
        || header.body_len == 0
        || header.body_len != expected.payload_bytes
        || header.ticket != expected.scope.ticket
    {
        return Err(BulkErrorCode::BadDescriptor);
    }
    let body_len = usize::try_from(header.body_len).map_err(|_| BulkErrorCode::BadSize)?;
    let expected_len = BULK_HEADER_BYTES
        .checked_add(body_len)
        .ok_or(BulkErrorCode::BadSize)?;
    if expected_len != bytes.len() {
        return Err(BulkErrorCode::BadSize);
    }
    let body = bytes
        .get(BULK_HEADER_BYTES..expected_len)
        .ok_or(BulkErrorCode::BadSize)?;
    if body.last().is_some_and(u8::is_ascii_whitespace) {
        return Err(BulkErrorCode::DecodeFailure);
    }
    let decoded: NativeReply<Activation> =
        serde_json::from_slice(body).map_err(|_| BulkErrorCode::DecodeFailure)?;
    require_eligible_live_polled_wrapper(&decoded, expected.scope.ticket)?;
    Ok(decoded)
}

fn read_u16_le(bytes: &[u8], start: usize) -> Result<u16, BulkErrorCode> {
    let slice = bytes.get(start..start + 2).ok_or(BulkErrorCode::BadSize)?;
    let array: [u8; 2] = slice.try_into().map_err(|_| BulkErrorCode::BadSize)?;
    Ok(u16::from_le_bytes(array))
}

fn read_u32_le(bytes: &[u8], start: usize) -> Result<u32, BulkErrorCode> {
    let slice = bytes.get(start..start + 4).ok_or(BulkErrorCode::BadSize)?;
    let array: [u8; 4] = slice.try_into().map_err(|_| BulkErrorCode::BadSize)?;
    Ok(u32::from_le_bytes(array))
}

fn read_u64_le(bytes: &[u8], start: usize) -> Result<u64, BulkErrorCode> {
    let slice = bytes.get(start..start + 8).ok_or(BulkErrorCode::BadSize)?;
    let array: [u8; 8] = slice.try_into().map_err(|_| BulkErrorCode::BadSize)?;
    Ok(u64::from_le_bytes(array))
}

/// Bounded byte sink enforcing a hard frame byte cap and fallible memory
/// reservation before every write.
struct CappedWriter {
    bytes: Vec<u8>,
    max_bytes: usize,
    overflowed: bool,
    allocation_failed: bool,
}

impl CappedWriter {
    fn new_with_zero_header(header_len: usize, max_bytes: usize) -> Result<Self, BulkErrorCode> {
        if header_len > max_bytes {
            return Err(BulkErrorCode::BadSize);
        }
        let initial_capacity = header_len.max(4096.min(max_bytes));
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(initial_capacity)
            .map_err(|_| BulkErrorCode::Budget)?;
        bytes.resize(header_len, 0);
        Ok(Self {
            bytes,
            max_bytes,
            overflowed: false,
            allocation_failed: false,
        })
    }

    fn len(&self) -> usize {
        self.bytes.len()
    }

    fn into_vec(self) -> Vec<u8> {
        self.bytes
    }
}

impl io::Write for CappedWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let Some(next_len) = self.bytes.len().checked_add(buf.len()) else {
            self.overflowed = true;
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "bulk frame length arithmetic overflow",
            ));
        };
        if next_len > self.max_bytes {
            self.overflowed = true;
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "bulk frame byte cap exceeded",
            ));
        }
        if next_len > self.bytes.capacity() {
            let target_cap = self
                .bytes
                .capacity()
                .saturating_mul(2)
                .max(next_len)
                .min(self.max_bytes);
            let additional = target_cap.saturating_sub(self.bytes.len());
            if self.bytes.try_reserve_exact(additional).is_err() {
                self.allocation_failed = true;
                return Err(io::Error::new(
                    io::ErrorKind::OutOfMemory,
                    "bulk frame allocation budget exhausted",
                ));
            }
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Canonical unsigned decimal string serde codec for `u64` fields crossing the
/// JS/WASM boundary without `Number` precision loss.
mod decimal_u64 {
    use serde::{Deserialize, Deserializer, Serializer};

    use super::parse_canonical_u64;

    pub(super) fn serialize<S>(value: &u64, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&value.to_string())
    }

    pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<u64, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        parse_canonical_u64(&raw)
            .map_err(|_| serde::de::Error::custom("expected canonical unsigned decimal u64 string"))
    }
}

#[cfg(test)]
#[path = "../../tests/unit/native/bulk_tests.rs"]
mod tests;
