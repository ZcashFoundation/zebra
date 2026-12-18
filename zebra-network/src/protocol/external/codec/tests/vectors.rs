//! Fixed test vectors for codec.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use chrono::DateTime;
use futures::prelude::*;
use lazy_static::lazy_static;

use super::*;

lazy_static! {
    static ref VERSION_TEST_VECTOR: Message = {
        let services = PeerServices::NODE_NETWORK;
        let timestamp = Utc
            .timestamp_opt(1_568_000_000, 0)
            .single()
            .expect("in-range number of seconds and valid nanosecond");

        VersionMessage {
            version: crate::constants::CURRENT_NETWORK_PROTOCOL_VERSION,
            services,
            timestamp,
            address_recv: AddrInVersion::new(
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 6)), 8233),
                services,
            ),
            address_from: AddrInVersion::new(
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 6)), 8233),
                services,
            ),
            nonce: Nonce(0x9082_4908_8927_9238),
            user_agent: "Zebra".to_owned(),
            start_height: block::Height(540_000),
            relay: true,
        }
        .into()
    };
}

/// Check that the version test vector serializes and deserializes correctly
#[test]
fn version_message_round_trip() {
    let (rt, _init_guard) = zebra_test::init_async();

    let v = &*VERSION_TEST_VECTOR;

    use tokio_util::codec::{FramedRead, FramedWrite};
    let v_bytes = rt.block_on(async {
        let mut bytes = Vec::new();
        {
            let mut fw = FramedWrite::new(&mut bytes, Codec::builder().finish());
            fw.send(v.clone())
                .await
                .expect("message should be serialized");
        }
        bytes
    });

    let v_parsed = rt.block_on(async {
        let mut fr = FramedRead::new(Cursor::new(&v_bytes), Codec::builder().finish());
        fr.next()
            .await
            .expect("a next message should be available")
            .expect("that message should deserialize")
    });

    assert_eq!(*v, v_parsed);
}

/// Check that a pruned peer's `NODE_PRUNED` bit survives decoding, so it isn't mistaken for a
/// full node.
#[test]
fn version_message_keeps_node_pruned() {
    let (rt, _init_guard) = zebra_test::init_async();

    let mut v = VERSION_TEST_VECTOR.clone();
    let services = PeerServices::NODE_NETWORK | PeerServices::NODE_PRUNED;
    match &mut v {
        Message::Version(version) => version.services = services,
        _ => unreachable!("const is the Message::Version variant"),
    }

    use tokio_util::codec::{FramedRead, FramedWrite};
    let v_bytes = rt.block_on(async {
        let mut bytes = Vec::new();
        {
            let mut fw = FramedWrite::new(&mut bytes, Codec::builder().finish());
            fw.send(v.clone())
                .await
                .expect("message should be serialized");
        }
        bytes
    });

    let v_parsed = rt.block_on(async {
        let mut fr = FramedRead::new(Cursor::new(&v_bytes), Codec::builder().finish());
        fr.next()
            .await
            .expect("a next message should be available")
            .expect("that message should deserialize")
    });

    match v_parsed {
        Message::Version(version) => {
            assert_eq!(version.services, services);
            assert!(!version.services.serves_full_history());
        }
        other => panic!("expected a version message, got {other:?}"),
    }
}

/// Check that version deserialization rejects out-of-range timestamps with
/// an error.
#[test]
fn version_timestamp_out_of_range() {
    let v_err = deserialize_version_with_time(i64::MAX);
    assert!(
        matches!(v_err, Err(Error::Parse(_))),
        "expected error with version timestamp: {}",
        i64::MAX
    );

    let v_err = deserialize_version_with_time(i64::MIN);
    assert!(
        matches!(v_err, Err(Error::Parse(_))),
        "expected error with version timestamp: {}",
        i64::MIN
    );

    deserialize_version_with_time(1620777600).expect("recent time is valid");
    deserialize_version_with_time(0).expect("zero time is valid");
    deserialize_version_with_time(DateTime::<Utc>::MIN_UTC.timestamp()).expect("min time is valid");
    deserialize_version_with_time(DateTime::<Utc>::MAX_UTC.timestamp()).expect("max time is valid");
}

/// Deserialize a `Version` message containing `time`, and return the result.
fn deserialize_version_with_time(time: i64) -> Result<Message, Error> {
    let (rt, _init_guard) = zebra_test::init_async();

    let v = &*VERSION_TEST_VECTOR;

    use tokio_util::codec::{FramedRead, FramedWrite};
    let v_bytes = rt.block_on(async {
        let mut bytes = Vec::new();
        {
            let mut fw = FramedWrite::new(&mut bytes, Codec::builder().finish());
            fw.send(v.clone())
                .await
                .expect("message should be serialized");
        }

        let old_bytes = bytes.clone();

        // tweak the version bytes so the timestamp is set to `time`
        // Version serialization is specified at:
        // https://developer.bitcoin.org/reference/p2p_networking.html#version
        bytes[36..44].copy_from_slice(&time.to_le_bytes());

        // Checksum is specified at:
        // https://developer.bitcoin.org/reference/p2p_networking.html#message-headers
        let checksum = sha256d::Checksum::from(&bytes[HEADER_LEN..]);
        bytes[20..24].copy_from_slice(&checksum.0);

        debug!(?time,
               old_len = ?old_bytes.len(), new_len = ?bytes.len(),
               old_bytes = ?&old_bytes[36..44], new_bytes = ?&bytes[36..44]);

        bytes
    });

    rt.block_on(async {
        let mut fr = FramedRead::new(Cursor::new(&v_bytes), Codec::builder().finish());
        fr.next().await.expect("a next message should be available")
    })
}

#[test]
fn filterload_message_round_trip() {
    let (rt, _init_guard) = zebra_test::init_async();

    let v = Message::FilterLoad {
        filter: Filter(vec![0; 35999]),
        hash_functions_count: 0,
        tweak: Tweak(0),
        flags: 0,
    };

    use tokio_util::codec::{FramedRead, FramedWrite};
    let v_bytes = rt.block_on(async {
        let mut bytes = Vec::new();
        {
            let mut fw = FramedWrite::new(
                &mut bytes,
                Codec::builder()
                    .with_max_body_len(MAX_PROTOCOL_MESSAGE_LEN)
                    .finish(),
            );
            fw.send(v.clone())
                .await
                .expect("message should be serialized");
        }
        bytes
    });

    let v_parsed = rt.block_on(async {
        let mut fr = FramedRead::new(
            Cursor::new(&v_bytes),
            Codec::builder()
                .with_max_body_len(MAX_PROTOCOL_MESSAGE_LEN)
                .finish(),
        );
        fr.next()
            .await
            .expect("a next message should be available")
            .expect("that message should deserialize")
    });

    assert_eq!(v, v_parsed);
}

#[test]
fn crawler_discovery_refusal_wire_vectors() {
    let _init_guard = zebra_test::init();
    let codec = Codec::builder().finish();
    for (command, body) in [
        (
            "getblocks",
            &b"\x09getblocks\x50\x19block service unavailable"[..],
        ),
        (
            "getheaders",
            &b"\x0agetheaders\x50\x19block service unavailable"[..],
        ),
    ] {
        let mut encoded = Vec::new();
        codec
            .write_body(&Message::reject_block_discovery(command), &mut encoded)
            .unwrap();
        assert_eq!(encoded, body);
        let decoded = codec.read_reject(Cursor::new(body)).unwrap();
        assert!(decoded.rejects(command));
        assert!(matches!(decoded, Message::Reject { data: None, .. }));
    }
}

#[test]
fn reject_message_no_extra_data_round_trip() {
    let (rt, _init_guard) = zebra_test::init_async();

    let v = Message::Reject {
        message: "experimental".to_string(),
        ccode: RejectReason::Malformed,
        reason: "message could not be decoded".to_string(),
        data: None,
    };

    use tokio_util::codec::{FramedRead, FramedWrite};
    let v_bytes = rt.block_on(async {
        let mut bytes = Vec::new();
        {
            let mut fw = FramedWrite::new(&mut bytes, Codec::builder().finish());
            fw.send(v.clone())
                .await
                .expect("message should be serialized");
        }
        bytes
    });

    let v_parsed = rt.block_on(async {
        let mut fr = FramedRead::new(Cursor::new(&v_bytes), Codec::builder().finish());
        fr.next()
            .await
            .expect("a next message should be available")
            .expect("that message should deserialize")
    });

    assert_eq!(v, v_parsed);
}

#[test]
fn reject_message_extra_data_round_trip() {
    let (rt, _init_guard) = zebra_test::init_async();

    let v = Message::Reject {
        message: "block".to_string(),
        ccode: RejectReason::Invalid,
        reason: "invalid block difficulty".to_string(),
        data: Some([0xff; 32]),
    };

    use tokio_util::codec::{FramedRead, FramedWrite};
    let v_bytes = rt.block_on(async {
        let mut bytes = Vec::new();
        {
            let mut fw = FramedWrite::new(&mut bytes, Codec::builder().finish());
            fw.send(v.clone())
                .await
                .expect("message should be serialized");
        }
        bytes
    });

    let v_parsed = rt.block_on(async {
        let mut fr = FramedRead::new(Cursor::new(&v_bytes), Codec::builder().finish());
        fr.next()
            .await
            .expect("a next message should be available")
            .expect("that message should deserialize")
    });

    assert_eq!(v, v_parsed);
}

#[test]
fn filterload_message_too_large_round_trip() {
    let (rt, _init_guard) = zebra_test::init_async();

    let v = Message::FilterLoad {
        filter: Filter(vec![0; 40000]),
        hash_functions_count: 0,
        tweak: Tweak(0),
        flags: 0,
    };

    use tokio_util::codec::{FramedRead, FramedWrite};
    let v_bytes = rt.block_on(async {
        let mut bytes = Vec::new();
        {
            let mut fw = FramedWrite::new(
                &mut bytes,
                Codec::builder()
                    .with_max_body_len(MAX_PROTOCOL_MESSAGE_LEN)
                    .finish(),
            );
            fw.send(v.clone())
                .await
                .expect("message should be serialized");
        }
        bytes
    });

    rt.block_on(async {
        let mut fr = FramedRead::new(
            Cursor::new(&v_bytes),
            Codec::builder()
                .with_max_body_len(MAX_PROTOCOL_MESSAGE_LEN)
                .finish(),
        );
        fr.next()
            .await
            .expect("a next message should be available")
            .expect_err("that message should not deserialize")
    });
}

#[test]
fn max_msg_size_round_trip() {
    use zebra_chain::serialization::ZcashDeserializeInto;

    //let (rt, _init_guard) = zebra_test::init_async();
    let _init_guard = zebra_test::init();

    // make tests with a Tx message
    let tx: Transaction = zebra_test::vectors::DUMMY_TX1
        .zcash_deserialize_into()
        .unwrap();
    let msg = Message::Tx(std::sync::Arc::new(tx).into());

    use tokio_util::codec::{FramedRead, FramedWrite};

    // i know the above msg has a body of 85 bytes
    let size = 85;

    // reducing the max size to body size - 1
    zebra_test::MULTI_THREADED_RUNTIME.block_on(async {
        let mut bytes = Vec::new();
        {
            let mut fw = FramedWrite::new(
                &mut bytes,
                Codec::builder().with_max_body_len(size - 1).finish(),
            );
            fw.send(msg.clone())
                .await
                .expect_err("message should not encode as it is bigger than the max allowed value");
        }
    });

    // send again with the msg body size as max size
    let msg_bytes = zebra_test::MULTI_THREADED_RUNTIME.block_on(async {
        let mut bytes = Vec::new();
        {
            let mut fw = FramedWrite::new(
                &mut bytes,
                Codec::builder().with_max_body_len(size).finish(),
            );
            fw.send(msg.clone())
                .await
                .expect("message should encode with the msg body size as max allowed value");
        }
        bytes
    });

    // receive with a reduced max size
    zebra_test::MULTI_THREADED_RUNTIME.block_on(async {
        let mut fr = FramedRead::new(
            Cursor::new(&msg_bytes),
            Codec::builder().with_max_body_len(size - 1).finish(),
        );
        fr.next()
            .await
            .expect("a next message should be available")
            .expect_err("message should not decode as it is bigger than the max allowed value")
    });

    // receive again with the tx size as max size
    zebra_test::MULTI_THREADED_RUNTIME.block_on(async {
        let mut fr = FramedRead::new(
            Cursor::new(&msg_bytes),
            Codec::builder().with_max_body_len(size).finish(),
        );
        fr.next()
            .await
            .expect("a next message should be available")
            .expect("message should decode with the msg body size as max allowed value")
    });
}

/// Check that the version test vector deserializes correctly without the relay byte
#[test]
fn version_message_omitted_relay() {
    let _init_guard = zebra_test::init();

    let version = match VERSION_TEST_VECTOR.clone() {
        Message::Version(mut version) => {
            version.relay = false;
            version.into()
        }
        _ => unreachable!("const is the Message::Version variant"),
    };

    let codec = Codec::builder().finish();
    let mut bytes = BytesMut::new();

    codec
        .write_body(&version, &mut (&mut bytes).writer())
        .expect("encoding should succeed");
    bytes.truncate(bytes.len() - 1);

    let relay = match codec.read_version(Cursor::new(&bytes)) {
        Ok(Message::Version(VersionMessage { relay, .. })) => relay,
        err => panic!("bytes should successfully decode to version message, got: {err:?}"),
    };

    assert!(relay, "relay should be true when omitted from message");
}

/// Check that the version test vector deserializes `relay` correctly with the relay byte
#[test]
fn version_message_with_relay() {
    let _init_guard = zebra_test::init();
    let codec = Codec::builder().finish();
    let mut bytes = BytesMut::new();

    codec
        .write_body(&VERSION_TEST_VECTOR, &mut (&mut bytes).writer())
        .expect("encoding should succeed");

    let relay = match codec.read_version(Cursor::new(&bytes)) {
        Ok(Message::Version(VersionMessage { relay, .. })) => relay,
        err => panic!("bytes should successfully decode to version message, got: {err:?}"),
    };

    assert!(relay, "relay should be true");

    bytes.clear();

    let version = match VERSION_TEST_VECTOR.clone() {
        Message::Version(mut version) => {
            version.relay = false;
            version.into()
        }
        _ => unreachable!("const is the Message::Version variant"),
    };

    codec
        .write_body(&version, &mut (&mut bytes).writer())
        .expect("encoding should succeed");

    let relay = match codec.read_version(Cursor::new(&bytes)) {
        Ok(Message::Version(VersionMessage { relay, .. })) => relay,
        err => panic!("bytes should successfully decode to version message, got: {err:?}"),
    };

    assert!(!relay, "relay should be false");
}

/// Check that the codec enforces size limits on `user_agent` field of version messages.
#[test]
fn version_user_agent_size_limits() {
    let _init_guard = zebra_test::init();
    let codec = Codec::builder().finish();
    let mut bytes = BytesMut::new();
    let [valid_version_message, invalid_version_message]: [Message; 2] = {
        let services = PeerServices::NODE_NETWORK;
        let timestamp = Utc
            .timestamp_opt(1_568_000_000, 0)
            .single()
            .expect("in-range number of seconds and valid nanosecond");

        [
            "X".repeat(MAX_USER_AGENT_LENGTH),
            "X".repeat(MAX_USER_AGENT_LENGTH + 1),
        ]
        .map(|user_agent| {
            VersionMessage {
                version: crate::constants::CURRENT_NETWORK_PROTOCOL_VERSION,
                services,
                timestamp,
                address_recv: AddrInVersion::new(
                    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 6)), 8233),
                    services,
                ),
                address_from: AddrInVersion::new(
                    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 6)), 8233),
                    services,
                ),
                nonce: Nonce(0x9082_4908_8927_9238),
                user_agent,
                start_height: block::Height(540_000),
                relay: true,
            }
            .into()
        })
    };

    // Check that encoding and decoding will succeed when the user_agent is not longer than MAX_USER_AGENT_LENGTH
    codec
        .write_body(&valid_version_message, &mut (&mut bytes).writer())
        .expect("encoding valid version msg should succeed");
    codec
        .read_version(Cursor::new(&bytes))
        .expect("decoding valid version msg should succeed");

    bytes.clear();

    let mut writer = (&mut bytes).writer();

    // Check that encoding will return an error when the user_agent is longer than MAX_USER_AGENT_LENGTH
    match codec.write_body(&invalid_version_message, &mut writer) {
        Err(Error::Parse(error_msg)) if error_msg.contains("user agent too long") => {}
        result => panic!("expected write error: user agent too long, got: {result:?}"),
    };

    // Encode the rest of the message onto `bytes` (relay should be optional)
    {
        let Message::Version(VersionMessage {
            user_agent,
            start_height,
            ..
        }) = invalid_version_message
        else {
            unreachable!("version_message is a version");
        };

        user_agent
            .zcash_serialize(&mut writer)
            .expect("writing user_agent should succeed");
        writer
            .write_u32::<LittleEndian>(start_height.0)
            .expect("writing start_height should succeed");
    }

    // Check that decoding will return an error when the user_agent is longer than MAX_USER_AGENT_LENGTH
    match codec.read_version(Cursor::new(&bytes)) {
        Err(Error::Parse(error_msg)) if error_msg.contains("user agent too long") => {}
        result => panic!("expected read error: user agent too long, got: {result:?}"),
    };
}

/// Check that the codec enforces size limits on `message` and `reason` fields of reject messages.
#[test]
fn reject_command_and_reason_size_limits() {
    let _init_guard = zebra_test::init();
    let codec = Codec::builder().finish();
    let mut bytes = BytesMut::new();

    let valid_message = "X".repeat(MAX_REJECT_MESSAGE_LENGTH);
    let invalid_message = "X".repeat(MAX_REJECT_MESSAGE_LENGTH + 1);
    let valid_reason = "X".repeat(MAX_REJECT_REASON_LENGTH);
    let invalid_reason = "X".repeat(MAX_REJECT_REASON_LENGTH + 1);

    let valid_reject_message = Message::Reject {
        message: valid_message.clone(),
        ccode: RejectReason::Invalid,
        reason: valid_reason.clone(),
        data: None,
    };

    // Check that encoding and decoding will succeed when `message` and `reason` fields are within size limits.
    codec
        .write_body(&valid_reject_message, &mut (&mut bytes).writer())
        .expect("encoding valid reject msg should succeed");
    codec
        .read_reject(Cursor::new(&bytes))
        .expect("decoding valid reject msg should succeed");

    let invalid_reject_messages = [
        (
            "reject message too long",
            Message::Reject {
                message: invalid_message,
                ccode: RejectReason::Invalid,
                reason: valid_reason,
                data: None,
            },
        ),
        (
            "reject reason too long",
            Message::Reject {
                message: valid_message,
                ccode: RejectReason::Invalid,
                reason: invalid_reason,
                data: None,
            },
        ),
    ];

    for (expected_err_msg, invalid_reject_message) in invalid_reject_messages {
        // Check that encoding will return an error when the reason or message are too long.
        match codec.write_body(&invalid_reject_message, &mut (&mut bytes).writer()) {
            Err(Error::Parse(error_msg)) if error_msg.contains(expected_err_msg) => {}
            result => panic!("expected write error: {expected_err_msg}, got: {result:?}"),
        };

        bytes.clear();

        // Encode the message onto `bytes` without size checks
        {
            let Message::Reject {
                message,
                ccode,
                reason,
                data,
            } = invalid_reject_message
            else {
                unreachable!("invalid_reject_message is a reject");
            };

            let mut writer = (&mut bytes).writer();

            message
                .zcash_serialize(&mut writer)
                .expect("writing message should succeed");

            writer
                .write_u8(ccode as u8)
                .expect("writing ccode should succeed");

            reason
                .zcash_serialize(&mut writer)
                .expect("writing reason should succeed");

            if let Some(data) = data {
                writer
                    .write_all(&data)
                    .expect("writing data should succeed");
            }
        }

        // Check that decoding will return an error when the reason or message are too long.
        match codec.read_reject(Cursor::new(&bytes)) {
            Err(Error::Parse(error_msg)) if error_msg.contains(expected_err_msg) => {}
            result => panic!("expected read error: {expected_err_msg}, got: {result:?}"),
        };
    }
}

/// Regression test for GHSA-438q-jx8f-cccv: read_headers() must reject
/// inbound `headers` messages with more than 160 entries.
#[test]
fn headers_message_exceeding_protocol_cap_is_rejected() {
    use zebra_chain::serialization::ZcashDeserializeInto;

    let _init_guard = zebra_test::init();

    let header: block::Header = zebra_test::vectors::DUMMY_HEADER
        .zcash_deserialize_into()
        .expect("dummy header should deserialize");
    let counted = block::CountedHeader {
        header: header.into(),
    };

    // 161 headers — one more than the protocol limit of 160.
    let msg = Message::Headers(vec![counted.clone(); 161]);

    let mut codec = Codec::builder()
        .with_max_body_len(MAX_PROTOCOL_MESSAGE_LEN)
        .finish();
    let mut bytes = BytesMut::new();
    codec
        .encode(msg, &mut bytes)
        .expect("encoding should succeed");

    codec
        .decode(&mut bytes)
        .expect_err("decoding 161 headers should be rejected");
}

/// Verify that a headers message at exactly the protocol cap (160) is accepted.
#[test]
fn headers_message_at_protocol_cap_is_accepted() {
    use zebra_chain::serialization::ZcashDeserializeInto;

    let _init_guard = zebra_test::init();

    let header: block::Header = zebra_test::vectors::DUMMY_HEADER
        .zcash_deserialize_into()
        .expect("dummy header should deserialize");
    let counted = block::CountedHeader {
        header: header.into(),
    };

    let msg = Message::Headers(vec![counted; 160]);

    let mut codec = Codec::builder()
        .with_max_body_len(MAX_PROTOCOL_MESSAGE_LEN)
        .finish();
    let mut bytes = BytesMut::new();
    codec
        .encode(msg, &mut bytes)
        .expect("encoding should succeed");

    let decoded = codec
        .decode(&mut bytes)
        .expect("decoding should not error")
        .expect("a message should be present");

    match decoded {
        Message::Headers(headers) => assert_eq!(headers.len(), 160),
        other => panic!("expected Headers, got {other:?}"),
    }
}

/// Check that the version test vector deserialization fails when there's a network magic mismatch.
#[test]
fn message_with_wrong_network_magic_returns_error() {
    let _init_guard = zebra_test::init();
    let mut codec = Codec::builder().finish();
    let mut bytes = BytesMut::new();

    codec
        .encode(VERSION_TEST_VECTOR.clone(), &mut bytes)
        .expect("encoding should succeed");

    let mut codec = Codec::builder()
        .for_network(&Network::new_default_testnet())
        .finish();

    codec
        .decode(&mut bytes)
        .expect_err("decoding message with mismatching network magic should return an error");
}

/// Check that a header declaring a large body, followed by no body bytes,
/// does not reserve capacity anywhere near the declared length. (#10564)
#[test]
fn header_then_stall_does_not_reserve_full_body() {
    let _init_guard = zebra_test::init();

    // Encode a real message, then overwrite its declared body length.
    let mut codec = Codec::builder()
        .with_max_body_len(MAX_PROTOCOL_MESSAGE_LEN)
        .finish();
    let mut encoded = BytesMut::new();
    codec
        .encode(VERSION_TEST_VECTOR.clone(), &mut encoded)
        .expect("encoding should succeed");

    // Header layout: magic(4) + command(12) + body_len(4, LE) + checksum(4).
    const BODY_LEN_OFFSET: usize = 16;
    let fake_body_len: u32 = 500_000; // well above INITIAL_BODY_RESERVATION_STEP
    encoded[BODY_LEN_OFFSET..BODY_LEN_OFFSET + 4].copy_from_slice(&fake_body_len.to_le_bytes());

    // Keep only the 24-byte header; the peer "stalls" and never sends a body.
    let mut stalled = encoded.split_to(HEADER_LEN);

    let result = codec
        .decode(&mut stalled)
        .expect("a header-only buffer should not error, just wait for more data");
    assert!(
        result.is_none(),
        "decode should wait for the rest of the body, not return a message"
    );

    assert!(
        stalled.capacity() <= HEADER_LEN + INITIAL_BODY_RESERVATION_STEP,
        "a stalled peer forced a reservation of {} bytes, close to its claimed body length of {} bytes",
        stalled.capacity(),
        fake_body_len,
    );
}

/// Check that a message delivered in small chunks still decodes correctly.
#[test]
fn multi_chunk_body_delivery_round_trips() {
    use zebra_chain::serialization::ZcashDeserializeInto;

    let _init_guard = zebra_test::init();

    let tx: Transaction = zebra_test::vectors::DUMMY_TX1
        .zcash_deserialize_into()
        .expect("dummy tx should deserialize");
    let msg = Message::Tx(std::sync::Arc::new(tx).into());

    let mut codec = Codec::builder()
        .with_max_body_len(MAX_PROTOCOL_MESSAGE_LEN)
        .finish();
    let mut full_bytes = BytesMut::new();
    codec
        .encode(msg.clone(), &mut full_bytes)
        .expect("encoding should succeed");

    // Feed the message a few bytes at a time, decoding after each chunk.
    const CHUNK_SIZE: usize = 7;
    let mut stream_buf = BytesMut::new();
    let mut decoded = None;

    while !full_bytes.is_empty() {
        let take = CHUNK_SIZE.min(full_bytes.len());
        let chunk = full_bytes.split_to(take);
        stream_buf.extend_from_slice(&chunk);

        if let Some(msg) = codec
            .decode(&mut stream_buf)
            .expect("partial decoding should never error")
        {
            decoded = Some(msg);
            break;
        }
    }

    assert_eq!(
        decoded.expect("message should be fully decoded once all bytes arrive"),
        msg,
        "message decoded from chunked delivery should match the original"
    );
}

/// Check that growing the read buffer to hold an arriving body never lets
/// capacity run away via `BytesMut::reserve`'s doubling (which previously
/// overshot `body_len` by up to ~2x, see #11793's review). Uses a large
/// synthetic body (content doesn't need to deserialize, since we stop
/// short of delivering the final byte and never reach message parsing)
/// so growth genuinely happens in several steps, not a single jump.
#[test]
fn body_buffer_growth_stays_bounded_across_chunks() {
    let _init_guard = zebra_test::init();

    // Large enough that growth happens over several steps before the
    // `body_len` cap takes over, unlike a small real message.
    const BODY_LEN: usize = 600_000;
    let body = vec![0u8; BODY_LEN];
    let checksum = sha256d::Checksum::from(&body[..]);

    let mut full_bytes = BytesMut::new();
    full_bytes.extend_from_slice(&Network::Mainnet.magic().0);
    full_bytes.extend_from_slice(b"tx\0\0\0\0\0\0\0\0\0\0");
    full_bytes.extend_from_slice(&(BODY_LEN as u32).to_le_bytes());
    full_bytes.extend_from_slice(&checksum.0);
    full_bytes.extend_from_slice(&body);

    // Hold back the last chunk: the peer never finishes sending, so decode()
    // never reaches body parsing/checksum validation — only the buffer-growth
    // path under test runs.
    full_bytes.truncate(full_bytes.len() - 1);

    let mut codec = Codec::builder()
        .with_max_body_len(MAX_PROTOCOL_MESSAGE_LEN)
        .finish();

    const CHUNK_SIZE: usize = 4096;
    let mut stream_buf = BytesMut::new();
    let mut received = 0usize;

    // Allow some slack for the allocator rounding `with_capacity` requests
    // up to its own size classes.
    const ALLOCATOR_SLACK: usize = 4096;

    while !full_bytes.is_empty() {
        let take = CHUNK_SIZE.min(full_bytes.len());
        let chunk = full_bytes.split_to(take);
        stream_buf.extend_from_slice(&chunk);
        received += take;

        // Mirrors the codec's own growth target: proportional to bytes
        // received so far, capped at the declared body length.
        let body_received = received.saturating_sub(HEADER_LEN);
        let target =
            BODY_LEN.min(body_received + body_received.max(2 * INITIAL_BODY_RESERVATION_STEP));
        let expected_ceiling = target + 2 * HEADER_LEN + ALLOCATOR_SLACK;

        assert!(
            stream_buf.capacity() <= expected_ceiling,
            "buffer capacity {} exceeded the expected ceiling of {} after receiving {} bytes",
            stream_buf.capacity(),
            expected_ceiling,
            received,
        );

        let result = codec
            .decode(&mut stream_buf)
            .expect("partial decoding should never error");
        assert!(
            result.is_none(),
            "decode should never complete: we deliberately withheld the final byte"
        );
    }

    assert!(
        stream_buf.capacity() <= BODY_LEN + 2 * HEADER_LEN + ALLOCATOR_SLACK,
        "final buffer capacity {} exceeded the declared body length {} (plus header/allocator slack)",
        stream_buf.capacity(),
        BODY_LEN,
    );
}

/// Check that a message delivered in small chunks still decodes correctly,
/// using a real block body. (#11793)
#[test]
fn multi_chunk_block_delivery_round_trips() {
    let _init_guard = zebra_test::init();

    let block: Block = zebra_test::vectors::BLOCK_MAINNET_347499_BYTES
        .zcash_deserialize_into()
        .expect("block vector should deserialize");
    let msg = Message::Block(std::sync::Arc::new(block));

    let mut codec = Codec::builder()
        .with_max_body_len(MAX_PROTOCOL_MESSAGE_LEN)
        .finish();
    let mut full_bytes = BytesMut::new();
    codec
        .encode(msg.clone(), &mut full_bytes)
        .expect("encoding should succeed");

    const CHUNK_SIZE: usize = 1024;
    let mut stream_buf = BytesMut::new();
    let mut decoded = None;

    while !full_bytes.is_empty() {
        let take = CHUNK_SIZE.min(full_bytes.len());
        let chunk = full_bytes.split_to(take);
        stream_buf.extend_from_slice(&chunk);

        if let Some(msg) = codec
            .decode(&mut stream_buf)
            .expect("partial decoding should never error")
        {
            decoded = Some(msg);
            break;
        }
    }

    assert_eq!(
        decoded.expect("message should be fully decoded once all bytes arrive"),
        msg,
        "message decoded from chunked delivery should match the original"
    );
}

/// Messages that Zebra ignores don't hold up the messages behind them. The reader only decodes
/// again when the peer sends more bytes, so a message that is already buffered must be decoded
/// in the same call, unless more messages than the limit are ignored before it.
#[tokio::test]
async fn messages_after_ignored_messages_are_decoded() {
    use tokio::io::AsyncWriteExt;
    use tokio_util::codec::FramedRead;

    let _init_guard = zebra_test::init();

    // An empty message with a command that Zebra doesn't know.
    let mut ignored = Vec::new();
    ignored.extend_from_slice(&Network::Mainnet.magic().0);
    ignored.extend_from_slice(b"notacommand\0");
    ignored.extend_from_slice(&0u32.to_le_bytes());
    ignored.extend_from_slice(&sha256d::Checksum::from(&[][..]).0);

    let ping = Message::Ping(Nonce(7));
    let mut ping_bytes = BytesMut::new();
    Codec::builder()
        .finish()
        .encode(ping.clone(), &mut ping_bytes)
        .expect("encoding a ping succeeds");

    // One call decodes the message behind the ignored ones.
    let mut bytes = BytesMut::from(ignored.repeat(3).as_slice());
    bytes.extend_from_slice(&ping_bytes);
    let mut codec = Codec::builder().finish();
    assert_eq!(
        codec.decode(&mut bytes).expect("the bytes are valid"),
        Some(ping.clone())
    );
    assert!(bytes.is_empty());

    // With compact block relay, a compact message that the connection isn't waiting for is
    // ignored in the same way.
    let mut unexpected = Vec::new();
    unexpected.extend_from_slice(&Network::Mainnet.magic().0);
    unexpected.extend_from_slice(b"blocktxn\0\0\0\0");
    unexpected.extend_from_slice(&0u32.to_le_bytes());
    unexpected.extend_from_slice(&sha256d::Checksum::from(&[][..]).0);

    let mut bytes = BytesMut::from(unexpected.as_slice());
    bytes.extend_from_slice(&ping_bytes);
    let mut codec = Codec::builder().finish();
    codec.reconfigure_early_block_relay(true);
    assert_eq!(
        codec.decode(&mut bytes).expect("the bytes are valid"),
        Some(ping.clone())
    );
    assert!(bytes.is_empty());

    // One call ignores a limited number of messages, and the next call goes on from there.
    let limit = MAX_IGNORED_MESSAGES_PER_DECODE;
    for (ignored_count, first) in [(limit - 1, Some(ping.clone())), (limit, None)] {
        let mut bytes = BytesMut::from(ignored.repeat(ignored_count).as_slice());
        bytes.extend_from_slice(&ping_bytes);
        let mut codec = Codec::builder().finish();

        assert_eq!(
            codec.decode(&mut bytes).expect("the bytes are valid"),
            first
        );
        if first.is_none() {
            assert_eq!(bytes, ping_bytes, "the ping is still in the buffer");
            assert_eq!(
                codec.decode(&mut bytes).expect("the bytes are valid"),
                Some(ping.clone())
            );
        }
        assert!(bytes.is_empty());
    }

    // A peer that sends ignored messages and then a ping, and then waits, gets the ping decoded
    // without sending anything else.
    let flood = ignored.repeat(limit - 1);
    let (mut writer, reader) = tokio::io::duplex(flood.len() + ping_bytes.len());
    let mut messages = FramedRead::new(reader, Codec::builder().finish());
    writer.write_all(&flood).await.expect("the pipe is open");
    writer
        .write_all(&ping_bytes)
        .await
        .expect("the pipe is open");

    let message = tokio::time::timeout(std::time::Duration::from_secs(5), messages.next())
        .await
        .expect("the ping is decoded from the bytes already received")
        .expect("the connection is open")
        .expect("the bytes are valid");
    assert_eq!(message, ping);

    drop(writer);
}

/// Messages that Zebra ignores don't grow the reader's buffer, however many of them a peer sends.
/// One decode call ignores a limited number of them, so a read can leave more of them in the
/// buffer, but the codec reserves room for each header it reads, so the reader never has to grow
/// a buffer that they filled.
#[tokio::test]
async fn ignored_messages_do_not_grow_the_read_buffer() {
    use std::time::Duration;

    use tokio::io::AsyncWriteExt;
    use tokio_util::codec::FramedRead;

    let _init_guard = zebra_test::init();

    // An empty message with a command that Zebra doesn't know.
    let mut ignored = Vec::new();
    ignored.extend_from_slice(&Network::Mainnet.magic().0);
    ignored.extend_from_slice(b"notacommand\0");
    ignored.extend_from_slice(&0u32.to_le_bytes());
    ignored.extend_from_slice(&sha256d::Checksum::from(&[][..]).0);

    // The buffer holds more ignored messages than one decode call ignores, so reads leave some
    // of them behind that limit.
    const READ_CAPACITY: usize = 64 * 1024;
    let chunk = ignored.repeat(READ_CAPACITY / HEADER_LEN);
    assert!(chunk.len() / HEADER_LEN > MAX_IGNORED_MESSAGES_PER_DECODE);

    let (mut writer, reader) = tokio::io::duplex(chunk.len());
    let mut messages = FramedRead::with_capacity(reader, Codec::builder().finish(), READ_CAPACITY);

    // A few mebibytes of ignored messages, read one chunk at a time. Each read is polled
    // without the task budget, so it reads everything that was written.
    for _ in 0..64 {
        tokio::time::timeout(Duration::from_secs(5), writer.write_all(&chunk))
            .await
            .expect("the reader read the previous chunk, so the pipe has room")
            .expect("the pipe is open");
        assert!(
            tokio::task::unconstrained(messages.next())
                .now_or_never()
                .is_none(),
            "ignored messages aren't returned",
        );
        assert!(
            messages.read_buffer().capacity() <= READ_CAPACITY,
            "ignored messages grew the read buffer from {READ_CAPACITY} to {} bytes",
            messages.read_buffer().capacity(),
        );
    }

    // A message that Zebra decodes is still delivered after them. The ignored messages left in
    // the buffer are decoded as the peer sends more bytes.
    let ping = Message::Ping(Nonce(7));
    let mut ping_bytes = BytesMut::new();
    Codec::builder()
        .finish()
        .encode(ping.clone(), &mut ping_bytes)
        .expect("encoding a ping succeeds");
    let mut sent = ping_bytes.to_vec();

    let mut message = None;
    for _ in 0..=READ_CAPACITY / HEADER_LEN / MAX_IGNORED_MESSAGES_PER_DECODE {
        tokio::time::timeout(Duration::from_secs(5), writer.write_all(&sent))
            .await
            .expect("the reader read the previous bytes, so the pipe has room")
            .expect("the pipe is open");
        if let Some(decoded) = tokio::task::unconstrained(messages.next()).now_or_never() {
            message = decoded;
            break;
        }
        sent.clone_from(&ignored);
    }
    let message = message
        .expect("the ping is decoded once the ignored messages before it are")
        .expect("the bytes are valid");
    assert_eq!(message, ping);
    assert!(messages.read_buffer().capacity() <= READ_CAPACITY);
}
