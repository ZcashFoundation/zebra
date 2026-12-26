//! Tests for the `generate` command's config output.

use std::collections::BTreeSet;

use serde::{de::DeserializeOwned, forward_to_deserialize_any, Deserializer};

use super::{config_body, Examples, OPTIONAL_FIELDS};
use crate::config::ZebradConfig;

/// Fields and field aliases that `zebrad generate` deliberately leaves out, because they only
/// exist so that old configs keep working.
const HIDDEN_FIELDS: &[(&str, &str)] = &[
    ("consensus", "debug_skip_parameter_preload"),
    ("network", "new_peer_interval"),
    ("network", "testnet_parameters"),
    ("sync", "lookahead_limit"),
    ("sync", "max_concurrent_block_requests"),
];

/// The generated config parses back to the default config.
#[test]
fn generated_config_is_default() {
    let _init_guard = zebra_test::init();

    let generated = config_body(&ZebradConfig::default(), Examples::Commented);
    let parsed: ZebradConfig = toml::from_str(&generated).expect("generated config should parse");

    assert_eq!(parsed, ZebradConfig::default());
}

/// Every optional field example parses, and changes the config.
#[test]
fn optional_field_examples_parse() {
    let _init_guard = zebra_test::init();

    let uncommented = config_body(&ZebradConfig::default(), Examples::Uncommented);
    let parsed: ZebradConfig = toml::from_str(&uncommented)
        .unwrap_or_else(|error| panic!("examples should parse: {error}\n{uncommented}"));

    let serialized = toml::Value::try_from(&parsed).expect("config should be serializable");

    for field in OPTIONAL_FIELDS {
        assert!(
            serialized
                .get(field.section)
                .and_then(|section| section.get(field.key))
                .is_some(),
            "example for {}.{} should set the field",
            field.section,
            field.key,
        );
    }
}

/// Every config field is either in the default config, an optional field example,
/// or deliberately hidden.
#[test]
fn generated_config_lists_every_field() {
    let _init_guard = zebra_test::init();

    let sections = section_field_names();

    let section_names: BTreeSet<_> = sections.iter().map(|(name, _)| *name).collect();
    assert_eq!(
        section_names,
        field_names::<ZebradConfig>().iter().copied().collect(),
        "this test should check every config section",
    );

    let default_config =
        toml::Value::try_from(ZebradConfig::default()).expect("config should be serializable");

    for (section, fields) in sections {
        let default_keys: BTreeSet<&str> = default_config[section]
            .as_table()
            .expect("config sections are tables")
            .keys()
            .map(String::as_str)
            .collect();
        let example_keys =
            keys_in_section(OPTIONAL_FIELDS.iter().map(|f| (f.section, f.key)), section);
        let hidden_keys = keys_in_section(HIDDEN_FIELDS.iter().copied(), section);

        assert!(
            default_keys.is_disjoint(&example_keys),
            "{section} examples should only be given for fields that are unset by default",
        );

        let listed_keys: BTreeSet<&str> = default_keys
            .iter()
            .chain(&example_keys)
            .chain(&hidden_keys)
            .copied()
            .collect();

        assert_eq!(
            listed_keys,
            fields.iter().copied().collect(),
            "every {section} field should be in the default config or OPTIONAL_FIELDS",
        );
    }
}

/// Returns each config section's name, and the fields its type accepts.
fn section_field_names() -> [(&'static str, &'static [&'static str]); 12] {
    [
        ("consensus", field_names::<zebra_consensus::Config>()),
        ("health", field_names::<crate::components::health::Config>()),
        (
            "mempool",
            field_names::<crate::components::mempool::Config>(),
        ),
        (
            "metrics",
            field_names::<crate::components::metrics::Config>(),
        ),
        ("mining", field_names::<zebra_rpc::config::mining::Config>()),
        ("network", field_names::<zebra_network::Config>()),
        ("notify", field_names::<crate::components::notify::Config>()),
        ("rpc", field_names::<zebra_rpc::config::rpc::Config>()),
        ("state", field_names::<zebra_state::Config>()),
        ("sync", field_names::<crate::components::sync::Config>()),
        (
            "tracing",
            field_names::<crate::components::tracing::Config>(),
        ),
        (
            "zcashd_compat",
            field_names::<crate::components::zcashd_compat::Config>(),
        ),
    ]
}

/// Returns the keys of the `(section, key)` pairs that are in `section`.
fn keys_in_section(
    fields: impl Iterator<Item = (&'static str, &'static str)>,
    section: &str,
) -> BTreeSet<&'static str> {
    fields
        .filter(|(field_section, _)| *field_section == section)
        .map(|(_, key)| key)
        .collect()
}

/// Returns the field names and aliases that `T`'s derived `Deserialize` implementation accepts.
fn field_names<T: DeserializeOwned>() -> &'static [&'static str] {
    match T::deserialize(FieldNames) {
        Err(FieldNamesError::Fields(fields)) => fields,
        Err(FieldNamesError::Custom(error)) => panic!("type is not a struct: {error}"),
        Ok(_) => unreachable!("FieldNames never deserializes a value"),
    }
}

/// A deserializer that captures the field names of the first struct it is asked for.
struct FieldNames;

#[derive(Debug, thiserror::Error)]
enum FieldNamesError {
    #[error("fields: {0:?}")]
    Fields(&'static [&'static str]),

    #[error("{0}")]
    Custom(String),
}

impl serde::de::Error for FieldNamesError {
    fn custom<T: std::fmt::Display>(msg: T) -> Self {
        Self::Custom(msg.to_string())
    }
}

impl<'de> Deserializer<'de> for FieldNames {
    type Error = FieldNamesError;

    fn deserialize_any<V: serde::de::Visitor<'de>>(
        self,
        _visitor: V,
    ) -> Result<V::Value, Self::Error> {
        Err(FieldNamesError::Custom("expected a struct".to_string()))
    }

    fn deserialize_struct<V: serde::de::Visitor<'de>>(
        self,
        _name: &'static str,
        fields: &'static [&'static str],
        _visitor: V,
    ) -> Result<V::Value, Self::Error> {
        Err(FieldNamesError::Fields(fields))
    }

    forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf option unit unit_struct newtype_struct seq tuple
        tuple_struct map enum identifier ignored_any
    }
}
