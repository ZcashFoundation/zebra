use super::*;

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
