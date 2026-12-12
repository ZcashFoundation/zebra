//! Unit tests for the mempool transaction gossip task.

use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::sync::{broadcast, Notify};
use tower::service_fn;

use zebra_chain::transaction::{self, UnminedTxId};
use zebra_network as zn;
use zebra_node_services::mempool::MempoolChange;

use super::{gossip_mempool_transaction_id, CHANNEL_CAPACITY};
use crate::components::sync::PEER_GOSSIP_DELAY;

fn legacy_txid(tag: u16) -> UnminedTxId {
    let mut bytes = [0u8; 32];
    bytes[..2].copy_from_slice(&tag.to_le_bytes());
    UnminedTxId::Legacy(transaction::Hash(bytes))
}

/// Flooding more than `CHANNEL_CAPACITY` `MempoolChange::invalidated` and `MempoolChange::mined`
/// notifications during `PEER_GOSSIP_DELAY` must not lag the gossip receiver or drop pending
/// `MempoolChange::added` advertisements, and must suppress advertisements for transactions that
/// were evicted or mined before the broadcast timer fires.
#[tokio::test(start_paused = true)]
async fn invalidation_flood_during_gossip_delay_preserves_pending_additions() {
    let _init_guard = zebra_test::init();

    let (sender, receiver) = broadcast::channel(CHANNEL_CAPACITY);
    let advertised: Arc<Mutex<Vec<HashSet<UnminedTxId>>>> = Arc::new(Mutex::new(Vec::new()));
    let advertised_notify = Arc::new(Notify::new());

    let advertised_for_svc = advertised.clone();
    let notify_for_svc = advertised_notify.clone();
    let network = service_fn(move |req: zn::Request| {
        let advertised = advertised_for_svc.clone();
        let notify = notify_for_svc.clone();
        async move {
            match req {
                zn::Request::AdvertiseTransactionIds(tx_ids, None) => {
                    advertised.lock().unwrap().push(tx_ids);
                    notify.notify_one();
                    Ok(zn::Response::Nil)
                }
                other => panic!("unexpected network request from gossip task: {other:?}"),
            }
        }
    });

    let mut gossip_handle = tokio::spawn(gossip_mempool_transaction_id(receiver, network));

    // 1. Trigger an initial broadcast so the gossip task enters its `PEER_GOSSIP_DELAY` cooldown.
    let initial_tx = legacy_txid(1);
    sender
        .send(MempoolChange::added(HashSet::from([initial_tx])))
        .expect("gossip task is subscribed");

    tokio::time::timeout(Duration::from_secs(1), advertised_notify.notified())
        .await
        .expect("initial Added event is broadcast immediately");
    assert_eq!(
        *advertised.lock().unwrap(),
        vec![HashSet::from([initial_tx])]
    );

    // 2. While `gossip_mempool_transaction_id` is inside `PEER_GOSSIP_DELAY` (10ms under
    //    `#[cfg(test)]`, 7s in production), yield without advancing past `PEER_GOSSIP_DELAY` and
    //    enqueue:
    //    - `surviving_tx` (must still be advertised once the delay expires),
    //    - `evicted_before_send` (added then invalidated during the delay; must NOT be advertised),
    //    - `mined_before_send` (added then mined during the delay; must NOT be advertised),
    //    followed by `4 * CHANNEL_CAPACITY` invalidation bursts across `.await` yields.
    tokio::task::yield_now().await;

    let surviving_tx = legacy_txid(2);
    let evicted_before_send = legacy_txid(3);
    let mined_before_send = legacy_txid(4);
    sender
        .send(MempoolChange::added(HashSet::from([
            surviving_tx,
            evicted_before_send,
            mined_before_send,
        ])))
        .expect("gossip task is subscribed");

    let flood_events = CHANNEL_CAPACITY * 4;
    for i in 0..flood_events {
        let victim = legacy_txid(1_000 + u16::try_from(i).expect("fits in u16"));
        sender
            .send(MempoolChange::invalidated(HashSet::from([victim])))
            .expect("gossip task is subscribed");
        // Yield periodically (without advancing paused time) so the gossip task's `select!`
        // drains the ring buffer while `PEER_GOSSIP_DELAY` is still pending.
        if i % (CHANNEL_CAPACITY / 2) == 0 {
            tokio::task::yield_now().await;
        }
    }

    sender
        .send(MempoolChange::invalidated(HashSet::from([
            evicted_before_send,
        ])))
        .expect("gossip task is subscribed");
    sender
        .send(MempoolChange::mined(HashSet::from([mined_before_send])))
        .expect("gossip task is subscribed");
    tokio::task::yield_now().await;

    // Still inside `PEER_GOSSIP_DELAY`: no second broadcast yet.
    assert_eq!(advertised.lock().unwrap().len(), 1);

    // 3. Advance past `PEER_GOSSIP_DELAY` and confirm `surviving_tx` is advertised while the
    //    evicted and mined transactions were pruned before broadcast.
    tokio::time::advance(PEER_GOSSIP_DELAY).await;
    tokio::time::timeout(Duration::from_secs(1), advertised_notify.notified())
        .await
        .expect("pending Added transaction must be broadcast after PEER_GOSSIP_DELAY");

    assert_eq!(
        *advertised.lock().unwrap(),
        vec![HashSet::from([initial_tx]), HashSet::from([surviving_tx]),],
    );

    // 4. If every added transaction during `PEER_GOSSIP_DELAY` is invalidated before the delay
    //    finishes, no empty `AdvertiseTransactionIds` message is sent, and the next addition after
    //    the cooldown broadcasts immediately.
    let transient_tx = legacy_txid(5);
    sender
        .send(MempoolChange::added(HashSet::from([transient_tx])))
        .expect("gossip task is subscribed");
    tokio::task::yield_now().await;
    sender
        .send(MempoolChange::invalidated(HashSet::from([transient_tx])))
        .expect("gossip task is subscribed");
    tokio::time::advance(PEER_GOSSIP_DELAY + Duration::from_millis(50)).await;
    tokio::task::yield_now().await;
    assert_eq!(
        advertised.lock().unwrap().len(),
        2,
        "must not emit an empty AdvertiseTransactionIds broadcast",
    );

    let post_cooldown_tx = legacy_txid(6);
    sender
        .send(MempoolChange::added(HashSet::from([post_cooldown_tx])))
        .expect("gossip task is subscribed");
    tokio::time::timeout(Duration::from_secs(1), advertised_notify.notified())
        .await
        .expect("addition after empty cooldown broadcasts immediately");
    assert_eq!(advertised.lock().unwrap().len(), 3);
    assert_eq!(
        advertised.lock().unwrap()[2],
        HashSet::from([post_cooldown_tx]),
    );

    // Dropping the sender closes the channel and terminates the gossip task cleanly.
    drop(sender);
    let close_res = tokio::time::timeout(Duration::from_secs(1), &mut gossip_handle)
        .await
        .expect("gossip task exits on channel close")
        .expect("gossip task must not panic");
    assert!(close_res.is_err(), "closed broadcast channel returns Err");
}
