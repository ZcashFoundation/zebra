//! Serde adapters that encode byte containers inside `Option`s and `Vec`s as hex strings.

/// Serializes `Option<T>` as an optional hex string. Use with `#[serde(default)]`.
pub(crate) mod option {
    use hex::{FromHex, ToHex};
    use serde::{de::Error, Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer, T: ToHex>(
        value: &Option<T>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(value) => serializer.serialize_some(&value.encode_hex::<String>()),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
    where
        D: Deserializer<'de>,
        T: FromHex,
        T::Error: std::fmt::Display,
    {
        Option::<String>::deserialize(deserializer)?
            .map(|hex| T::from_hex(hex).map_err(D::Error::custom))
            .transpose()
    }
}

/// Serializes `Vec<T>` as a list of hex strings.
pub(crate) mod vec {
    use hex::{FromHex, ToHex};
    use serde::{de::Error, Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer, T: ToHex>(
        values: &[T],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(values.iter().map(|value| value.encode_hex::<String>()))
    }

    pub fn deserialize<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
    where
        D: Deserializer<'de>,
        T: FromHex,
        T::Error: std::fmt::Display,
    {
        Vec::<String>::deserialize(deserializer)?
            .into_iter()
            .map(|hex| T::from_hex(hex).map_err(D::Error::custom))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use serde::{Deserialize, Serialize};
    use serde_json::json;

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Fields {
        #[serde(default, with = "super::option")]
        optional: Option<[u8; 2]>,
        #[serde(with = "super::vec")]
        fixed: Vec<[u8; 2]>,
        #[serde(with = "super::vec")]
        variable: Vec<Vec<u8>>,
    }

    #[test]
    fn hex_adapters_keep_json_shapes() {
        let value = Fields {
            optional: Some([0xab, 0xcd]),
            fixed: vec![[0, 0xff]],
            variable: vec![vec![], vec![0xab]],
        };
        let expected = json!({"optional": "abcd", "fixed": ["00ff"], "variable": ["", "ab"]});
        assert_eq!(serde_json::to_value(&value).unwrap(), expected);
        assert_eq!(serde_json::from_value::<Fields>(expected).unwrap(), value);

        let absent = Fields {
            optional: None,
            fixed: vec![],
            variable: vec![],
        };
        for input in [
            json!({"fixed": [], "variable": []}),
            json!({"optional": null, "fixed": [], "variable": []}),
        ] {
            assert_eq!(serde_json::from_value::<Fields>(input).unwrap(), absent);
        }
    }

    #[test]
    fn hex_adapters_accept_uppercase_and_reject_invalid_hex() {
        let input = json!({"optional": "ABCD", "fixed": ["00FF"], "variable": ["aB"]});
        let decoded: Fields = serde_json::from_value(input.clone()).unwrap();
        assert_eq!(decoded.optional, Some([0xab, 0xcd]));
        assert_eq!(decoded.fixed, vec![[0, 0xff]]);
        assert_eq!(decoded.variable, vec![vec![0xab]]);

        for invalid in [
            json!("ab"),
            json!("abcdef"),
            json!("abc"),
            json!("zzzz"),
            json!([0, 1]),
        ] {
            let mut optional = input.clone();
            optional["optional"] = invalid.clone();
            assert!(serde_json::from_value::<Fields>(optional).is_err());

            let fixed = json!({"fixed": [invalid], "variable": []});
            assert!(serde_json::from_value::<Fields>(fixed).is_err());
        }
    }
}
