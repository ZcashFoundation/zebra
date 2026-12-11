//! Tests that start from an empty disk and save a new chain disk.

/// Builds the `checkpoint` disk.
pub mod checkpoint {
    use color_eyre::eyre::Result;
    use zebra_chain::parameters::Network;

    /// Sync to the mandatory checkpoint height and stop.
    #[test]
    #[ignore = "needs a chain disk"]
    fn sync_to_mandatory_checkpoint() -> Result<()> {
        let _init_guard = zebra_test::init();
        crate::common::sync::sync_to_mandatory_checkpoint(Network::new_default_testnet())
    }
}

/// Builds the `tip` disk.
pub mod tip {
    use color_eyre::eyre::Result;
    use zebra_chain::parameters::Network;

    /// Sync from genesis to the chain tip.
    #[test]
    #[ignore = "needs a chain disk"]
    fn sync_full() -> Result<()> {
        crate::common::sync::sync_full(Network::new_default_testnet())
    }
}
