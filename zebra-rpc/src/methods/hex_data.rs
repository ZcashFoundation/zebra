//! Hex conversion for serialized RPC blocks and transactions.

use std::fmt;

use serde::{Deserializer, Serializer};

#[cfg(test)]
mod tests;

const DIGITS: &[u8; 16] = b"0123456789abcdef";

const ENCODE: [[u8; 2]; 256] = {
    let mut table = [[0; 2]; 256];
    let mut byte = 0;
    while byte < table.len() {
        table[byte] = [DIGITS[byte >> 4], DIGITS[byte & 0xf]];
        byte += 1;
    }
    table
};

/// Encode bytes as lowercase hex in a single preallocated buffer.
pub(super) fn encode(bytes: &[u8]) -> String {
    let mut encoded = vec![0; bytes.len() * 2];
    let (pairs, _) = encoded.as_chunks_mut::<2>();
    for (byte, pair) in bytes.iter().zip(pairs) {
        pair.copy_from_slice(&ENCODE[usize::from(*byte)]);
    }
    String::from_utf8(encoded).expect("the encoding table contains only ASCII hex digits")
}

/// `#[serde(with = ...)]` helpers for byte fields in RPC responses: lookup-table encoding,
/// and the `hex` crate's decoding so accepted input is unchanged.
pub(crate) mod bytes {
    use serde::{Deserializer, Serializer};

    /// Serialize bytes as a lowercase hex string.
    pub(crate) fn serialize<S: Serializer, T: AsRef<[u8]>>(
        data: &T,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&super::encode(data.as_ref()))
    }

    /// Deserialize a hex string, as `hex::deserialize` does.
    pub(crate) fn deserialize<'de, D, T>(deserializer: D) -> Result<T, D::Error>
    where
        D: Deserializer<'de>,
        T: hex::FromHex,
        <T as hex::FromHex>::Error: std::fmt::Display,
    {
        hex::deserialize(deserializer)
    }
}

pub(super) use bytes::{deserialize, serialize};

/// `serde_with` adapter for byte fields in RPC responses: lookup-table encoding, and
/// `serde_with::hex::Hex` decoding so accepted input is unchanged.
pub(crate) struct Hex;

impl<T: AsRef<[u8]>> serde_with::SerializeAs<T> for Hex {
    fn serialize_as<S: Serializer>(source: &T, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&encode(source.as_ref()))
    }
}

impl<'de, T> serde_with::DeserializeAs<'de, T> for Hex
where
    serde_with::hex::Hex: serde_with::DeserializeAs<'de, T>,
{
    fn deserialize_as<D: Deserializer<'de>>(deserializer: D) -> Result<T, D::Error> {
        <serde_with::hex::Hex as serde_with::DeserializeAs<'de, T>>::deserialize_as(deserializer)
    }
}

/// Deserialize hex-encoded strings to bytes.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
pub struct HexData(
    #[serde(serialize_with = "serialize")]
    #[schemars(with = "String")]
    pub Vec<u8>,
);

impl<'de> serde::Deserialize<'de> for HexData {
    // The type parameter has the name that serde's derive gave it, so this method's public
    // signature is the one that the derived implementation had.
    fn deserialize<__D>(deserializer: __D) -> Result<Self, __D::Error>
    where
        __D: serde::Deserializer<'de>,
    {
        struct HexDataVisitor;

        impl serde::de::Visitor<'_> for HexDataVisitor {
            type Value = HexData;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a hex encoded string")
            }

            fn visit_str<E>(self, hex: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                match decode_hex(hex.as_bytes()) {
                    Some(bytes) => Ok(HexData(bytes)),
                    // The `hex` crate reports what is wrong with the string.
                    None => hex::decode(hex).map(HexData).map_err(E::custom),
                }
            }
        }

        deserializer.deserialize_str(HexDataVisitor)
    }
}

/// The entry in [`HEX_DIGITS`] for a byte that isn't a hex digit.
///
/// Hex digit values only use the low four bits, so a bitwise OR of entries equals this value if
/// any of them is invalid.
const INVALID_HEX_DIGIT: u8 = 0xff;

/// The value of each ASCII hex digit, and [`INVALID_HEX_DIGIT`] for every other byte.
const HEX_DIGITS: [u8; 256] = {
    let mut digits = [INVALID_HEX_DIGIT; 256];

    let mut byte = u8::MIN;
    loop {
        // Widening a byte to an index can't truncate it.
        digits[byte as usize] = match byte {
            b'0'..=b'9' => byte - b'0',
            b'a'..=b'f' => byte - b'a' + 10,
            b'A'..=b'F' => byte - b'A' + 10,
            _ => INVALID_HEX_DIGIT,
        };

        if byte == u8::MAX {
            break;
        }
        byte += 1;
    }

    digits
};

/// Decodes `hex`, or returns `None` if it isn't an even number of hex digits.
///
/// Blocks are mostly proofs and ciphertexts, so their hex digits are unpredictable. Comparing
/// each digit against the digit ranges, like the `hex` crate does, mispredicts a branch for many
/// of them, which makes decoding a block several times slower than looking the digits up.
fn decode_hex(hex: &[u8]) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }

    let mut any_digit = 0;
    let (pairs, _) = hex.as_chunks::<2>();
    let bytes = pairs
        .iter()
        .map(|[high, low]| {
            let high = HEX_DIGITS[usize::from(*high)];
            let low = HEX_DIGITS[usize::from(*low)];
            any_digit |= high | low;

            (high << 4) | (low & 0x0f)
        })
        .collect();

    (any_digit != INVALID_HEX_DIGIT).then_some(bytes)
}
