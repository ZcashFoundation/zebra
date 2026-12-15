use std::time::Duration;

use color_eyre::eyre::Result;

use zebra_chain::{
    block::Height,
    chain_tip::mock::MockChainTip,
    parameters::{
        testnet::{ConfiguredActivationHeights, Parameters},
        Network,
        Network::*,
        NetworkUpgrade,
    },
};
use zebra_test::{args, prelude::*};
use zebrad::components::sync::end_of_support::{self, EOS_HEIGHT, EOS_WARN_DAYS};

use crate::common::{
    config::{default_test_config, testdir},
    launch::ZebradTestDirExt,
};

/// Check that the end of support code is called at least once.
#[test]
fn end_of_support_is_checked_at_start() -> Result<()> {
    let _init_guard = zebra_test::init();
    let testdir = testdir()?.with_config(&mut default_test_config(&Mainnet))?;
    let mut child = testdir
        .spawn_child(args!["start"])?
        .with_timeout(Duration::from_secs(30))?;

    child.expect_stdout_line_matches("Starting zebrad")?;
    child.expect_stdout_line_matches("Starting end of support task")?;

    child.kill(false)?;

    let output = child.wait_with_output()?;
    let output = output.assert_failure()?;

    // Make sure the command was killed
    output.assert_was_killed()?;

    Ok(())
}

/// Test that the `end_of_support` function is working as expected.
#[test]
#[should_panic(expected = "Zebra refuses to run after block")]
fn end_of_support_panic() {
    // We are in panic
    let panic = (EOS_HEIGHT + 1).expect("the end of support height is far below Height::MAX");

    end_of_support::check(panic, &Network::Mainnet);
}

/// Test that the `end_of_support` function is working as expected.
#[test]
#[tracing_test::traced_test]
fn end_of_support_function() {
    let warn_height = end_of_support::warn_height(&Network::Mainnet);

    // The last block before the warn range opens
    end_of_support::check(warn_height, &Network::Mainnet);
    assert!(logs_contain(
        "Checking if Zebra release is inside support range ..."
    ));
    assert!(logs_contain("Zebra release is supported"));
    assert!(!logs_contain(
        "Your Zebra release is too old and it will stop running"
    ));

    // The first block in the warn range
    let warn = (warn_height + 1).expect("the warn height is far below Height::MAX");

    end_of_support::check(warn, &Network::Mainnet);
    assert!(logs_contain(
        "Your Zebra release is too old and it will stop running after block"
    ));

    // Panic is tested in `end_of_support_panic`
}

/// Test that the end of support height is reported on Mainnet and not on test networks.
#[test]
fn end_of_support_height_per_network() {
    // The reported height is the last supported height: `check()` runs at it without panicking
    // and halts one block after it (covered by `end_of_support_panic`).
    assert_eq!(
        end_of_support::end_of_support_height(&Network::Mainnet),
        Some(EOS_HEIGHT)
    );
    end_of_support::check(EOS_HEIGHT, &Network::Mainnet);

    // End of support is not enforced on test networks, so no height is reported.
    assert_eq!(
        end_of_support::end_of_support_height(&Network::new_default_testnet()),
        None
    );
}

/// The warn height is the first block more than `EOS_WARN_DAYS` days of target block time before
/// the end of support height.
#[test]
fn end_of_support_warn_height_counts_whole_days() {
    let warn_height = end_of_support::warn_height(&Mainnet);
    let window = chrono::Duration::days(EOS_WARN_DAYS.into());

    // Sum each block's target spacing, so this holds whatever the upgrade heights are.
    assert!(NetworkUpgrade::duration_between_heights(&Mainnet, warn_height, EOS_HEIGHT) >= window);
    let next_height = (warn_height + 1).expect("far below Height::MAX");
    assert!(NetworkUpgrade::duration_between_heights(&Mainnet, next_height, EOS_HEIGHT) < window);

    // Every block in the warning window takes 25 seconds on Mainnet after NU7.
    if NetworkUpgrade::Nu7
        .activation_height(&Mainnet)
        .is_some_and(|nu7| nu7 <= warn_height)
    {
        assert_eq!(warn_height, Height(EOS_HEIGHT.0 - EOS_WARN_DAYS * 3456));
    }
}

/// With an upgrade that changes the target spacing inside the warning window, the warn height
/// follows the spacing in force at each height.
#[test]
fn end_of_support_warn_height_follows_nu7_target_spacing() {
    // NU7 activates inside the warning window, after whole days of 75-second blocks.
    let nu7_days = EOS_WARN_DAYS / 2;
    let nu7 = EOS_HEIGHT.0 - (EOS_WARN_DAYS - nu7_days) * 3456;
    let network = Parameters::build()
        .with_slow_start_interval(Height::MIN)
        .with_activation_heights(ConfiguredActivationHeights {
            blossom: Some(EOS_HEIGHT.0 / 2),
            nu7: Some(nu7),
            ..Default::default()
        })
        .expect("activation heights are valid")
        .with_funding_streams(Vec::new())
        .to_network()
        .expect("configured Testnet parameters are valid");

    let warn_height = end_of_support::warn_height(&network);
    let window = chrono::Duration::days(EOS_WARN_DAYS.into());

    assert!(warn_height < Height(nu7));
    assert!(NetworkUpgrade::duration_between_heights(&network, warn_height, EOS_HEIGHT) >= window);
    let next_height = (warn_height + 1).expect("far below Height::MAX");
    assert!(NetworkUpgrade::duration_between_heights(&network, next_height, EOS_HEIGHT) < window);
}

/// Test that we are never in end of support warning or panic.
#[test]
#[tracing_test::traced_test]
fn end_of_support_date() {
    // Get the list of checkpoints.
    let list = Network::Mainnet.checkpoint_list();

    // Get the last one we have and use it as tip.
    let higher_checkpoint = list.max_height();

    end_of_support::check(higher_checkpoint, &Network::Mainnet);
    assert!(logs_contain(
        "Checking if Zebra release is inside support range ..."
    ));
    assert!(!logs_contain(
        "Your Zebra release is too old and it will stop running in"
    ));
}

/// Check that the end of support task is working.
/// The mocked chain tip needs no I/O, so paused time preserves the full observation window.
#[tokio::test(start_paused = true)]
#[tracing_test::traced_test]
async fn end_of_support_task() -> Result<()> {
    let (latest_chain_tip, latest_chain_tip_sender) = MockChainTip::new();
    latest_chain_tip_sender.send_best_tip_height(Height(10));

    let eos_future = end_of_support::start(Network::Mainnet, latest_chain_tip);

    tokio::time::timeout(Duration::from_secs(15), eos_future)
        .await
        .expect_err(
            "end of support task unexpectedly exited: it should keep running until Zebra exits",
        );

    assert!(logs_contain(
        "Checking if Zebra release is inside support range ..."
    ));

    assert!(logs_contain("Zebra release is supported"));

    Ok(())
}
