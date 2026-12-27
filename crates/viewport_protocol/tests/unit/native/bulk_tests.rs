use super::*;
use crate::native::{NativeConfigurationStatus, NativePresentationTelemetry, NativeReply};
use crate::{ServerEvent, ServerEventEnvelope, SessionId, ViewportEvent};

fn sample_descriptor(ticket: u64, payload_bytes: u32) -> BulkDescriptor {
    BulkDescriptor {
        schema_version: BULK_FRAME_VERSION,
        app_protocol_version: BULK_APP_PROTOCOL_VERSION,
        offer_id: "6eb6ab95-f7ea-4b79-a206-a85ff81e27ab".to_owned(),
        scope: BulkScope {
            attachment: "attachment-1".to_owned(),
            session: SessionId::new("session-1"),
            document_epoch: 4,
            ticket,
        },
        codec: BulkCodec::NativeReplyJsonUtf8V1,
        payload_bytes,
        route: BulkMode::SharedReadOnly,
    }
}

fn polled_delivery(ticket: u64, content: String) -> NativeReply<()> {
    NativeReply::RetirementDelivery {
        ticket,
        reply: Box::new(NativeReply::Polled {
            events: vec![ServerEventEnvelope::for_request(
                SessionId::new("session-1"),
                7,
                "req-bulk",
                ServerEvent::Viewport(ViewportEvent::EditorStageExportChunk {
                    export_id: "export-Δ-建築".to_owned(),
                    chunk_index: 0,
                    chunk_count: 1,
                    content,
                }),
            )],
            activations: Vec::new(),
            applied: None,
            failure: None,
            configuration_status: NativeConfigurationStatus::default(),
            telemetry: NativePresentationTelemetry::default(),
        }),
    }
}

#[test]
fn shared_frame_codec_round_trips_sizes_unicode_and_max_boundary() {
    for target_size in [256 * 1024, 1024 * 1024, 4 * 1024 * 1024] {
        let mut content = "Ω-构件-".repeat(target_size / 10 + 1);
        content.truncate(
            content
                .char_indices()
                .take_while(|(idx, _)| *idx <= target_size)
                .last()
                .map_or(0, |(idx, _)| idx),
        );
        let original = polled_delivery(19, content);
        let frame = encode_retained_frame(
            &original,
            19,
            BULK_APP_PROTOCOL_VERSION,
            MAX_BULK_FRAME_BYTES,
        )
        .unwrap();
        assert!(frame.len() >= BULK_MIN_BYTES);
        assert!(frame.len() <= MAX_BULK_FRAME_BYTES);
        let header = parse_frame_header(&frame).unwrap();
        assert_eq!(header.magic, BULK_FRAME_MAGIC);
        assert_eq!(header.schema_version, BULK_FRAME_VERSION);
        assert_eq!(usize::from(header.header_len), BULK_HEADER_BYTES);
        assert_eq!(header.app_protocol_version, BULK_APP_PROTOCOL_VERSION);
        assert_eq!(header.codec, BULK_CODEC_NATIVE_REPLY_JSON_UTF8_V1);
        assert_eq!(header.reserved_flags, 0);
        assert_eq!(header.reserved, 0);
        assert_eq!(header.ticket, 19);

        let descriptor = sample_descriptor(19, header.body_len);
        let decoded: NativeReply<()> = decode_retained_frame(&frame, &descriptor).unwrap();
        assert_eq!(
            serde_json::to_value(&decoded).unwrap(),
            serde_json::to_value(&original).unwrap()
        );
    }

    let base = polled_delivery(20, String::new());
    let base_len = serde_json::to_vec(&base).unwrap().len();
    let max_body = MAX_BULK_FRAME_BYTES - BULK_HEADER_BYTES;
    let exact_pad = max_body - base_len;
    let exact_reply = polled_delivery(20, "z".repeat(exact_pad));
    let exact_frame = encode_retained_frame(
        &exact_reply,
        20,
        BULK_APP_PROTOCOL_VERSION,
        MAX_BULK_FRAME_BYTES,
    )
    .unwrap();
    assert_eq!(exact_frame.len(), MAX_BULK_FRAME_BYTES);
    let exact_descriptor = sample_descriptor(20, (exact_frame.len() - BULK_HEADER_BYTES) as u32);
    let decoded: NativeReply<()> = decode_retained_frame(&exact_frame, &exact_descriptor).unwrap();
    assert_eq!(
        serde_json::to_value(&decoded).unwrap(),
        serde_json::to_value(&exact_reply).unwrap()
    );

    let oversized = polled_delivery(20, "z".repeat(exact_pad + 1));
    assert_eq!(
        encode_retained_frame(
            &oversized,
            20,
            BULK_APP_PROTOCOL_VERSION,
            MAX_BULK_FRAME_BYTES
        ),
        Err(BulkErrorCode::BadSize)
    );
}

#[test]
fn canonical_decimal_u64_and_descriptor_validation_enforce_bounds() {
    assert_eq!(parse_canonical_u64("0"), Ok(0));
    assert_eq!(
        parse_canonical_u64("9007199254740991"),
        Ok(MAX_SAFE_JS_INTEGER)
    );
    assert_eq!(parse_canonical_u64("18446744073709551615"), Ok(u64::MAX));
    assert!(is_safe_js_u64(MAX_SAFE_JS_INTEGER));
    assert!(!is_safe_js_u64(MAX_SAFE_JS_INTEGER + 1));

    for invalid in [
        "",
        "00",
        "01",
        "-1",
        "+1",
        " 1",
        "1 ",
        "1.0",
        "1e5",
        "18446744073709551616",
        "999999999999999999999",
    ] {
        assert_eq!(
            parse_canonical_u64(invalid),
            Err(BulkErrorCode::BadDescriptor)
        );
    }

    for ticket in [MAX_SAFE_JS_INTEGER + 1, u64::MAX] {
        let reply = polled_delivery(ticket, "precision".to_owned());
        let frame = encode_retained_frame(
            &reply,
            ticket,
            BULK_APP_PROTOCOL_VERSION,
            MAX_BULK_FRAME_BYTES,
        )
        .unwrap();
        let descriptor = sample_descriptor(ticket, (frame.len() - BULK_HEADER_BYTES) as u32);
        let json = encode_descriptor_json(&descriptor).unwrap();
        assert!(json.len() <= MAX_BULK_DESCRIPTOR_BYTES);
        let parsed = parse_descriptor_json(&json).unwrap();
        assert_eq!(parsed, descriptor);
        let decoded: NativeReply<()> = decode_retained_frame(&frame, &parsed).unwrap();
        assert!(matches!(
            decoded,
            NativeReply::RetirementDelivery {
                ticket: actual,
                ..
            } if actual == ticket
        ));
    }

    let mut legacy_route = sample_descriptor(1, 128);
    legacy_route.route = BulkMode::LegacyJson;
    assert_eq!(
        validate_descriptor(&legacy_route, MAX_BULK_FRAME_BYTES),
        Err(BulkErrorCode::BadDescriptor)
    );

    let mut zero_payload = sample_descriptor(1, 0);
    zero_payload.payload_bytes = 0;
    assert_eq!(
        validate_descriptor(&zero_payload, MAX_BULK_FRAME_BYTES),
        Err(BulkErrorCode::BadSize)
    );

    let numeric_ticket_json = format!(
        r#"{{"schema_version":1,"app_protocol_version":{BULK_APP_PROTOCOL_VERSION},"offer_id":"o1","scope":{{"attachment":"a","session":"s","document_epoch":"1","ticket":42}},"codec":"native_reply_json_utf8_v1","payload_bytes":100,"route":"raw_bytes"}}"#
    );
    assert_eq!(
        parse_descriptor_json(&numeric_ticket_json),
        Err(BulkErrorCode::BadDescriptor)
    );
}

#[test]
fn decoder_rejects_malformed_headers_truncation_trailing_bytes_and_wrong_wrapper() {
    let original = polled_delivery(55, "valid-body".to_owned());
    let valid_frame = encode_retained_frame(
        &original,
        55,
        BULK_APP_PROTOCOL_VERSION,
        MAX_BULK_FRAME_BYTES,
    )
    .unwrap();
    let descriptor = sample_descriptor(55, (valid_frame.len() - BULK_HEADER_BYTES) as u32);

    let mut bad_magic = valid_frame.clone();
    bad_magic[0] = b'X';
    assert_eq!(
        decode_retained_frame::<()>(&bad_magic, &descriptor).err(),
        Some(BulkErrorCode::BadDescriptor)
    );

    let mut bad_schema = valid_frame.clone();
    bad_schema[4..6].copy_from_slice(&2u16.to_le_bytes());
    assert_eq!(
        decode_retained_frame::<()>(&bad_schema, &descriptor).err(),
        Some(BulkErrorCode::BadDescriptor)
    );

    let mut bad_flags = valid_frame.clone();
    bad_flags[14..16].copy_from_slice(&1u16.to_le_bytes());
    assert_eq!(
        decode_retained_frame::<()>(&bad_flags, &descriptor).err(),
        Some(BulkErrorCode::BadDescriptor)
    );

    let mut bad_ticket = valid_frame.clone();
    bad_ticket[24..32].copy_from_slice(&56u64.to_le_bytes());
    assert_eq!(
        decode_retained_frame::<()>(&bad_ticket, &descriptor).err(),
        Some(BulkErrorCode::BadDescriptor)
    );

    assert_eq!(
        decode_retained_frame::<()>(&valid_frame[..valid_frame.len() - 1], &descriptor).err(),
        Some(BulkErrorCode::BadSize)
    );

    let mut trailing = valid_frame.clone();
    trailing.push(b' ');
    let mut trailing_descriptor = descriptor.clone();
    trailing_descriptor.payload_bytes += 1;
    trailing[16..20].copy_from_slice(&trailing_descriptor.payload_bytes.to_le_bytes());
    assert_eq!(
        decode_retained_frame::<()>(&trailing, &trailing_descriptor).err(),
        Some(BulkErrorCode::DecodeFailure)
    );

    let non_polled: NativeReply<()> = NativeReply::RetirementDelivery {
        ticket: 55,
        reply: Box::new(NativeReply::Accepted),
    };
    assert_eq!(
        encode_retained_frame(
            &non_polled,
            55,
            BULK_APP_PROTOCOL_VERSION,
            MAX_BULK_FRAME_BYTES
        ),
        Err(BulkErrorCode::BadDescriptor)
    );
}

#[test]
fn shared_wire_contract_types_round_trip_serde_json() {
    let caps = NativeBulkCapabilities {
        supported_versions: vec![BULK_FRAME_VERSION],
        raw: true,
        shared_read_only: false,
        max_payload_bytes: (MAX_BULK_FRAME_BYTES - BULK_HEADER_BYTES) as u32,
        preferred_min_bytes: BULK_MIN_BYTES as u32,
        effective: BulkMode::RawBytes,
        unavailable_reason: Some(BulkErrorCode::NotSupported),
        document_epoch: 9,
    };
    let decoded_caps: NativeBulkCapabilities =
        serde_json::from_str(&serde_json::to_string(&caps).unwrap()).unwrap();
    assert_eq!(decoded_caps, caps);

    let post = BulkPostResult::Unavailable {
        code: BulkErrorCode::StaleOffer,
    };
    let decoded_post: BulkPostResult =
        serde_json::from_str(&serde_json::to_string(&post).unwrap()).unwrap();
    assert_eq!(decoded_post, post);

    let cancel = BulkCancelAction::CancelSharedAttempt;
    let decoded_cancel: BulkCancelAction =
        serde_json::from_str(&serde_json::to_string(&cancel).unwrap()).unwrap();
    assert_eq!(decoded_cancel, cancel);

    let poll: BulkPollResult<()> = BulkPollResult::Offer {
        descriptor: sample_descriptor(3, 512),
    };
    let decoded_poll: BulkPollResult<()> =
        serde_json::from_str(&serde_json::to_string(&poll).unwrap()).unwrap();
    assert!(matches!(decoded_poll, BulkPollResult::Offer { .. }));
}

#[test]
fn capped_writer_and_encoder_clamp_allocation_capacity_to_max_frame_bytes() {
    use std::io::Write;

    // Encoding a ~15.9 MiB payload must never overshoot MAX_BULK_FRAME_BYTES
    // when trailing JSON fields push past the initial string write capacity.
    let near_max_reply = polled_delivery(88, "a".repeat(15_900_000));
    let frame = encode_retained_frame(
        &near_max_reply,
        88,
        BULK_APP_PROTOCOL_VERSION,
        MAX_BULK_FRAME_BYTES,
    )
    .unwrap();
    assert!(frame.len() <= MAX_BULK_FRAME_BYTES);
    assert!(
        frame.capacity() <= MAX_BULK_FRAME_BYTES,
        "encoded frame capacity {} exceeded MAX_BULK_FRAME_BYTES {}",
        frame.capacity(),
        MAX_BULK_FRAME_BYTES
    );

    // Custom tight frame cap must also clamp capacity strictly at every step.
    let tight_cap = 300 * 1024;
    let tight_reply = polled_delivery(89, "b".repeat(295 * 1024));
    let tight_frame =
        encode_retained_frame(&tight_reply, 89, BULK_APP_PROTOCOL_VERSION, tight_cap).unwrap();
    assert!(tight_frame.len() <= tight_cap);
    assert!(
        tight_frame.capacity() <= tight_cap,
        "encoded frame capacity {} exceeded tight cap {}",
        tight_frame.capacity(),
        tight_cap
    );

    // Direct CappedWriter writes must keep capacity <= max_bytes after every write,
    // both for a single large write followed by small writes and for incremental chunks.
    let max_bytes = 64 * 1024;
    let mut writer = CappedWriter::new_with_zero_header(BULK_HEADER_BYTES, max_bytes).unwrap();
    assert!(writer.bytes.capacity() <= max_bytes);
    writer.write_all(&vec![b'x'; 63 * 1024]).unwrap();
    assert!(
        writer.bytes.capacity() <= max_bytes,
        "capacity {} exceeded cap {} after large write",
        writer.bytes.capacity(),
        max_bytes
    );
    for _ in 0..99 {
        writer.write_all(b"0123456789").unwrap();
        assert!(
            writer.bytes.capacity() <= max_bytes,
            "capacity {} exceeded cap {} after trailing write",
            writer.bytes.capacity(),
            max_bytes
        );
    }
    assert!(writer.write_all(b"0123456789").is_err());
    assert!(writer.overflowed);
    assert!(writer.bytes.capacity() <= max_bytes);

    let mut incremental = CappedWriter::new_with_zero_header(BULK_HEADER_BYTES, max_bytes).unwrap();
    let chunk = [b'y'; 513];
    while incremental.len() + chunk.len() <= max_bytes {
        incremental.write_all(&chunk).unwrap();
        assert!(
            incremental.bytes.capacity() <= max_bytes,
            "incremental capacity {} exceeded cap {}",
            incremental.bytes.capacity(),
            max_bytes
        );
    }
}
