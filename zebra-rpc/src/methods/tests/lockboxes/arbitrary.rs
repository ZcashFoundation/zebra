//! Generation of chain-info responses for wire-format tests.

use proptest::prelude::*;
use zebra_chain::{
    block::{Hash, Height},
    parameters::{
        ConsensusBranchId, FreezeHeightSource, Network, NetworkUpgrade, ShieldedPoolFreeze,
    },
    shielded_pool::ShieldedPool,
};

use super::{balance_strategy, state_balances};
use crate::methods::{
    ConsensusBranchIdHex, GetBlockchainInfoBalance as Balance, GetBlockchainInfoResponse,
    NetworkUpgradeInfo, NetworkUpgradeStatus, TipConsensusBranch,
};

impl Arbitrary for GetBlockchainInfoResponse {
    type Parameters = ();
    type Strategy = BoxedStrategy<Self>;

    fn arbitrary_with((): ()) -> Self::Strategy {
        (
            any::<Network>(),
            1..6_000_000_u32,
            0..100_000_u32,
            any::<[u8; 32]>(),
            any::<[u64; 3]>(),
            (1..=65_535_u16, 0..=1024_u16),
            prop::array::uniform8(balance_strategy()),
            any::<bool>(),
            prop::collection::btree_map(
                any::<ShieldedPool>(),
                (any::<Height>(), any::<bool>()),
                0..=ShieldedPool::ALL.len(),
            ),
        )
            .prop_map(
                |(
                    network,
                    height,
                    remaining_blocks,
                    hash,
                    [chain_work, size_on_disk, commitments],
                    (difficulty, progress),
                    amounts,
                    report_nsm,
                    freezes,
                )| {
                    let height = Height(height);
                    let balances = state_balances(amounts);

                    let branch_at = |height| {
                        ConsensusBranchIdHex(
                            NetworkUpgrade::current(&network, height)
                                .branch_id()
                                .unwrap_or(ConsensusBranchId::RPC_MISSING_ID),
                        )
                    };

                    let upgrades = network
                        .full_activation_list()
                        .into_iter()
                        .filter_map(|(activation_height, name)| {
                            let status = if activation_height <= height {
                                NetworkUpgradeStatus::Active
                            } else {
                                NetworkUpgradeStatus::Pending
                            };

                            Some((
                                ConsensusBranchIdHex(name.branch_id()?),
                                NetworkUpgradeInfo::from_parts(name, activation_height, status),
                            ))
                        })
                        .collect();

                    GetBlockchainInfoResponse {
                        chain: network.bip70_network_name(),
                        blocks: height,
                        headers: height,
                        estimated_height: Height(height.0 + remaining_blocks),
                        best_block_hash: Hash(hash),
                        difficulty: f64::from(difficulty),
                        initial_block_download_complete: remaining_blocks == 0,
                        verification_progress: f64::from(progress) / 1024.0,
                        chain_work,
                        size_on_disk,
                        commitments,
                        pruned: false,
                        chain_supply: Balance::chain_supply(balances),
                        value_pools: Balance::value_pools(balances, None),
                        nsm_value_balance: report_nsm
                            .then(|| Balance::nsm(&network, height, balances.nsm_amount(), None)),
                        upgrades,
                        consensus: TipConsensusBranch {
                            chain_tip: branch_at(height),
                            next_block: branch_at(Height(height.0 + 1)),
                        },
                        shielded_pool_freezes: freezes
                            .into_iter()
                            .map(|(pool, (height, builtin))| {
                                let source = if builtin {
                                    FreezeHeightSource::Builtin
                                } else {
                                    FreezeHeightSource::Configured
                                };
                                (pool, ShieldedPoolFreeze { height, source })
                            })
                            .collect(),
                    }
                },
            )
            .boxed()
    }
}
