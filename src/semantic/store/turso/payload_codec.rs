//! Self-contained, backwards-compatible LZ4 block payload codec for large
//! derived semantic index JSON payloads stored in Turso.
//!
//! Small payloads (< 4 KiB) remain plain UTF-8 `TEXT`. Larger payloads are
//! stored as `BLOB` with an explicit magic header and uncompressed length so
//! existing plain-JSON rows remain 100% readable without schema migration.

use anyhow::{Context, Result, bail, ensure};

const LZ4_MAGIC: &[u8; 8] = b"USDHLZ41";
const LZ4_HEADER_LEN: usize = 16;
const COMPRESS_THRESHOLD_BYTES: usize = 4 * 1024;
const MIN_INITIAL_COMPRESS_CAPACITY: usize = 4 * 1024;
const MAX_INITIAL_COMPRESS_CAPACITY: usize = 32 * 1024 * 1024;
const MAX_DECODED_PAYLOAD_BYTES: usize = 2 * 1024 * 1024 * 1024;
// Every LZ4 block sequence emits at most 255 bytes per compressed byte.
const MAX_LZ4_EXPANSION_FACTOR: usize = 255;
// Cap initial pre-allocation to avoid trusting a corrupted header length up front.
const INITIAL_DECODE_RATIO: usize = 8;

const HASH_LOG: usize = 16;
const HASH_TABLE_SIZE: usize = 1 << HASH_LOG;
const MIN_MATCH: usize = 4;
const MAX_DISTANCE: usize = u16::MAX as usize;
const MFLIMIT: usize = 12;
const LAST_LITERALS: usize = 5;

/// Encodes a JSON payload for Turso storage, using LZ4 block compression when
/// the payload is large enough to benefit from compression and within the
/// decoder's payload ceiling.
pub(super) fn encode_derived_index_payload(json: &str) -> turso::Value {
    let raw = json.as_bytes();
    if raw.len() < COMPRESS_THRESHOLD_BYTES || raw.len() > MAX_DECODED_PAYLOAD_BYTES {
        return turso::Value::Text(json.to_owned());
    }
    let initial_body_cap =
        (raw.len() / 8).clamp(MIN_INITIAL_COMPRESS_CAPACITY, MAX_INITIAL_COMPRESS_CAPACITY);
    let mut encoded = Vec::with_capacity(LZ4_HEADER_LEN.saturating_add(initial_body_cap));
    encoded.extend_from_slice(LZ4_MAGIC);
    encoded.extend_from_slice(&(raw.len() as u64).to_le_bytes());
    lz4_compress_block_into(raw, &mut encoded);
    if encoded.len() >= raw.len() {
        return turso::Value::Text(json.to_owned());
    }
    turso::Value::Blob(encoded)
}

/// Decodes a `derived_indices.index_json` value stored as either legacy plain
/// UTF-8 `TEXT` or compressed `USDHLZ41` `BLOB`.
pub(super) fn decode_derived_index_payload(value: turso::Value) -> Result<String> {
    match value {
        turso::Value::Text(json) => Ok(json),
        turso::Value::Blob(bytes) => {
            ensure!(
                bytes.len() >= LZ4_HEADER_LEN && &bytes[..8] == LZ4_MAGIC,
                "corrupt derived semantic index payload blob: invalid magic header"
            );
            let expected_u64 = u64::from_le_bytes(
                bytes[8..16]
                    .try_into()
                    .expect("header slice has exact length 8"),
            );
            let expected_len = usize::try_from(expected_u64)
                .context("corrupt derived semantic index payload length exceeds platform usize")?;
            ensure!(
                expected_len <= MAX_DECODED_PAYLOAD_BYTES,
                "corrupt derived semantic index payload length {expected_len} exceeds ceiling"
            );
            let decoded = lz4_decompress_block(&bytes[LZ4_HEADER_LEN..], expected_len)
                .context("decompressing derived semantic index payload")?;
            String::from_utf8(decoded)
                .context("corrupt derived semantic index payload: invalid UTF-8")
        }
        other => bail!(
            "corrupt derived semantic index payload column type: expected TEXT or BLOB, found {other:?}"
        ),
    }
}

#[inline]
fn hash4(input: &[u8], pos: usize) -> usize {
    let seq = u32::from_le_bytes([input[pos], input[pos + 1], input[pos + 2], input[pos + 3]]);
    ((seq.wrapping_mul(2_654_435_761)) >> (32 - HASH_LOG)) as usize
}

#[inline]
fn write_extended_len(out: &mut Vec<u8>, mut len: usize) {
    while len >= 255 {
        out.push(255);
        len -= 255;
    }
    out.push(len as u8);
}

fn lz4_compress_block_into(input: &[u8], out: &mut Vec<u8>) {
    let len = input.len();
    if len == 0 {
        return;
    }
    if len < MFLIMIT {
        emit_last_literals(out, input);
        return;
    }

    let mut hash_table = vec![0u32; HASH_TABLE_SIZE];
    let match_limit = len - LAST_LITERALS;
    let mflimit = len - MFLIMIT;

    let mut ip = 0usize;
    let mut anchor = 0usize;
    let mut search_misses = 0usize;

    while ip <= mflimit {
        let h = hash4(input, ip);
        let candidate_plus_one = hash_table[h] as usize;
        hash_table[h] = (ip + 1) as u32;

        if candidate_plus_one > 0 {
            let candidate = candidate_plus_one - 1;
            let distance = ip - candidate;
            if distance > 0
                && distance <= MAX_DISTANCE
                && input[candidate..candidate + MIN_MATCH] == input[ip..ip + MIN_MATCH]
            {
                let mut match_len = MIN_MATCH;
                while ip + match_len < match_limit
                    && input[candidate + match_len] == input[ip + match_len]
                {
                    match_len += 1;
                }

                let lit_len = ip - anchor;
                let extra_match = match_len - MIN_MATCH;
                let token = ((lit_len.min(15) << 4) | extra_match.min(15)) as u8;
                out.push(token);
                if lit_len >= 15 {
                    write_extended_len(out, lit_len - 15);
                }
                out.extend_from_slice(&input[anchor..ip]);
                out.extend_from_slice(&(distance as u16).to_le_bytes());
                if extra_match >= 15 {
                    write_extended_len(out, extra_match - 15);
                }

                ip += match_len;
                anchor = ip;
                search_misses = 0;
                continue;
            }
        }

        search_misses += 1;
        let step = 1 + (search_misses >> 6);
        ip += step;
    }

    emit_last_literals(out, &input[anchor..]);
}

fn emit_last_literals(out: &mut Vec<u8>, literals: &[u8]) {
    let lit_len = literals.len();
    let token = (lit_len.min(15) << 4) as u8;
    out.push(token);
    if lit_len >= 15 {
        write_extended_len(out, lit_len - 15);
    }
    out.extend_from_slice(literals);
}

fn lz4_decompress_block(src: &[u8], expected_len: usize) -> Result<Vec<u8>> {
    ensure!(
        expected_len <= src.len().saturating_mul(MAX_LZ4_EXPANSION_FACTOR),
        "corrupt LZ4 payload: declared length {expected_len} exceeds maximum expansion of {} compressed bytes",
        src.len()
    );

    let mut out = Vec::new();
    let initial_cap = expected_len.min(src.len().saturating_mul(INITIAL_DECODE_RATIO).max(4096));
    out.try_reserve(initial_cap).map_err(|_| {
        anyhow::anyhow!(
            "corrupt LZ4 payload: failed to reserve {initial_cap} bytes for decompression"
        )
    })?;
    let mut sp = 0usize;

    while sp < src.len() {
        let token = src[sp];
        sp += 1;

        let mut lit_len = (token >> 4) as usize;
        if lit_len == 15 {
            loop {
                ensure!(
                    sp < src.len(),
                    "corrupt LZ4 payload: truncated literal length"
                );
                let byte = src[sp];
                sp += 1;
                lit_len = lit_len
                    .checked_add(byte as usize)
                    .context("corrupt LZ4 payload: literal length overflow")?;
                if byte != 255 {
                    break;
                }
            }
        }

        let lit_end = sp
            .checked_add(lit_len)
            .filter(|&end| end <= src.len())
            .context("corrupt LZ4 payload: literal slice out of bounds")?;
        ensure!(
            out.len()
                .checked_add(lit_len)
                .is_some_and(|next| next <= expected_len),
            "corrupt LZ4 payload: decompressed literal output exceeds expected length"
        );
        out.try_reserve(lit_len).map_err(|_| {
            anyhow::anyhow!("corrupt LZ4 payload: failed to reserve {lit_len} literal bytes")
        })?;
        out.extend_from_slice(&src[sp..lit_end]);
        sp = lit_end;

        if sp == src.len() {
            ensure!(
                (token & 0x0f) == 0,
                "corrupt LZ4 payload: truncated match sequence at end of stream"
            );
            break;
        }

        ensure!(
            sp + 2 <= src.len(),
            "corrupt LZ4 payload: truncated match offset"
        );
        let offset = u16::from_le_bytes([src[sp], src[sp + 1]]) as usize;
        sp += 2;
        ensure!(
            offset > 0 && offset <= out.len(),
            "corrupt LZ4 payload: invalid match offset {offset} at output length {}",
            out.len()
        );

        let mut match_len = (token & 0x0f) as usize + MIN_MATCH;
        if (token & 0x0f) == 15 {
            loop {
                ensure!(
                    sp < src.len(),
                    "corrupt LZ4 payload: truncated match length"
                );
                let byte = src[sp];
                sp += 1;
                match_len = match_len
                    .checked_add(byte as usize)
                    .context("corrupt LZ4 payload: match length overflow")?;
                if byte != 255 {
                    break;
                }
            }
        }

        ensure!(
            out.len()
                .checked_add(match_len)
                .is_some_and(|next| next <= expected_len),
            "corrupt LZ4 payload: decompressed match output exceeds expected length"
        );
        out.try_reserve(match_len).map_err(|_| {
            anyhow::anyhow!("corrupt LZ4 payload: failed to reserve {match_len} match bytes")
        })?;
        let start = out.len() - offset;
        if offset >= match_len {
            out.extend_from_within(start..start + match_len);
        } else {
            for idx in 0..match_len {
                let byte = out[start + idx];
                out.push(byte);
            }
        }
    }

    ensure!(
        out.len() == expected_len,
        "corrupt LZ4 payload: decompressed length {} does not match expected {expected_len}",
        out.len()
    );
    Ok(out)
}
