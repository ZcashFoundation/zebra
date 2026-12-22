# Closing the Sapling and Orchard Pools to Note Creation

The draft ZIP [Closing the Sapling and Orchard Pools to Note Creation](https://github.com/zcash/zips/pull/1582) defines a soft fork that is not scheduled. From a pool's note creation closure height, no transaction, coinbase transactions included, can create a note in that pool:

| Pool      | A transaction can't have                                                                                                                              |
| --------- | ----------------------------------------------------------------------------------------------------------------------------------------------------- |
| `sapling` | a Sapling output                                                                                                                                      |
| `orchard` | Orchard pool actions with the `enableOutputs` flag set, or with an anchor that isn't the final Orchard treestate of a block below the closure height |

Orchard pool actions still add a note commitment each, for a note with no value, so the Orchard tree keeps growing. The rule on anchors keeps later transactions from depending on that growth.

A closed pool can still be spent from, unlike a [frozen pool](shielded-pool-freeze.md). So each pool is in one of three states at a height:

| State                   | Config table, keyed by pool               | Spends from the pool | New notes in the pool |
| ----------------------- | ----------------------------------------- | -------------------- | --------------------- |
| Open                    | neither                                   | accepted             | accepted              |
| Closed to note creation | `consensus.note_creation_closure_heights` | accepted             | rejected              |
| Frozen                  | `consensus.shielded_pool_freeze_heights`  | rejected             | rejected              |

A pool can have both heights, for example closed to note creation from one height and frozen from a later one. The Ironwood pool has no closure height, because the draft ZIP doesn't close it, so it can only be frozen. No closure height is set by default, so this changes nothing until you set one.

## Adopting the closure

The draft ZIP closes both pools at one height. When a soft fork announcement assigns it, set it for both pools in the config, then restart Zebra:

```toml
[consensus.note_creation_closure_heights]
# An example height. Use the height from the announcement.
sapling = 4_000_000
orchard = 4_000_000
```

The keys are `sapling` and `orchard`, and each one is optional, so an announcement can also close one pool, or close them at different heights. `ZEBRA_CONSENSUS__NOTE_CREATION_CLOSURE_HEIGHTS__SAPLING=4000000` sets a height from the environment. The heights apply to the configured network, including Regtest and custom testnets. Zebra logs them at startup.

Zebra refuses to start when a configured height is below the NU8 activation height of the network, which the draft ZIP requires it to be at or above.

Set a height before the chain reaches it, and keep it set when you upgrade Zebra. Zebra applies a closure to the blocks and transactions that it verifies after the height is set. Unlike a [freeze](shielded-pool-freeze.md#checking-the-stored-chain), it doesn't check the blocks that it already stores, and a height can be at or below the last checkpoint of a release: Zebra then applies the closure to the blocks above the checkpoints.

## What changes at a closure height

- The block and mempool transaction verifiers reject a transaction that can create a note in a pool that is closed at its height. Zebra doesn't penalize the peer that sent it, because nodes that haven't adopted the closure still accept it.
- The state rejects a block or a mempool transaction whose Orchard anchor is the Orchard tree root of a block at or above the Orchard closure height, unless the tree hasn't changed since the block before that height.
- The mempool drops its transactions when the chain tip reaches the block before a closure height, so it doesn't keep transactions that were verified under the old rules.
- Block templates leave out mempool transactions that can create a note in a closed pool. Their coinbase transaction doesn't change: it has no Orchard pool actions from NU6.3, and no Sapling outputs from NU8.

## Not implemented

The draft ZIP also lets a later network upgrade stop adding note commitments to the Orchard tree. That change isn't a soft fork, and Zebra doesn't implement it.
