//! Oracle for shielded pool freezes (#12826) and the NU8 transaction rules that
//! sit next to them.
//!
//! The block verifier reuses the mempool's verification of a transaction for a
//! block in the same `VerificationRulesEpoch`. That is sound only if no rule
//! that the reuse skips changes inside an epoch (see the "Correctness" section of
//! `zebra_consensus::transaction::epoch`). This oracle builds the epoch that
//! contains a fuzzed height, with fuzzed freeze heights near it, and checks that
//! inside the epoch the network upgrade, every pool's freeze state, the
//! temporary Orchard disabling soft fork, and the freeze verdict for a fuzzed
//! transaction all stay the same.
//!
//! If the input also holds a transaction, it checks that:
//! - a pool's freeze is inactive at `freeze_height - 1` and rejects transactions
//!   that use the pool from `freeze_height` onward, and `frozen_pool_used_by`
//!   agrees with `is_frozen` && `uses_shielded_pool` across all pools;
//! - the ZIP 219 Sapling rules (`sapling_value_balance_non_negative` and
//!   `coinbase_sapling_outputs_empty`) are inactive before NU8 and enforce their
//!   exact error conditions from NU8 onward;
//! - the V7 transparent value pool delta check passes on non-V7 transactions,
//!   reports `TransparentInputNotFound` when spent coins are missing, accepts
//!   exact-sum synthetic spent coins, and returns `SpentValueDeltaMismatch` when
//!   a spent coin shifts by ±1 zatoshi;
//! - the ZIP 317 conventional fee covers the grace actions, unpaid actions don't
//!   increase with the fee, and paying the conventional fee leaves none unpaid.

use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::sync::Arc;

use zcash_primitives::transaction::zip248::BundleType;
use zebra_chain::amount::Amount;
use zebra_chain::block::Height;
use zebra_chain::parameters::{Network, NetworkUpgrade, ShieldedPoolFreezes};
use zebra_chain::serialization::ZcashDeserialize;
use zebra_chain::shielded_pool::ShieldedPool;
use zebra_chain::transaction::{zip317, Transaction, TxVersion, UnminedTx};
use zebra_chain::transparent::{self, PqFormat, PqLock, PqScheme, Utxo, PQ_COIN_LEGACY_SCRIPT};
use zebra_consensus::error::TransactionError;
use zebra_consensus::transaction::check;
use zebra_consensus::transaction::epoch::VerificationRulesEpoch;

/// The number of control bytes before the optional transaction.
pub const HEADER_LEN: usize = 8;

/// How far from the fuzzed height the oracle probes the epoch, in blocks.
const PROBE_RADIUS: u32 = 64;

/// What the oracle did with an input, for tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The input was too short.
    TooShort,
    /// The epoch checks passed, and the rest of the input isn't a transaction.
    EpochChecked,
    /// The epoch and transaction checks passed.
    TransactionChecked,
}

/// Decoded network, height, anchor heights, and freeze configuration for one fuzz input.
struct FreezeContext {
    network: Network,
    anchors: Vec<u32>,
    height: Height,
    freezes: ShieldedPoolFreezes,
}

impl FreezeContext {
    fn from_header(header: &[u8]) -> Self {
        let network = if header[0] & 1 == 0 {
            Network::Mainnet
        } else {
            Network::new_default_testnet()
        };

        // Fuzz heights near the activation heights, where epochs start and end.
        let mut anchors: Vec<u32> = network.activation_list().keys().map(|h| h.0).collect();
        anchors.extend(
            network
                .temporary_orchard_disabling_soft_fork_height()
                .map(|h| h.0),
        );
        let anchor = anchors[usize::from(header[4]) % anchors.len()];
        let offset = i32::from(i16::from_le_bytes([header[5], header[6]]));
        let height = Height(anchor.saturating_add_signed(offset).max(1));

        let mut freezes = ShieldedPoolFreezes::builtin(&network);
        for (index, pool) in ShieldedPool::ALL.into_iter().enumerate() {
            if header[0] & (2 << index) != 0 {
                let freeze_offset = i32::from(header[1 + index] as i8);
                let freeze_height = Height(height.0.saturating_add_signed(freeze_offset).max(1));
                freezes = freezes.with_configured_height(pool, freeze_height);
            }
        }

        Self {
            network,
            anchors,
            height,
            freezes,
        }
    }

    fn probe_heights(&self) -> Vec<Height> {
        let low = self.height.0.saturating_sub(PROBE_RADIUS).max(1);
        let high = self.height.0.saturating_add(PROBE_RADIUS);
        let freeze_edges = self
            .freezes
            .heights()
            .flat_map(|h| [h.0.saturating_sub(1).max(1), h.0]);
        let anchor_edges = self
            .anchors
            .iter()
            .flat_map(|&a| [a.saturating_sub(1).max(1), a]);
        (low..=high)
            .chain(freeze_edges)
            .chain(anchor_edges)
            .map(Height)
            .collect()
    }

    /// Checks that nothing the mempool reuse skips changes inside the epoch containing `height`.
    fn check_epoch(&self, tx: Option<&Transaction>) {
        let epoch = VerificationRulesEpoch::containing(&self.network, &self.freezes, self.height);
        assert!(epoch.contains(self.height), "an epoch contains its height");

        let baseline = EpochSnapshot::at(self, tx);
        assert_eq!(epoch.network_upgrade(), baseline.network_upgrade);

        for probe in self
            .probe_heights()
            .into_iter()
            .filter(|probe| epoch.contains(*probe))
        {
            baseline.assert_matches(self, probe, tx);
        }
    }
}

/// Consensus rule snapshot at a reference height inside a `VerificationRulesEpoch`.
struct EpochSnapshot {
    network_upgrade: NetworkUpgrade,
    soft_fork: bool,
    frozen: [bool; 3],
    verdict: Option<Option<ShieldedPool>>,
}

impl EpochSnapshot {
    fn at(ctx: &FreezeContext, tx: Option<&Transaction>) -> Self {
        let height = ctx.height;
        let frozen = ShieldedPool::ALL.map(|pool| ctx.freezes.is_frozen(pool, height));
        let verdict = tx.map(|tx| {
            ctx.freezes
                .frozen_pool_used_by(tx, height)
                .map(|(pool, _)| pool)
        });
        Self {
            network_upgrade: NetworkUpgrade::current(&ctx.network, height),
            soft_fork: ctx
                .network
                .temporary_orchard_disabling_soft_fork_active(height),
            frozen,
            verdict,
        }
    }

    fn assert_matches(&self, ctx: &FreezeContext, probe: Height, tx: Option<&Transaction>) {
        assert_eq!(
            NetworkUpgrade::current(&ctx.network, probe),
            self.network_upgrade,
            "the network upgrade changes inside the epoch of {:?}, at {probe:?}",
            ctx.height,
        );
        assert_eq!(
            ctx.network
                .temporary_orchard_disabling_soft_fork_active(probe),
            self.soft_fork,
            "the Orchard disabling soft fork changes inside the epoch of {:?}, at {probe:?}",
            ctx.height,
        );
        for (pool, was_frozen) in ShieldedPool::ALL.into_iter().zip(self.frozen) {
            assert_eq!(
                ctx.freezes.is_frozen(pool, probe),
                was_frozen,
                "the {pool:?} freeze changes inside the epoch of {:?}, at {probe:?}",
                ctx.height,
            );
        }
        if let (Some(tx), Some(expected_verdict)) = (tx, self.verdict) {
            assert_eq!(
                ctx.freezes
                    .frozen_pool_used_by(tx, probe)
                    .map(|(pool, _)| pool),
                expected_verdict,
                "the freeze verdict changes inside the epoch of {:?}, at {probe:?}",
                ctx.height,
            );
        }
    }
}

/// Runs every check on `data`. Panics if a check fails.
///
/// Layout:
/// - `data[0]`: bit 0 picks Mainnet or the default Testnet; bits 1-3 enable the Sapling,
///   Orchard and Ironwood freezes.
/// - `data[1..4]`: each pool's freeze height, as a signed offset from the fuzzed height.
/// - `data[4]`: which activation height the fuzzed height is near.
/// - `data[5..7]`: the fuzzed height's signed offset from that activation height.
/// - `data[7]`: unused, so that the transaction starts at a fixed offset.
/// - `data[8..]`: an optional serialized transaction.
pub fn check_freeze_and_rules(data: &[u8]) -> Outcome {
    if data.len() < HEADER_LEN {
        return Outcome::TooShort;
    }

    let ctx = FreezeContext::from_header(&data[..HEADER_LEN]);
    let tx = Transaction::zcash_deserialize(Cursor::new(&data[HEADER_LEN..])).ok();

    ctx.check_epoch(tx.as_ref());

    let Some(tx) = tx else {
        return Outcome::EpochChecked;
    };

    check_freeze_rejection(&tx, &ctx);
    check_zip219_activation(&tx);
    check_transparent_delta(&tx);
    check_zip317(&tx);

    Outcome::TransactionChecked
}

/// Checks that each frozen pool is inactive before its freeze height, rejects a transaction that
/// uses it from its freeze height onward, and matches `is_frozen` && `uses_shielded_pool`.
fn check_freeze_rejection(tx: &Transaction, ctx: &FreezeContext) {
    let freezes = &ctx.freezes;
    let expected_rejected = ShieldedPool::ALL
        .into_iter()
        .any(|pool| freezes.is_frozen(pool, ctx.height) && tx.uses_shielded_pool(pool));
    assert_eq!(
        freezes.frozen_pool_used_by(tx, ctx.height).is_some(),
        expected_rejected,
        "frozen_pool_used_by must agree with is_frozen && uses_shielded_pool at {:?}",
        ctx.height,
    );

    for pool in ShieldedPool::ALL {
        check_pool_freeze_height(tx, freezes, pool);
        check_v7_pool_bundle_presence(tx, pool);
    }
}

fn check_pool_freeze_height(tx: &Transaction, freezes: &ShieldedPoolFreezes, pool: ShieldedPool) {
    let Some(freeze) = freezes.get(pool) else {
        return;
    };
    if freeze.height.0 > 1 {
        let before = Height(freeze.height.0 - 1);
        assert!(
            !freezes.is_frozen(pool, before),
            "{pool:?} must not be frozen before its freeze height {:?}",
            freeze.height,
        );
    }
    if !tx.uses_shielded_pool(pool) {
        return;
    }
    for at in [freeze.height, Height(freeze.height.0.saturating_add(1))] {
        assert!(
            freezes.frozen_pool_used_by(tx, at).is_some(),
            "a transaction that uses {pool:?} passes its freeze at {at:?}",
        );
    }
}

fn check_v7_pool_bundle_presence(tx: &Transaction, pool: ShieldedPool) {
    if tx.tx_version() != TxVersion::V7 {
        return;
    }
    let has_bundle = match pool {
        ShieldedPool::Sapling => tx.has_sapling_shielded_data(),
        ShieldedPool::Orchard => tx.has_orchard_shielded_data(),
        ShieldedPool::Ironwood => tx.has_ironwood_shielded_data(),
    };
    if has_bundle {
        assert!(
            tx.uses_shielded_pool(pool),
            "a V7 transaction with a {pool:?} bundle uses {pool:?}",
        );
    }
}

/// Checks that the ZIP 219 Sapling rules are inactive before NU8 and enforce exact errors at NU8.
fn check_zip219_activation(tx: &Transaction) {
    for upgrade in [
        NetworkUpgrade::Nu6_1,
        NetworkUpgrade::Nu6_3,
        NetworkUpgrade::Nu7,
    ] {
        assert_eq!(
            check::sapling_value_balance_non_negative(tx, upgrade),
            Ok(())
        );
        assert_eq!(check::coinbase_sapling_outputs_empty(tx, upgrade), Ok(()));
    }

    let expected_balance = if tx.sapling_value_balance().sapling_amount().zatoshis() < 0 {
        Err(TransactionError::NegativeSaplingValueBalance)
    } else {
        Ok(())
    };
    assert_eq!(
        check::sapling_value_balance_non_negative(tx, NetworkUpgrade::Nu8),
        expected_balance,
    );

    let expected_coinbase = if tx.is_coinbase() && tx.sapling_outputs().next().is_some() {
        Err(TransactionError::CoinbaseHasSaplingOutputs)
    } else {
        Ok(())
    };
    assert_eq!(
        check::coinbase_sapling_outputs_empty(tx, NetworkUpgrade::Nu8),
        expected_coinbase,
    );
}

/// Checks the V7 transparent value pool delta check against exact-sum synthetic spent coins.
fn check_transparent_delta(tx: &Transaction) {
    if tx.tx_version() != TxVersion::V7 {
        assert_eq!(
            check::transparent_delta_matches_spent_coins(tx, &HashMap::new()),
            Ok(()),
            "transparent_delta_matches_spent_coins must be a no-op for non-V7 transactions",
        );
        return;
    }

    let created: i128 = tx
        .outputs()
        .iter()
        .map(|o| i128::from(o.value().zatoshis()))
        .chain(
            tx.pq_outputs()
                .iter()
                .map(|o| i128::from(o.value().zatoshis())),
        )
        .sum();
    let delta = tx
        .value_pool_deltas()
        .value_delta(BundleType::TRANSPARENT)
        .map_or(0, i64::from);

    let spent: Vec<transparent::OutPoint> = tx.spent_outpoints().collect();
    if spent.is_empty() {
        let expected = if i128::from(delta) == -created {
            Ok(())
        } else {
            Err(TransactionError::SpentValueDeltaMismatch)
        };
        assert_eq!(
            check::transparent_delta_matches_spent_coins(tx, &HashMap::new()),
            expected,
        );
        return;
    }

    assert_eq!(
        check::transparent_delta_matches_spent_coins(tx, &HashMap::new()),
        Err(TransactionError::TransparentInputNotFound),
        "a missing spent coin must be reported as missing",
    );

    check_synthetic_spent_utxos(tx, &spent, i128::from(delta) + created);
}

/// Synthetic UTXO values distributed across a transaction's unique spent inputs.
#[derive(Clone, Copy)]
struct SyntheticAmounts {
    base: Amount<zebra_chain::amount::NonNegative>,
    first: Amount<zebra_chain::amount::NonNegative>,
    matches_required: bool,
}

impl SyntheticAmounts {
    fn for_inputs(spent: &[transparent::OutPoint], required_spent: i128) -> Self {
        let count = i128::try_from(spent.len()).expect("input count fits in i128");
        if required_spent >= 0 {
            let base = required_spent / count;
            let first = base + (required_spent % count);
            if let (Some(base), Some(first)) = (
                u64::try_from(base)
                    .ok()
                    .and_then(|v| Amount::try_from(v).ok()),
                u64::try_from(first)
                    .ok()
                    .and_then(|v| Amount::try_from(v).ok()),
            ) {
                return Self {
                    base,
                    first,
                    matches_required: true,
                };
            }
        }
        Self {
            base: Amount::zero(),
            first: Amount::zero(),
            matches_required: false,
        }
    }
}

fn check_synthetic_spent_utxos(
    tx: &Transaction,
    spent: &[transparent::OutPoint],
    required_spent: i128,
) {
    let unique: HashSet<transparent::OutPoint> = spent.iter().copied().collect();
    if unique.len() != spent.len() {
        return;
    }

    let amounts = SyntheticAmounts::for_inputs(spent, required_spent);
    let mut utxos = build_synthetic_utxos(tx, spent, amounts);
    if !amounts.matches_required {
        assert_eq!(
            check::transparent_delta_matches_spent_coins(tx, &utxos),
            Err(TransactionError::SpentValueDeltaMismatch),
        );
        return;
    }

    assert_eq!(
        check::transparent_delta_matches_spent_coins(tx, &utxos),
        Ok(()),
        "exact-sum synthetic spent coins must satisfy transparent_delta_matches_spent_coins",
    );

    let first_zats = amounts.first.zatoshis();
    for shifted in [first_zats.checked_add(1), first_zats.checked_sub(1)]
        .into_iter()
        .flatten()
    {
        if let Ok(shifted_amount) = Amount::try_from(shifted) {
            utxos
                .get_mut(&spent[0])
                .expect("the coin was inserted")
                .output
                .value = shifted_amount;
            assert_eq!(
                check::transparent_delta_matches_spent_coins(tx, &utxos),
                Err(TransactionError::SpentValueDeltaMismatch),
                "shifting a spent coin by one zatoshi must break a matching delta",
            );
        }
    }
}

fn build_synthetic_utxos(
    tx: &Transaction,
    spent: &[transparent::OutPoint],
    amounts: SyntheticAmounts,
) -> HashMap<transparent::OutPoint, Utxo> {
    let pq_spent: HashSet<transparent::OutPoint> = tx.pq_spent_outpoints().collect();
    let mut utxos = HashMap::with_capacity(spent.len());
    for (idx, outpoint) in spent.iter().enumerate() {
        let (lock_script, pq_lock) = if pq_spent.contains(outpoint) {
            (
                transparent::Script::new(&PQ_COIN_LEGACY_SCRIPT),
                Some(Box::new(PqLock {
                    format: PqFormat::ZERO,
                    scheme: PqScheme::BONSAI,
                    commitment: [0xaa; transparent::PQ_COMMITMENT_LEN],
                })),
            )
        } else {
            (transparent::Script::new(&[0x51]), None)
        };
        utxos.insert(
            *outpoint,
            Utxo {
                output: transparent::Output {
                    value: if idx == 0 {
                        amounts.first
                    } else {
                        amounts.base
                    },
                    lock_script,
                },
                height: Height(1),
                from_coinbase: false,
                pq_lock,
            },
        );
    }
    utxos
}

/// Checks that the ZIP 317 fee functions agree with each other.
fn check_zip317(tx: &Transaction) {
    let fee = zip317::conventional_fee(tx);
    assert!(fee.zatoshis() >= (2 * zip317::MARGINAL_FEE) as i64);

    let unmined = UnminedTx::from(Arc::new(tx.clone()));
    let at_zero = zip317::unpaid_actions(&unmined, Amount::zero());
    let at_one_action = zip317::unpaid_actions(
        &unmined,
        Amount::try_from(zip317::MARGINAL_FEE).expect("valid amount"),
    );
    let at_fee = zip317::unpaid_actions(&unmined, fee);

    assert!(
        at_zero >= 2,
        "a free transaction has at least the grace actions unpaid"
    );
    assert!(at_zero >= at_one_action && at_one_action >= at_fee);
    assert_eq!(
        at_fee, 0,
        "paying the conventional fee leaves no unpaid actions"
    );
}

/// Prefixes `tx_bytes` with a header cycling across both networks, all 8 freeze masks
/// (including mask 0 for built-in freezes only), and anchor heights, for seeds.
pub fn seed_inputs(tx_bytes: &[u8], index: usize) -> Vec<u8> {
    let mut input = vec![
        // Testnet on odd seeds, and all 8 freeze masks (0..=7) across seeds.
        (index as u8 & 1) | ((index as u8 % 8) << 1),
        // Freezes just below, at, and just above the fuzzed height.
        0xff,
        0x00,
        0x01,
        index as u8,
        0x00,
        0x00,
        0x00,
    ];
    input.extend_from_slice(tx_bytes);
    input
}

#[cfg(test)]
mod tests {
    use super::*;
    use orchard::bundle::{BundleVersion, Flags};
    use zcash_protocol::value::ZatBalance;
    use zebra_chain::serialization::ZcashSerialize;
    use zebra_chain::transaction::arbitrary::{fake_orchard_bundle, fake_v6_transaction};
    use zebra_chain::transaction::LockTime;

    #[test]
    fn freeze_errors_keep_their_misbehavior_scores() {
        // A node that hasn't adopted a freeze relays transactions that break it honestly.
        for pool in ShieldedPool::ALL {
            assert_eq!(
                TransactionError::FrozenShieldedPool {
                    pool,
                    freeze_height: Height(1),
                }
                .mempool_misbehavior_score(),
                0
            );
        }
        assert_eq!(
            TransactionError::SpentValueDeltaMismatch.mempool_misbehavior_score(),
            100
        );
    }

    #[test]
    fn checks_epochs_near_every_activation_height_on_both_networks() {
        for network_bit in [0u8, 1] {
            for anchor in 0..32u8 {
                for offset in [-2i16, -1, 0, 1, 2] {
                    let [lo, hi] = offset.to_le_bytes();
                    let input = [network_bit | 0b1110, 0xff, 0x00, 0x01, anchor, lo, hi, 0];
                    assert_eq!(check_freeze_and_rules(&input), Outcome::EpochChecked);
                }
            }
        }
    }

    #[test]
    fn checks_a_shielded_transaction_against_every_freeze_mask() {
        let orchard = fake_orchard_bundle(
            Flags::from_byte(0b011, BundleVersion::orchard_v3()).unwrap(),
            ZatBalance::from_i64(0).unwrap(),
            2,
            1,
            BundleVersion::orchard_v3(),
        );
        let ironwood = fake_orchard_bundle(
            Flags::from_byte(0b111, BundleVersion::ironwood_v3()).unwrap(),
            ZatBalance::from_i64(0).unwrap(),
            2,
            2,
            BundleVersion::ironwood_v3(),
        );
        let tx = fake_v6_transaction(NetworkUpgrade::Nu6_3, Some(orchard), Some(ironwood));
        let tx_bytes = tx.zcash_serialize_to_vec().unwrap();

        for index in 0..16 {
            assert_eq!(
                check_freeze_and_rules(&seed_inputs(&tx_bytes, index)),
                Outcome::TransactionChecked
            );
        }
    }

    #[test]
    fn checks_v7_transparent_delta_exact_match_and_shift() {
        let tx = Transaction::test_v7(
            vec![transparent::Input::PrevOut {
                outpoint: transparent::OutPoint {
                    hash: zebra_chain::transaction::Hash([0x11; 32]),
                    index: 0,
                },
                unlock_script: transparent::Script::new(&[0x51]),
                sequence: u32::MAX,
            }],
            vec![transparent::Output {
                value: Amount::try_from(90_000_u64).unwrap(),
                lock_script: transparent::Script::new(&[0x51]),
            }],
            Vec::new(),
            Vec::new(),
            LockTime::Height(Height(3_685_000)),
            Height(3_685_500),
        );
        let tx_bytes = tx.zcash_serialize_to_vec().unwrap();
        assert_eq!(
            check_freeze_and_rules(&seed_inputs(&tx_bytes, 0)),
            Outcome::TransactionChecked
        );
    }

    #[test]
    fn short_input_is_ignored() {
        assert_eq!(check_freeze_and_rules(&[]), Outcome::TooShort);
        assert_eq!(check_freeze_and_rules(&[0; 7]), Outcome::TooShort);
    }
}
