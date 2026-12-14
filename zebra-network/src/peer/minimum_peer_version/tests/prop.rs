use proptest::prelude::*;

use zebra_chain::{block, parameters::Network};

use crate::{peer::MinimumPeerVersion, protocol::external::types::Version};

proptest! {
    /// Test if the calculated minimum peer version is correct.
    #[test]
    fn minimum_peer_version_is_correct(
        network in any::<Network>(),
        block_height in any::<Option<block::Height>>(),
    ) {
        let (mut minimum_peer_version, best_tip) =
            MinimumPeerVersion::with_mock_chain_tip(&network);

        best_tip.send_best_tip_height(block_height);

        let expected_minimum_version = Version::min_remote_for_height(&network, block_height);

        prop_assert_eq!(minimum_peer_version.current(), expected_minimum_version);
    }

    /// Test if the calculated minimum peer version changes with the tip height.
    #[test]
    fn minimum_peer_version_is_updated_with_chain_tip(
        network in any::<Network>(),
        block_heights in any::<Vec<Option<block::Height>>>(),
    ) {
        let (mut minimum_peer_version, best_tip) =
            MinimumPeerVersion::with_mock_chain_tip(&network);

        for block_height in block_heights {
            best_tip.send_best_tip_height(block_height);

            let expected_minimum_version = Version::min_remote_for_height(&network, block_height);

            prop_assert_eq!(minimum_peer_version.current(), expected_minimum_version);
            prop_assert!(minimum_peer_version.next_block() >= expected_minimum_version);
        }
    }

}

#[test]
fn next_block_and_for_transaction_advance_one_block_before_nu8() {
    use zebra_chain::{parameters::NetworkUpgrade, transaction::Transaction};

    let testnet = Network::new_default_testnet();
    let nu8_activation = NetworkUpgrade::Nu8
        .activation_height(&testnet)
        .expect("public Testnet schedules NU8");
    let before_nu8 = nu8_activation
        .previous()
        .expect("NU8 activation is above genesis");
    let two_before_nu8 = before_nu8
        .previous()
        .expect("NU8 activation is at least two blocks above genesis");

    let (mut minimum, best_tip) = MinimumPeerVersion::with_mock_chain_tip(&testnet);
    let v7_tx = Transaction::smallest_v7_coinbase(&testnet, nu8_activation)
        .expect("smallest V7 coinbase is valid");

    best_tip.send_best_tip_height(Some(two_before_nu8));
    assert_eq!(minimum.current(), Version(170_180));
    assert_eq!(minimum.next_block(), Version(170_180));
    assert_eq!(minimum.for_transaction(&v7_tx), Version(170_200));

    best_tip.send_best_tip_height(Some(before_nu8));
    assert_eq!(minimum.current(), Version(170_180));
    assert_eq!(minimum.next_block(), Version(170_200));
    assert_eq!(minimum.for_transaction(&v7_tx), Version(170_200));

    best_tip.send_best_tip_height(Some(nu8_activation));
    assert_eq!(minimum.current(), Version(170_200));
    assert_eq!(minimum.next_block(), Version(170_200));
}
