//! The network upgrade active at the chain tip, and the next scheduled upgrade.

use zebra_chain::parameters::NetworkUpgrade;

use crate::rpc::{RpcBlockchainInfo, RpcUpgrade};

/// A network upgrade named in a `getblockchaininfo` response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Upgrade {
    pub name: String,
    /// The target time between blocks while this upgrade governs the chain, in seconds, or
    /// `None` when the node reports a consensus branch ID that this build does not know.
    pub target_spacing_seconds: Option<u64>,
}

impl Upgrade {
    /// Reads the upgrade that `branch_id` (hex, as `getblockchaininfo` keys it) identifies.
    fn from_rpc(branch_id: &str, upgrade: &RpcUpgrade) -> Self {
        let target_spacing_seconds = u32::from_str_radix(branch_id, 16)
            .ok()
            .and_then(|branch_id| NetworkUpgrade::try_from(branch_id).ok())
            .and_then(|upgrade| u64::try_from(upgrade.target_spacing().num_seconds()).ok());
        Upgrade {
            name: upgrade.name.clone(),
            target_spacing_seconds,
        }
    }
}

/// A network upgrade that activates above the current chain tip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingUpgrade {
    pub upgrade: Upgrade,
    pub activation_height: u32,
}

impl PendingUpgrade {
    /// Returns the number of blocks after `tip_height` until the upgrade activates.
    pub fn blocks_remaining(&self, tip_height: u32) -> u32 {
        self.activation_height.saturating_sub(tip_height)
    }
}

/// The upgrade that governs the chain tip, and the next one that is scheduled.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UpgradeSchedule {
    pub current: Option<Upgrade>,
    pub next: Option<PendingUpgrade>,
}

impl UpgradeSchedule {
    /// Returns the expected seconds from `tip_height` until the next upgrade activates, if blocks
    /// arrive at their target spacing.
    ///
    /// Each block counts at the target spacing of the upgrade that governs its own height: the
    /// blocks below the activation height at the current upgrade's spacing, and the activation
    /// block at the next upgrade's spacing.
    ///
    /// Returns `None` when there is no next upgrade, or when either upgrade's spacing is unknown.
    pub fn estimated_seconds_until_next(&self, tip_height: u32) -> Option<u64> {
        let next = self.next.as_ref()?;
        let current_spacing = self.current.as_ref()?.target_spacing_seconds?;
        let next_spacing = next.upgrade.target_spacing_seconds?;
        let blocks_before_activation = next.blocks_remaining(tip_height).checked_sub(1)?;
        Some(u64::from(blocks_before_activation) * current_spacing + next_spacing)
    }
}

/// Reads the upgrade schedule from a `getblockchaininfo` response.
///
/// The next upgrade is the one with the lowest activation height above the chain tip.
pub fn upgrade_schedule(info: &RpcBlockchainInfo) -> UpgradeSchedule {
    let current = info.consensus.as_ref().and_then(|consensus| {
        info.upgrades
            .get(&consensus.chaintip)
            .map(|upgrade| Upgrade::from_rpc(&consensus.chaintip, upgrade))
    });
    let next = info
        .upgrades
        .iter()
        .filter(|(_, upgrade)| upgrade.activationheight > info.blocks)
        .min_by_key(|(_, upgrade)| upgrade.activationheight)
        .map(|(branch_id, upgrade)| PendingUpgrade {
            upgrade: Upgrade::from_rpc(branch_id, upgrade),
            activation_height: upgrade.activationheight,
        });
    UpgradeSchedule { current, next }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NU6_3: &str = "37a5165b";
    const NU7: &str = "77190ad9";
    const NU8: &str = "42e13092";

    /// A Mainnet-like response whose tip is at `tip`, governed by the upgrade `chaintip`.
    fn info(tip: u32, chaintip: &str) -> RpcBlockchainInfo {
        serde_json::from_value(serde_json::json!({
            "blocks": tip,
            "bestblockhash": "00",
            "upgrades": {
                NU6_3: {"name": "NU6.3", "activationheight": 3428143, "status": "active"},
                NU8: {"name": "NU8", "activationheight": 3600000, "status": "pending"},
                NU7: {"name": "NU7", "activationheight": 3543405, "status": "pending"}
            },
            "consensus": {"chaintip": chaintip, "nextblock": chaintip}
        }))
        .expect("test vector is valid getblockchaininfo JSON")
    }

    #[test]
    fn next_upgrade_is_the_lowest_activation_above_the_tip() {
        let schedule = upgrade_schedule(&info(3_543_365, NU6_3));
        assert_eq!(
            schedule.current.map(|upgrade| upgrade.name).as_deref(),
            Some("NU6.3")
        );
        let next = schedule.next.expect("NU7 and NU8 are above the tip");
        assert_eq!(next.upgrade.name, "NU7");
        assert_eq!(next.blocks_remaining(3_543_365), 40);
    }

    #[test]
    fn blocks_before_nu7_count_at_75_seconds_and_its_activation_block_at_25() {
        let schedule = upgrade_schedule(&info(3_543_365, NU6_3));
        assert_eq!(
            schedule.estimated_seconds_until_next(3_543_365),
            Some(39 * 75 + 25)
        );
    }

    #[test]
    fn blocks_after_nu7_count_at_25_seconds() {
        let tip = 3_590_000;
        let schedule = upgrade_schedule(&info(tip, NU7));
        assert_eq!(
            schedule
                .next
                .as_ref()
                .map(|next| next.upgrade.name.as_str()),
            Some("NU8")
        );
        assert_eq!(
            schedule.estimated_seconds_until_next(tip),
            Some(10_000 * 25)
        );
    }

    #[test]
    fn unknown_branch_ids_give_no_estimate() {
        let mut info = info(3_590_000, NU7);
        let nu8 = info
            .upgrades
            .remove(NU8)
            .expect("the test vector lists NU8");
        info.upgrades.insert("aaaaaaaa".to_owned(), nu8);
        let schedule = upgrade_schedule(&info);
        assert_eq!(
            schedule
                .next
                .as_ref()
                .map(|next| next.upgrade.name.as_str()),
            Some("NU8")
        );
        assert_eq!(schedule.estimated_seconds_until_next(3_590_000), None);
    }

    #[test]
    fn activated_upgrades_are_not_pending() {
        let schedule = upgrade_schedule(&info(3_543_405, NU7));
        assert_eq!(
            schedule.next.map(|next| next.upgrade.name).as_deref(),
            Some("NU8")
        );
    }

    #[test]
    fn no_pending_upgrade_after_the_last_activation() {
        assert_eq!(upgrade_schedule(&info(4_000_000, NU8)).next, None);
    }

    #[test]
    fn missing_upgrade_fields_give_an_empty_schedule() {
        let info: RpcBlockchainInfo =
            serde_json::from_value(serde_json::json!({"blocks": 1, "bestblockhash": "00"}))
                .expect("required fields are present");
        assert_eq!(upgrade_schedule(&info), UpgradeSchedule::default());
    }
}
