//! Post-quantum (PQ) transparent inputs in transaction checks.

use chrono::{DateTime, Utc};

use zebra_chain::{
    block::Height,
    transaction::{LockTime, Transaction},
    transparent,
};

use crate::{error::TransactionError, transaction::check};

/// Returns a V7 transaction whose legacy input is final, so only its PQ input's sequence number,
/// `pq_sequence`, can turn its `lock_time` on.
fn locked_spend(pq_sequence: u32, lock_time: LockTime) -> Transaction {
    let outpoint = |byte| transparent::OutPoint {
        hash: zebra_chain::transaction::Hash([byte; 32]),
        index: 0,
    };

    Transaction::test_v7(
        vec![transparent::Input::PrevOut {
            outpoint: outpoint(1),
            unlock_script: transparent::Script::new(&[]),
            sequence: u32::MAX,
        }],
        vec![transparent::Output::new(
            1_000.try_into().expect("valid amount"),
            transparent::Script::new(&[0x51]),
        )],
        vec![transparent::PqInput {
            outpoint: outpoint(2),
            sequence: pq_sequence,
            unlock_script: transparent::Script::new(&[0x51]),
        }],
        Vec::new(),
        lock_time,
        Height(0),
    )
}

#[test]
fn a_pq_input_enforces_a_lock_height() {
    let _init_guard = zebra_test::init();

    let lock_height = Height(10);
    let locked = locked_spend(0, LockTime::Height(lock_height));
    assert_eq!(
        check::lock_time_has_passed(&locked, lock_height, None::<DateTime<Utc>>),
        Err(TransactionError::LockedUntilAfterBlockHeight(lock_height)),
    );
    check::lock_time_has_passed(
        &locked,
        lock_height.next().expect("valid height"),
        None::<DateTime<Utc>>,
    )
    .expect("the lock height has passed");

    // Every input is final, so the lock time does not apply.
    let unlocked = locked_spend(u32::MAX, LockTime::Height(lock_height));
    check::lock_time_has_passed(&unlocked, lock_height, None::<DateTime<Utc>>)
        .expect("final sequence numbers disable the lock time");
}

#[test]
fn a_pq_input_enforces_a_lock_time() {
    let _init_guard = zebra_test::init();

    let unlock_time =
        DateTime::from_timestamp(LockTime::MIN_TIMESTAMP + 1_000, 0).expect("valid timestamp");
    let block_height = Height(10);

    let locked = locked_spend(0, LockTime::Time(unlock_time));
    assert_eq!(
        check::lock_time_has_passed(&locked, block_height, unlock_time),
        Err(TransactionError::LockedUntilAfterBlockTime(unlock_time)),
    );
    check::lock_time_has_passed(
        &locked,
        block_height,
        unlock_time + chrono::Duration::seconds(1),
    )
    .expect("the lock time has passed");

    // Every input is final, so the lock time does not apply.
    let unlocked = locked_spend(u32::MAX, LockTime::Time(unlock_time));
    check::lock_time_has_passed(&unlocked, block_height, unlock_time)
        .expect("final sequence numbers disable the lock time");
}
