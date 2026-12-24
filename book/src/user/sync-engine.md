# Choosing the Block Syncer

The block syncer downloads the blocks that a node doesn't have, after it starts and whenever it falls
behind. Zebra has two of them. Zebra reads the setting when it starts, and only runs the one that it
names:

```toml
[sync]
engine = "chain_sync"
```

| `sync.engine` | What it does |
| --- | --- |
| `chain_sync` (default) | Asks its peers for lists of block hashes, and downloads those blocks. The blocks are checked when they arrive. |
| `headers_first` | Downloads the block headers first, checks their proof of work, and stores them. Then it downloads only the blocks of those headers. |

> **`headers_first` is new.** If a node that uses it stops syncing, go back to `chain_sync`, and tell us
> about it.

Both syncers use the same state, so you can change the setting and restart Zebra at any time.

## With `headers_first`

- `sync.download_concurrency_limit` is the most block downloads at once. Downloads of the blocks that
  the node needs next don't count. A download can be for up to 16 blocks.
- `sync.checkpoint_verify_concurrency_limit` and `sync.full_verify_concurrency_limit` aren't used by
  this syncer. Up to the last checkpoint it keeps up to 512 MiB of downloaded blocks in memory, and has
  up to 1,024 blocks or 64 MiB of them verified at once. Above it, the limits are 128 MiB and one
  block.
- The headers that are ahead of the blocks are stored in the state database. They take about 1.5 kB
  each, and are deleted when their blocks are committed. On Mainnet they take up to about 5.5 GB during
  a sync from the genesis block.
- The node is close to the tip when it has at most 20 verified headers without a block, and no peer has
  new headers. Then the mempool starts, for example. This ends when there are more than 40.

These [metrics](metrics.md) show its progress:

| Metric | Meaning |
| --- | --- |
| `sync.headers.tip.height` | The height of the last verified header |
| `zcash.chain.verified.block.height` | The height of the last committed block |
| `sync.waiting_for_peers.seconds` | The time since the last commit, while the next block has to come from a peer |
| `sync.waiting_for_verifier.seconds` | The time since the last commit, while the next block is being verified or committed |
| `sync.restart.count` | How often the syncer started again because nothing progressed for 8 minutes |

If no block is committed for 10 minutes, the syncer logs an error, with what it is waiting for. If that
goes on, restart Zebra, or go back to `chain_sync`.
