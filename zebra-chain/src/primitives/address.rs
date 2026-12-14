//! `zcash_address` conversion to `zebra_chain` address types.
//!
//! Usage: <https://docs.rs/zcash_address/0.2.0/zcash_address/trait.TryFromAddress.html#examples>

use zcash_address::unified::{self, Container};
use zcash_protocol::consensus::NetworkType;

use crate::{parameters::NetworkKind, transparent, BoxError};

/// Zcash address variants
pub enum Address {
    /// Transparent address
    Transparent(transparent::Address),

    /// Sapling address
    Sapling {
        /// Address' network kind
        network: NetworkKind,

        /// Sapling address
        address: sapling_crypto::PaymentAddress,
    },

    /// Unified address
    Unified {
        /// Address' network kind
        network: NetworkKind,

        /// Unified address
        unified_address: zcash_address::unified::Address,

        /// Orchard address
        orchard: Option<orchard::Address>,

        /// Sapling address
        sapling: Option<sapling_crypto::PaymentAddress>,

        /// Transparent address
        transparent: Option<transparent::Address>,
    },
}

impl zcash_address::TryFromAddress for Address {
    // TODO: crate::serialization::SerializationError
    type Error = BoxError;

    fn try_from_transparent_p2pkh(
        network: NetworkType,
        data: [u8; 20],
    ) -> Result<Self, zcash_address::ConversionError<Self::Error>> {
        Ok(Self::Transparent(transparent::Address::from_pub_key_hash(
            network.into(),
            data,
        )))
    }

    fn try_from_transparent_p2sh(
        network: NetworkType,
        data: [u8; 20],
    ) -> Result<Self, zcash_address::ConversionError<Self::Error>> {
        Ok(Self::Transparent(transparent::Address::from_script_hash(
            network.into(),
            data,
        )))
    }

    fn try_from_sapling(
        network: NetworkType,
        data: [u8; 43],
    ) -> Result<Self, zcash_address::ConversionError<Self::Error>> {
        let network = network.into();
        sapling_crypto::PaymentAddress::from_bytes(&data)
            .map(|address| Self::Sapling { address, network })
            .ok_or_else(|| BoxError::from("not a valid sapling address").into())
    }

    fn try_from_unified(
        network: NetworkType,
        unified_address: zcash_address::unified::Address,
    ) -> Result<Self, zcash_address::ConversionError<Self::Error>> {
        let network = network.into();
        let mut orchard = None;
        let mut sapling = None;
        let mut transparent = None;

        for receiver in unified_address.items().into_iter() {
            match receiver {
                unified::Receiver::Orchard(data) => {
                    orchard = orchard::Address::from_raw_address_bytes(&data).into();
                    // ZIP 316: Consumers MUST reject Unified Addresses/Viewing Keys in
                    // which any constituent Item does not meet the validation
                    // requirements of its encoding.
                    if orchard.is_none() {
                        return Err(BoxError::from(
                            "Unified Address contains an invalid Orchard receiver.",
                        )
                        .into());
                    }
                }
                unified::Receiver::Sapling(data) => {
                    sapling = sapling_crypto::PaymentAddress::from_bytes(&data);
                    // ZIP 316: Consumers MUST reject Unified Addresses/Viewing Keys in
                    // which any constituent Item does not meet the validation
                    // requirements of its encoding.
                    if sapling.is_none() {
                        return Err(BoxError::from(
                            "Unified Address contains an invalid Sapling receiver",
                        )
                        .into());
                    }
                }
                unified::Receiver::P2pkh(data) => {
                    transparent = Some(transparent::Address::from_pub_key_hash(network, data));
                }
                unified::Receiver::P2sh(data) => {
                    transparent = Some(transparent::Address::from_script_hash(network, data));
                }
                // Post-quantum (PQ) receivers ([ZIP 273]) and unrecognized receiver typecodes
                // ([ZIP 316]) are valid in a Unified Address, and consumers must ignore receiver
                // typecodes they do not recognize. This type has no field for them, so they are
                // skipped; an address with only PQ or unrecognized receivers converts to a Unified
                // Address without receivers that this type can name.
                //
                // [ZIP 273]: https://zips.z.cash/zip-0273
                // [ZIP 316]: https://zips.z.cash/zip-0316
                unified::Receiver::PqP2sh(_) | unified::Receiver::Unknown { .. } => {}
            }
        }

        Ok(Self::Unified {
            network,
            unified_address,
            orchard,
            sapling,
            transparent,
        })
    }

    fn try_from_tex(
        network: NetworkType,
        data: [u8; 20],
    ) -> Result<Self, zcash_address::ConversionError<Self::Error>> {
        Ok(Self::Transparent(transparent::Address::from_tex(
            network.into(),
            data,
        )))
    }
}

impl Address {
    /// Returns the network for the address.
    pub fn network(&self) -> NetworkKind {
        match &self {
            Self::Transparent(address) => address.network_kind(),
            Self::Sapling { network, .. } | Self::Unified { network, .. } => *network,
        }
    }

    /// Returns true if the address is PayToScriptHash
    /// Returns false if the address is PayToPublicKeyHash or shielded.
    pub fn is_script_hash(&self) -> bool {
        match &self {
            Self::Transparent(address) => address.is_script_hash(),
            Self::Sapling { .. } | Self::Unified { .. } => false,
        }
    }

    /// Returns true if address is of the [`Address::Transparent`] variant.
    /// Returns false if otherwise.
    pub fn is_transparent(&self) -> bool {
        matches!(self, Self::Transparent(_))
    }

    /// Returns the payment address for transparent or sapling addresses.
    pub fn payment_address(&self) -> Option<String> {
        use zcash_address::{ToAddress, ZcashAddress};

        match &self {
            Self::Transparent(address) => Some(address.to_string()),
            Self::Sapling { address, network } => {
                let data = address.to_bytes();
                let address = ZcashAddress::from_sapling(network.into(), data);
                Some(address.encode())
            }
            Self::Unified { .. } => None,
        }
    }
}

impl From<NetworkType> for NetworkKind {
    fn from(network: NetworkType) -> Self {
        match network {
            NetworkType::Main => NetworkKind::Mainnet,
            NetworkType::Test => NetworkKind::Testnet,
            NetworkType::Regtest => NetworkKind::Regtest,
        }
    }
}

impl From<NetworkKind> for NetworkType {
    fn from(network: NetworkKind) -> Self {
        match network {
            NetworkKind::Mainnet => NetworkType::Main,
            NetworkKind::Testnet => NetworkType::Test,
            NetworkKind::Regtest => NetworkType::Regtest,
        }
    }
}

impl From<&NetworkKind> for NetworkType {
    fn from(network: &NetworkKind) -> Self {
        (*network).into()
    }
}

#[cfg(test)]
mod tests {
    use zcash_address::{
        unified::{self, Container, Encoding, PqP2shReceiver, PqScheme, Receiver, Revision},
        ZcashAddress,
    };

    use super::Address;

    /// A Mainnet Unified Address with an Orchard receiver, from the `z_validateaddress` tests.
    const ORCHARD_UA: &str = "u1c4ndwzy9hx70zjdtq4qt4x3c7zm0fnh85g9thsc8sunjcpk905w898pdvw82gdpj2p0mggs9tm23u6mzwk3xn4q25fq4czglssz5l6rlj268wfamxn7z4pvmgxwfl55xf0ua2u03afw66579fplkh8mvx2tp6t8er3zvvvtvf8e43mjv7n32st3zpvamfpvmxdrnzesakax8jrq3l3e";

    /// Returns a Mainnet Revision 2 Unified Address with `items`.
    fn encode(items: Vec<Receiver>) -> String {
        let items = items.into_iter().map(unified::Uitem::Data).collect();
        unified::Address::try_from_items(Revision::R2, items)
            .expect("the items make a valid Unified Address")
            .encode(&zcash_protocol::consensus::NetworkType::Main)
    }

    /// ZIP 273 allows a Unified Address with a post-quantum (PQ) receiver, alone or beside an
    /// Orchard receiver. The conversion keeps the Orchard receiver and skips the PQ one.
    #[test]
    fn a_unified_address_with_a_pq_receiver_converts() {
        let _init_guard = zebra_test::init();

        let (_, _, orchard_ua) =
            unified::Address::decode(ORCHARD_UA).expect("the test vector is a Unified Address");
        let orchard = orchard_ua
            .items()
            .into_iter()
            .find(|item| matches!(item, Receiver::Orchard(_)))
            .expect("the test vector has an Orchard receiver");
        let pq = Receiver::PqP2sh(PqP2shReceiver::from_parts(PqScheme::BONSAI, [7; 32]));

        for (items, has_orchard) in [(vec![orchard, pq.clone()], true), (vec![pq], false)] {
            let encoded = encode(items);
            let address = encoded
                .parse::<ZcashAddress>()
                .expect("the address parses")
                .convert::<Address>()
                .expect("the address converts");

            let Address::Unified {
                orchard,
                sapling,
                transparent,
                ..
            } = address
            else {
                panic!("a Unified Address converts to Address::Unified: {encoded}");
            };
            assert_eq!(orchard.is_some(), has_orchard, "{encoded}");
            assert!(sapling.is_none(), "{encoded}");
            assert!(transparent.is_none(), "{encoded}");
        }
    }

    /// ZIP 316 and ZIP 273 require consumers to ignore unrecognized receiver typecodes in a
    /// Unified Address, whether paired with known receivers or with only post-quantum receivers.
    #[test]
    fn a_unified_address_with_an_unknown_receiver_converts() {
        use crate::parameters::NetworkKind;

        let _init_guard = zebra_test::init();

        let (_, _, orchard_ua) =
            unified::Address::decode(ORCHARD_UA).expect("the test vector is a Unified Address");
        let orchard = orchard_ua
            .items()
            .into_iter()
            .find(|item| matches!(item, Receiver::Orchard(_)))
            .expect("the test vector has an Orchard receiver");
        let pq = Receiver::PqP2sh(PqP2shReceiver::from_parts(PqScheme::BONSAI, [7; 32]));
        let unknown = Receiver::Unknown {
            typecode: 0x05,
            data: vec![0xab; 32],
        };

        for (items, has_orchard) in [
            (vec![orchard, pq.clone(), unknown.clone()], true),
            (vec![pq, unknown.clone()], false),
            (vec![unknown], false),
        ] {
            let encoded = encode(items);
            let address = encoded
                .parse::<ZcashAddress>()
                .expect("the address parses")
                .convert::<Address>()
                .expect("unrecognized receivers must be ignored per ZIP 316");

            assert_eq!(address.network(), NetworkKind::Mainnet);
            assert!(!address.is_script_hash());
            assert!(!address.is_transparent());
            assert_eq!(address.payment_address(), None);

            let Address::Unified {
                orchard,
                sapling,
                transparent,
                ..
            } = address
            else {
                panic!("a Unified Address converts to Address::Unified: {encoded}");
            };
            assert_eq!(orchard.is_some(), has_orchard, "{encoded}");
            assert!(sapling.is_none(), "{encoded}");
            assert!(transparent.is_none(), "{encoded}");
        }
    }
}
