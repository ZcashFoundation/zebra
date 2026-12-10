//! Tests for the finalized block metrics.

use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

use metrics::{Counter, Gauge, Histogram, Key, KeyName, Metadata, Recorder, SharedString, Unit};

use zebra_chain::{
    block::{genesis::regtest_genesis_block, Block, Height},
    parameters::NetworkUpgrade,
    transaction::{self, LockTime, Transaction},
    transparent,
    value_balance::ValueBalance,
};

use super::{block_precommit_metrics, value_pool_metrics};

/// The finalized FD-LDF gauge reports the lockbox balance in zatoshis.
#[test]
fn finalized_fdldf_gauge_reports_lockbox_balance() {
    let _test_guard = zebra_test::init();

    let mut pools = ValueBalance::zero();

    pools.set_fdldf_amount(7.try_into().unwrap());

    let recorder = SingleMetricRecorder {
        name: "state.finalized.value_pool.fdldf",
        ..Default::default()
    };

    metrics::with_local_recorder(&recorder, || value_pool_metrics(&pools));

    assert_eq!(f64::from_bits(recorder.value.load(Ordering::Relaxed)), 7.0);
}

/// Finalized chain supply includes both lockboxes and excludes the NSM reserve.
#[test]
fn finalized_supply_includes_fdldf() {
    let _test_guard = zebra_test::init();

    let mut pools = ValueBalance::zero();

    pools.set_deferred_amount(11.try_into().unwrap());
    pools.set_fdldf_amount(7.try_into().unwrap());
    pools.set_nsm_amount(5.try_into().unwrap());

    let recorder = SingleMetricRecorder {
        name: "state.finalized.chain_supply.total",
        ..Default::default()
    };

    metrics::with_local_recorder(&recorder, || value_pool_metrics(&pools));

    assert_eq!(f64::from_bits(recorder.value.load(Ordering::Relaxed)), 18.0);
}

/// Records the counter or gauge with the selected name.
#[derive(Default)]
struct SingleMetricRecorder {
    name: &'static str,
    value: Arc<AtomicU64>,
}

impl Recorder for SingleMetricRecorder {
    fn describe_counter(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}

    fn describe_gauge(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}

    fn describe_histogram(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}

    fn register_counter(&self, key: &Key, _: &Metadata<'_>) -> Counter {
        if key.name() == self.name {
            Counter::from_arc(self.value.clone())
        } else {
            Counter::noop()
        }
    }

    fn register_gauge(&self, key: &Key, _: &Metadata<'_>) -> Gauge {
        if key.name() == self.name {
            Gauge::from_arc(self.value.clone())
        } else {
            Gauge::noop()
        }
    }

    fn register_histogram(&self, _: &Key, _: &Metadata<'_>) -> Histogram {
        Histogram::noop()
    }
}

/// Returns a V5 transaction that spends `count` previous outputs.
fn v5_spend(count: u8) -> Arc<Transaction> {
    let inputs = (0..count)
        .map(|index| transparent::Input::PrevOut {
            outpoint: transparent::OutPoint::from_usize(transaction::Hash([index; 32]), 0),
            unlock_script: transparent::Script::new(&[]),
            sequence: u32::MAX,
        })
        .collect();

    Arc::new(Transaction::test_v5(
        NetworkUpgrade::Nu5,
        inputs,
        Vec::new(),
        LockTime::unlocked(),
        Height(0),
    ))
}

/// Returns a V5 coinbase transaction, whose only input states its height.
fn v5_coinbase(height: Height) -> Arc<Transaction> {
    Arc::new(Transaction::test_v5(
        NetworkUpgrade::Nu5,
        vec![transparent::Input::Coinbase {
            height,
            data: vec![0],
            sequence: u32::MAX,
        }],
        Vec::new(),
        LockTime::unlocked(),
        height,
    ))
}

/// Returns a V7 coinbase transaction ([ZIP 248]), which has no input.
///
/// [ZIP 248]: https://zips.z.cash/zip-0248
fn v7_coinbase(height: Height) -> Arc<Transaction> {
    use zebra_chain::parameters::{test_networks, testnet::ConfiguredActivationHeights};

    let network = test_networks::with_activations(ConfiguredActivationHeights {
        nu8: Some(height.0),
        ..Default::default()
    });
    let coinbase = Transaction::smallest_v7_coinbase(&network, height)
        .expect("the smallest coinbase is valid");
    assert!(coinbase.is_coinbase());
    assert!(coinbase.inputs().is_empty());

    Arc::new(coinbase)
}

/// The count of spent transparent outputs leaves out the input of a coinbase transaction before
/// V7. A V7 coinbase transaction has no input to leave out, so a block that spends nothing
/// counts as zero.
#[test]
fn transparent_prevouts_leave_out_the_coinbase_input() {
    let _init_guard = zebra_test::init();
    let height = Height(10);

    for (name, transactions, expected) in [
        ("a V5 coinbase", vec![v5_coinbase(height)], 0),
        (
            "a V5 coinbase and two spent outputs",
            vec![v5_coinbase(height), v5_spend(2)],
            2,
        ),
        ("a V7 coinbase", vec![v7_coinbase(height)], 0),
        (
            "a V7 coinbase and two spent outputs",
            vec![v7_coinbase(height), v5_spend(2)],
            2,
        ),
    ] {
        let block = Block {
            header: regtest_genesis_block().header.clone(),
            transactions,
        };
        let recorder = SingleMetricRecorder {
            name: "state.finalized.cumulative.transparent_prevouts",
            ..Default::default()
        };

        metrics::with_local_recorder(&recorder, || {
            block_precommit_metrics(&block, block.hash(), height)
        });

        assert_eq!(recorder.value.load(Ordering::Relaxed), expected, "{name}");
    }
}
