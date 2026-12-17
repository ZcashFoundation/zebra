//! Response type for the `validateaddress` RPC.

use derive_getters::Getters;
use derive_new::new;
use jsonrpsee::core::RpcResult;
use zcash_address::{
    unified::{self, Encoding},
    ParseError, ToAddress, ZcashAddress,
};
use zebra_chain::{
    parameters::{Network, NetworkKind},
    primitives,
};

use crate::methods::types::validate_address;

/// `validateaddress` response
#[derive(
    Clone, Default, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, Getters, new,
)]
pub struct ValidateAddressResponse {
    /// Whether the address is valid.
    ///
    /// If not, this is the only property returned.
    #[serde(rename = "isvalid")]
    pub(crate) is_valid: bool,

    /// The zcash address that has been validated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) address: Option<String>,

    /// If the key is a script.
    #[serde(rename = "isscript")]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[getter(copy)]
    pub(crate) is_script: Option<bool>,
}

impl ValidateAddressResponse {
    /// Creates an empty response with `isvalid` of false.
    pub fn invalid() -> Self {
        Self::default()
    }
}

/// The maximum length of an address string that [`parse_zcash_address`] attempts to decode as
/// Base58Check, in bytes.
///
/// The longest valid Base58Check address is a Sprout address, at 95 characters. Sapling and TEX
/// addresses are shorter, so only a Unified Address can be longer than this.
pub const MAX_NON_UNIFIED_ADDRESS_STRING_LEN: usize = 128;

/// Parses an address string from an untrusted source, in time linear in its length.
///
/// Returns the same address as [`ZcashAddress::from_str`](std::str::FromStr::from_str), which
/// ignores leading and trailing whitespace, but never attempts to Base58-decode a long string:
/// Base58 decoding takes quadratic time in the length of the string, and the checksum is only
/// verified after the whole string is decoded.
///
/// # Errors
///
/// Returns the same error as `ZcashAddress::from_str` for a string of at most
/// [`MAX_NON_UNIFIED_ADDRESS_STRING_LEN`] bytes after trimming. A longer string that is not a
/// Unified Address is [`ParseError::NotZcash`].
pub fn parse_zcash_address(raw_address: &str) -> Result<ZcashAddress, ParseError> {
    let address = raw_address.trim();

    if address.len() <= MAX_NON_UNIFIED_ADDRESS_STRING_LEN {
        return address.parse();
    }

    match unified::Address::decode(address) {
        Ok((network, _revision, address)) => Ok(ZcashAddress::from_unified(network, address)),
        Err(unified::ParseError::NotUnified | unified::ParseError::UnknownPrefix(_)) => {
            Err(ParseError::NotZcash)
        }
        Err(error) => Err(error.into()),
    }
}

/// Checks if a zcash transparent address of type P2PKH, P2SH or TEX is valid.
/// Returns information about the given address if valid.
pub fn validate_address(
    network: Network,
    raw_address: String,
) -> RpcResult<ValidateAddressResponse> {
    let Ok(address) = parse_zcash_address(&raw_address) else {
        return Ok(ValidateAddressResponse::invalid());
    };

    let address = match address.convert::<primitives::Address>() {
        Ok(address) => address,
        Err(err) => {
            tracing::debug!(?err, "conversion error");
            return Ok(ValidateAddressResponse::invalid());
        }
    };

    // We want to match zcashd's behaviour
    if !address.is_transparent() {
        return Ok(ValidateAddressResponse::invalid());
    }

    // Testnet & regtest share format; only mainnet differs.
    let addr_is_mainnet = matches!(address.network(), NetworkKind::Mainnet);
    let net_is_mainnet = network.kind() == NetworkKind::Mainnet;

    if addr_is_mainnet != net_is_mainnet {
        tracing::info!(
            ?network,
            address_network = ?address.network(),
            "invalid address in validateaddress RPC: Zebra's configured network must match address network"
        );
        return Ok(validate_address::ValidateAddressResponse::invalid());
    }

    Ok(validate_address::ValidateAddressResponse {
        address: Some(raw_address),
        is_valid: true,
        is_script: Some(address.is_script_hash()),
    })
}

#[cfg(test)]
mod tests {
    use crate::methods::types::z_validate_address::{
        z_validate_address, ZValidateAddressResponse, ZValidateAddressType,
    };

    use super::*;

    const P2PKH: &str = "t1fMAAnYrpwt1HQ8ZqxeFqVSSi6PQjwTLUm";
    const TEX: &str = "tex1s2rt77ggv6q989lr49rkgzmh5slsksa9khdgte";
    const SPROUT: &str = "zcWsmqT4X2V4jgxbgiCzyrAfRT1vi1F4sn7M5Pkh66izzw8Uk7LBGAH3DtcSMJeUb2pi3W4SQF8LMKkU2cUuVP68yAGcomL";
    const SAPLING: &str =
        "zs1z7rejlpsa98s2rrrfkwmaxu53e4ue0ulcrw0h4x5g8jl04tak0d3mm47vdtahatqrlkngh9slya";
    const UNIFIED: &str = "u1c4ndwzy9hx70zjdtq4qt4x3c7zm0fnh85g9thsc8sunjcpk905w898pdvw82gdpj2p0mggs9tm23u6mzwk3xn4q25fq4czglssz5l6rlj268wfamxn7z4pvmgxwfl55xf0ua2u03afw66579fplkh8mvx2tp6t8er3zvvvtvf8e43mjv7n32st3zpvamfpvmxdrnzesakax8jrq3l3e";

    /// A ZIP 316 Revision 2 Unified Address with a receiver of typecode 0x04, the transparent
    /// receiver type of the draft Post-Quantum Transparent Protocol.
    const UNIFIED_R2_PQ: &str = "tutest1zrphze6tmkl60jytvaj5cp088kzlz6t698ey8m5ym9an9d03spemy6pjssejp8485mspu0d8wws84namazud8edmhe55z25hcauuhc4uy5hqew5t5kjq24a2xc5x7w9k93p85ddp0m5d3qxvuagm4td39yn4vgzh";

    /// Returns `address` with more surrounding whitespace than the Base58Check length bound.
    fn padded(address: &str) -> String {
        let padding = "\n".repeat(MAX_NON_UNIFIED_ADDRESS_STRING_LEN + 1);

        format!("{padding}{address}{padding}")
    }

    /// Long strings are rejected without Base58-decoding them, which takes quadratic time.
    ///
    /// Without the length bound, decoding the strings in this test takes minutes or hours.
    #[test]
    fn long_base58_strings_are_invalid() {
        let _init_guard = zebra_test::init();

        for len in [
            MAX_NON_UNIFIED_ADDRESS_STRING_LEN + 1,
            1_000,
            4 * 1024 * 1024,
        ] {
            for address in ["9".repeat(len), padded(&"9".repeat(len))] {
                assert_eq!(parse_zcash_address(&address), Err(ParseError::NotZcash));

                assert_eq!(
                    validate_address(Network::Mainnet, address.clone()),
                    Ok(ValidateAddressResponse::invalid()),
                );
                assert_eq!(
                    z_validate_address(Network::Mainnet, address),
                    Ok(ZValidateAddressResponse::invalid()),
                );
            }
        }
    }

    /// The length bound does not change the result for any valid address, including a Unified
    /// Address longer than the bound, and addresses with surrounding whitespace.
    #[test]
    fn valid_addresses_parse_like_zcash_address() {
        let _init_guard = zebra_test::init();

        assert!(SPROUT.len() <= MAX_NON_UNIFIED_ADDRESS_STRING_LEN);
        assert!(UNIFIED.len() > MAX_NON_UNIFIED_ADDRESS_STRING_LEN);

        assert!(UNIFIED_R2_PQ.len() > MAX_NON_UNIFIED_ADDRESS_STRING_LEN);

        for address in [P2PKH, TEX, SPROUT, SAPLING, UNIFIED, UNIFIED_R2_PQ] {
            let expected = address
                .parse::<ZcashAddress>()
                .expect("test vector is a valid address");

            assert_eq!(parse_zcash_address(address), Ok(expected.clone()));
            assert_eq!(parse_zcash_address(&padded(address)), Ok(expected));
        }

        for address in [P2PKH.to_string(), padded(P2PKH)] {
            let response = validate_address(Network::Mainnet, address.clone())
                .expect("validateaddress does not return errors");

            assert!(response.is_valid);
            assert_eq!(response.address, Some(address));
        }

        // The bound does not change what the RPCs return for a Revision 2 address either.
        for address in [UNIFIED_R2_PQ.to_string(), padded(UNIFIED_R2_PQ)] {
            let expected = match address
                .parse::<ZcashAddress>()
                .expect("test vector is a valid address")
                .convert::<primitives::Address>()
            {
                Ok(_) => ZValidateAddressResponse {
                    is_valid: true,
                    address: Some(address.clone()),
                    address_type: Some(ZValidateAddressType::Unified),
                    is_mine: Some(false),
                },
                Err(_) => ZValidateAddressResponse::invalid(),
            };

            assert_eq!(
                z_validate_address(Network::new_default_testnet(), address),
                Ok(expected)
            );
        }

        for (address, address_type) in [
            (P2PKH, ZValidateAddressType::P2pkh),
            (SAPLING, ZValidateAddressType::Sapling),
            (UNIFIED, ZValidateAddressType::Unified),
        ] {
            for address in [address.to_string(), padded(address)] {
                assert_eq!(
                    z_validate_address(Network::Mainnet, address.clone()),
                    Ok(ZValidateAddressResponse {
                        is_valid: true,
                        address: Some(address),
                        address_type: Some(address_type),
                        is_mine: Some(false),
                    }),
                );
            }
        }
    }
}
