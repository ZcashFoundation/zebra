//! Differential compatibility tests and an opt-in large-payload microbenchmark.

use std::{hint::black_box, time::Instant};

use super::{bytes, decode_hex, encode, Hex, HexData};

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct ReferenceHex(#[serde(with = "hex")] Vec<u8>);

#[serde_with::serde_as]
#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ResponseFieldAdapters {
    #[serde(with = "bytes")]
    fixed: [u8; 4],
    #[serde_as(as = "Option<Hex>")]
    optional: Option<Vec<u8>>,
    #[serde_as(as = "Vec<Hex>")]
    list: Vec<[u8; 2]>,
}

/// Decodes a JSON string as [`HexData`].
fn from_json(hex: &str) -> Result<Vec<u8>, String> {
    serde_json::from_value(serde_json::Value::String(hex.to_string()))
        .map(|HexData(bytes)| bytes)
        .map_err(|error| error.to_string())
}

/// Decodes a JSON string with the `hex` crate, like [`HexData`] did before it had its own
/// decoder.
fn from_json_with_hex_crate(hex: &str) -> Result<Vec<u8>, String> {
    #[derive(serde::Deserialize)]
    struct Reference(#[serde(with = "hex")] Vec<u8>);

    serde_json::from_value(serde_json::Value::String(hex.to_string()))
        .map(|Reference(bytes)| bytes)
        .map_err(|error| error.to_string())
}

/// Every byte decodes from lowercase and uppercase hex, and encodes back to lowercase hex.
#[test]
fn hex_data_round_trips_every_byte() {
    let _init_guard = zebra_test::init();

    let bytes: Vec<u8> = (u8::MIN..=u8::MAX).collect();
    let lowercase = hex::encode(&bytes);

    assert_eq!(from_json(&lowercase), Ok(bytes.clone()));
    assert_eq!(from_json(&lowercase.to_uppercase()), Ok(bytes.clone()));
    assert_eq!(from_json(""), Ok(Vec::new()));

    assert_eq!(
        serde_json::to_value(HexData(bytes)).expect("hex data serializes to a string"),
        serde_json::Value::String(lowercase),
    );
}

/// Strings that aren't hex are rejected with the errors of the `hex` crate, wherever the
/// first invalid character is.
#[test]
fn hex_data_rejects_invalid_strings_like_the_hex_crate() {
    let _init_guard = zebra_test::init();

    let valid = "00ff10ab";
    for invalid in [
        "0", "abc", "0g", "g0", " 0", "0x00", "zz", "é0", "00ff1/", "00:f",
    ] {
        assert!(from_json_with_hex_crate(invalid).is_err());
        assert_eq!(from_json(invalid), from_json_with_hex_crate(invalid));

        // An invalid character after valid digits is still found.
        let invalid_suffix = format!("{valid}{invalid}");
        assert!(from_json_with_hex_crate(&invalid_suffix).is_err());
        assert_eq!(
            from_json(&invalid_suffix),
            from_json_with_hex_crate(&invalid_suffix),
        );
    }

    // Every byte that isn't a hex digit is rejected in both positions of a pair.
    for byte in u8::MIN..=u8::MAX {
        if byte.is_ascii_hexdigit() {
            continue;
        }

        assert_eq!(decode_hex(&[byte, b'0']), None);
        assert_eq!(decode_hex(&[b'0', byte]), None);
    }
}

#[test]
fn hex_encode_matches_reference() {
    let all_bytes: Vec<_> = (0..=255).collect();
    for len in 0..=all_bytes.len() {
        let slice = &all_bytes[..len];
        let encoded = encode(slice);
        assert_eq!(encoded, hex::encode(slice));
        assert_eq!(decode_hex(encoded.as_bytes()).unwrap(), slice);
    }
}

#[test]
fn hex_serde_matches_reference() {
    for data in [Vec::new(), (0..=255).collect()] {
        let expected = serde_json::to_string(&ReferenceHex(data.clone())).unwrap();
        let actual = serde_json::to_string(&HexData(data.clone())).unwrap();
        assert_eq!(actual, expected);
        assert_eq!(serde_json::from_str::<HexData>(&actual).unwrap().0, data);
    }
}

#[test]
fn response_field_adapters_roundtrip() {
    let value = ResponseFieldAdapters {
        fixed: [0x00, 0x0a, 0xbc, 0xff],
        optional: Some(vec![0xde, 0xad, 0xbe, 0xef]),
        list: vec![[0x01, 0x23], [0xfe, 0xdc]],
    };

    let json = serde_json::to_string(&value).unwrap();
    assert_eq!(
        json,
        r#"{"fixed":"000abcff","optional":"deadbeef","list":["0123","fedc"]}"#
    );
    assert_eq!(
        serde_json::from_str::<ResponseFieldAdapters>(&json).unwrap(),
        value
    );
}

fn measure_ms<T>(mut convert: impl FnMut() -> T) -> f64 {
    let start = Instant::now();
    for _ in 0..8 {
        black_box(convert());
    }
    start.elapsed().as_secs_f64() * 1000.0 / 8.0
}

#[expect(
    clippy::print_stdout,
    reason = "this opt-in microbenchmark reports its measurements"
)]
fn compare_implementations<T>(label: &str, mut old: impl FnMut() -> T, mut new: impl FnMut() -> T) {
    // Warm both implementations, then alternate the order to reduce drift bias.
    black_box(old());
    black_box(new());
    let mut old_ms = [0.0; 9];
    let mut new_ms = [0.0; 9];
    let mut speedups = [0.0; 9];
    for index in 0..old_ms.len() {
        if index % 2 == 0 {
            old_ms[index] = measure_ms(&mut old);
            new_ms[index] = measure_ms(&mut new);
        } else {
            new_ms[index] = measure_ms(&mut new);
            old_ms[index] = measure_ms(&mut old);
        }
        speedups[index] = old_ms[index] / new_ms[index];
    }
    old_ms.sort_by(f64::total_cmp);
    new_ms.sort_by(f64::total_cmp);
    speedups.sort_by(f64::total_cmp);
    println!(
        "{label}: old {:.3} ms [{:.3}, {:.3}], new {:.3} ms [{:.3}, {:.3}], \
         speedup {:.2}x [{:.2}, {:.2}] (median [min, max], 9 interleaved samples of 8)",
        old_ms[4],
        old_ms[0],
        old_ms[8],
        new_ms[4],
        new_ms[0],
        new_ms[8],
        speedups[4],
        speedups[0],
        speedups[8],
    );
}

/// Run with `cargo test -p zebra-rpc --release benchmark_large_hex -- --ignored --nocapture`.
#[test]
#[ignore = "release-mode microbenchmark, not a timing assertion"]
#[expect(
    clippy::print_stdout,
    reason = "this opt-in microbenchmark reports its measurements"
)]
fn benchmark_large_hex() {
    for size in [1_900_000, 3_800_000] {
        let data: Vec<_> = (0..=255).cycle().take(size).collect();
        let encoded = hex::encode(&data);
        assert_eq!(encode(&data), encoded);
        assert_eq!(decode_hex(encoded.as_bytes()).unwrap(), data);
        println!("{size} binary bytes / {} hex bytes", encoded.len());
        compare_implementations(
            "encode",
            || hex::encode(black_box(&data)),
            || encode(black_box(&data)),
        );
    }
}
