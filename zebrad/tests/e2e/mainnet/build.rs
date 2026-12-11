//! Tests that start from an empty disk, or from another chain disk, and save a new chain disk.

/// Builds the `checkpoint` disk.
pub mod checkpoint {
    use color_eyre::eyre::Result;
    use zebra_chain::parameters::Network::Mainnet;

    /// Sync to the mandatory checkpoint height and stop.
    #[test]
    #[ignore = "needs a chain disk"]
    fn sync_to_mandatory_checkpoint() -> Result<()> {
        let _init_guard = zebra_test::init();
        crate::common::sync::sync_to_mandatory_checkpoint(Mainnet)
    }
}

/// Builds the `tip` disk.
pub mod tip {
    use color_eyre::eyre::Result;
    use zebra_chain::parameters::Network::Mainnet;

    /// Sync from genesis to the chain tip.
    #[test]
    #[ignore = "needs a chain disk"]
    fn sync_full() -> Result<()> {
        crate::common::sync::sync_full(Mainnet)
    }
}

/// Builds the `tip_lwd` disk, starting from the `tip` disk with an empty lightwalletd cache.
#[cfg(feature = "lightwalletd-grpc-tests")]
pub mod lwd_cache {
    use color_eyre::eyre::Result;

    use crate::common::{
        lightwalletd::lwd_integration_test, test_type::TestType::FullSyncFromGenesis,
    };

    /// Make sure `lightwalletd` can fully sync from genesis using Zebra.
    ///
    /// Requires `lightwalletd` on PATH and live Mainnet peers.
    #[test]
    #[ignore = "needs a chain disk and lightwalletd"]
    fn lwd_sync_full() -> Result<()> {
        lwd_integration_test(FullSyncFromGenesis)
    }
}
