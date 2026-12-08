use proptest::{collection::vec, prelude::*};
use zcash_transparent::bundle::{PqFormat, PqScheme, PQ_COMMITMENT_LEN};

use crate::{
    amount::{Amount, NonNegative},
    block,
    parameters::NetworkKind,
    serialization::TrustedPreallocate,
    transparent::{Output, OutputIndex, PqInput, PqLock, PqOutput, Utxo},
    LedgerState,
};

use super::{serialize::GENESIS_COINBASE_SCRIPT_SIG, Address, Input, OutPoint, Script};

impl Input {
    /// Construct a strategy for creating valid-ish vecs of Inputs.
    pub fn vec_strategy(ledger_state: &LedgerState, max_size: usize) -> BoxedStrategy<Vec<Self>> {
        if ledger_state.has_coinbase {
            Self::arbitrary_with(Some(ledger_state.height))
                .prop_map(|input| vec![input])
                .boxed()
        } else {
            vec(Self::arbitrary_with(None), 1..=max_size).boxed()
        }
    }
}

impl Arbitrary for Input {
    type Parameters = Option<block::Height>;

    fn arbitrary_with(height: Self::Parameters) -> Self::Strategy {
        if let Some(height) = height {
            (vec(any::<u8>(), 1..95), any::<u32>())
                .prop_map(move |(data, sequence)| Input::Coinbase {
                    height,
                    data: if height.is_min() {
                        GENESIS_COINBASE_SCRIPT_SIG.to_vec()
                    } else {
                        data
                    },
                    sequence,
                })
                .boxed()
        } else {
            (any::<OutPoint>(), any::<Script>(), any::<u32>())
                .prop_map(|(outpoint, unlock_script, sequence)| Input::PrevOut {
                    outpoint,
                    unlock_script,
                    sequence,
                })
                .boxed()
        }
    }

    type Strategy = BoxedStrategy<Self>;
}

impl Arbitrary for Address {
    type Parameters = ();

    fn arbitrary_with(_args: ()) -> Self::Strategy {
        any::<(bool, bool, [u8; 20])>()
            .prop_map(|(is_mainnet, is_p2pkh, hash_bytes)| {
                let network = if is_mainnet {
                    NetworkKind::Mainnet
                } else {
                    NetworkKind::Testnet
                };

                if is_p2pkh {
                    Address::from_pub_key_hash(network, hash_bytes)
                } else {
                    Address::from_script_hash(network, hash_bytes)
                }
            })
            .boxed()
    }

    type Strategy = BoxedStrategy<Self>;
}

impl Arbitrary for OutputIndex {
    type Parameters = ();

    fn arbitrary_with(_args: ()) -> Self::Strategy {
        (0..=Output::max_allocation())
            .prop_map(OutputIndex::from_u64)
            .boxed()
    }

    type Strategy = BoxedStrategy<Self>;
}

impl Arbitrary for PqLock {
    type Parameters = ();

    /// Samples locks with the only defined format and scheme pair, format 0 with Bonsai.
    fn arbitrary_with(_args: ()) -> Self::Strategy {
        any::<[u8; PQ_COMMITMENT_LEN]>()
            .prop_map(|commitment| PqLock {
                format: PqFormat::ZERO,
                scheme: PqScheme::BONSAI,
                commitment,
            })
            .boxed()
    }

    type Strategy = BoxedStrategy<Self>;
}

impl Arbitrary for PqOutput {
    type Parameters = ();

    fn arbitrary_with(_args: ()) -> Self::Strategy {
        (any::<Amount<NonNegative>>(), any::<PqLock>())
            .prop_map(|(value, lock)| PqOutput::new(value, lock))
            .boxed()
    }

    type Strategy = BoxedStrategy<Self>;
}

impl Arbitrary for PqInput {
    type Parameters = ();

    fn arbitrary_with(_args: ()) -> Self::Strategy {
        (any::<OutPoint>(), any::<u32>(), any::<Script>())
            .prop_map(|(outpoint, sequence, unlock_script)| PqInput {
                outpoint,
                sequence,
                unlock_script,
            })
            .boxed()
    }

    type Strategy = BoxedStrategy<Self>;
}

impl Arbitrary for Utxo {
    type Parameters = ();

    /// Samples legacy and post-quantum coins, mostly legacy.
    ///
    /// A post-quantum coin comes from [`Utxo::new_pq`], so its legacy output always holds the
    /// placeholder script.
    fn arbitrary_with(_args: ()) -> Self::Strategy {
        let legacy = (any::<Output>(), any::<block::Height>(), any::<bool>())
            .prop_map(|(output, height, from_coinbase)| Utxo::new(output, height, from_coinbase));
        let pq = (any::<PqOutput>(), any::<block::Height>(), any::<bool>()).prop_map(
            |(output, height, from_coinbase)| Utxo::new_pq(output, height, from_coinbase),
        );

        prop_oneof![3 => legacy, 1 => pq].boxed()
    }

    type Strategy = BoxedStrategy<Self>;
}
