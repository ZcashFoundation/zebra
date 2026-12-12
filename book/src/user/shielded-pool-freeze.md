# Shielded Pool Freezes

The draft ZIP [Emergency Freeze of Shielded Pools](https://github.com/zcash/zips/pull/1540) defines a soft fork held in reserve. From a pool's freeze height, no transaction, coinbase transactions included, can have a component in that pool:

| Pool       | Components                                                         |
| ---------- | ------------------------------------------------------------------ |
| `sapling`  | Sapling spends or outputs, or a V7 value pool entry for Sapling    |
| `orchard`  | Orchard actions, or a V7 value pool entry for Orchard              |
| `ironwood` | Ironwood actions, or a V7 value pool entry for Ironwood            |

A freeze stays in force through later network upgrades. No pool has a freeze height until a freeze announcement assigns one, so by default this changes nothing.

## Adopting a freeze

When a freeze announcement assigns a height, set it in the `[consensus]` section of the config, then restart Zebra:

```toml
[consensus.shielded_pool_freeze_heights]
# An example height. Use the height from the freeze announcement.
sapling = 4_000_000
```

Zebra releases after 8.0.0-rc.0 have this setting. Earlier releases refuse to start with it in their config.

The keys are `sapling`, `orchard`, and `ironwood`, and each one is optional. `ZEBRA_CONSENSUS__SHIELDED_POOL_FREEZE_HEIGHTS__SAPLING=4000000` sets a height from the environment. The heights apply to the configured network, including Regtest and custom testnets.

The Zebra release after the announcement builds the height in. A configured height equal to the built-in one is fine, so you can remove it after upgrading. Zebra refuses to start when a configured height:

- differs from the height built into the release;
- is a height that a later announcement replaced;
- is at or below the last checkpoint of the release, and the release doesn't build it in. Zebra doesn't check transactions in checkpointed blocks.

`getblockchaininfo` reports each frozen pool in `shieldedPoolFreezes`, with its height and whether it is `builtin` or `configured`. The field is omitted when no pool has a freeze height.

## What changes at the freeze height

- The mempool transaction verifier rejects a transaction with a component in a pool that is frozen at the next block's height.
- Zebra rejects a block with such a transaction when it commits the block to its state, after the block passed every other consensus rule. The block is never part of Zebra's chain, and Zebra doesn't build block templates on it.
- Zebra doesn't penalize the peer that sent the transaction or the block, because nodes that haven't adopted the freeze still accept it.
- The mempool drops its transactions when the chain tip reaches the block before a freeze height, so it doesn't keep transactions that were verified under the old rules.
- Block templates leave out mempool transactions in a frozen pool. Their coinbase transaction skips each `mining.miner_address` receiver in a frozen pool, and `getblocktemplate` returns an error when no receiver is left. Zebra logs a warning at startup when a freeze will leave the miner address without a receiver. See [Mining](mining.md#shielded-pool-freezes).

## Warnings

A freeze only works when most of the network applies it from the same height. Zebra logs a warning in two cases where this node and the rest of the network seem to disagree:

- **This node rejects blocks that the network builds on.** When a block is only rejected because of a freeze, Zebra keeps it, and the blocks that other nodes build on it, apart from its valid chains. It verifies those blocks like any other block, but they are never part of its best chain, and it doesn't serve them or report them over RPC. When that chain is at least 10 blocks ahead of this node's best chain, Zebra logs a warning, at most once every 10 minutes. This happens when the configured height is lower than the one that the network uses, or when the network didn't enforce the freeze. Check the freeze announcement and the configured heights. Zebra keeps such a chain up to 100 blocks above its best chain, and forgets it when it restarts.
- **The network seems to apply a freeze that this node doesn't.** On Mainnet, Zebra logs a warning at every 2,000 consecutive best chain blocks, above the last checkpoint of the release, without a transaction in any shielded pool that this node hasn't frozen. That is about 42 hours of blocks. If a freeze was announced, configure its height. Until then, this node's mempool and block templates can include transactions that the rest of the network rejects.

## Checking the stored chain

Zebra doesn't verify the blocks that it already has when it starts. So at startup, before it syncs, it checks the finalized blocks at and above each freeze height. It skips the blocks up to the highest checkpoint at or below its finalized tip, when it has that checkpoint's block. It records the heights and the finalized tip that it checked in a `shielded_pool_freeze_heights` file, next to the database `version` file, and later starts only check the blocks finalized since then. A new or lower freeze height is checked from the new height. A long check logs its progress.

Zebra doesn't restore a non-finalized block with a component in a frozen pool from its non-finalized state backup, or the blocks after it in its chain.

If a finalized block has a component in a frozen pool, this node followed a chain that the freeze rejects, and Zebra refuses to start. The error names the block and its height `H`. To resynchronize the node from below that block, either:

- delete the state cache directory, and let Zebra sync from the start; or
- copy the blocks below the block to a new state with `zebrad copy-state --max-source-height H-1 --target-config-path <new-config>`, then start Zebra with the new state.

If the network didn't enforce the freeze at that height, check the freeze announcement for a replacement height.
