# Writing an Indexer gRPC Client

This guide shows how to follow the chain over Zebra's indexer gRPC service: how
to download finalized blocks, how to move on to live blocks without a gap, and
what to do when a call or stream ends.

See [Running Zebra for Indexers](./indexers.md) to enable the service, and for
its limits and security boundaries. The messages are defined in
[`indexer.proto`](https://github.com/ZcashFoundation/zebra/blob/main/zebra-rpc/proto/indexer.proto).

A block is _finalized_ when Zebra can no longer reorganize it away. That is
normally when it is 1,000 blocks deep, or sooner if recent blocks are very large.

## Which method to use

| You want | Method |
| --- | --- |
| Finalized blocks, in height order | `GetBlockRange` |
| One block from the best chain, by hash or height | `GetBlock` |
| Blocks that aren't finalized yet, from every fork | `NonFinalizedStateChange` |
| Changes of the best chain tip | `ChainTipChange` |
| Mempool changes | `MempoolChange`, see [Recover a live mempool view](./indexers.md#recover-a-live-mempool-view) |

`GetBlockRange` is unstable, and can change in the next release.

### Hashes and heights

- `NonFinalizedStateChange` and `GetBlock` return a block's hash, but not its
  height. The height is in the block's coinbase transaction.
- `GetBlockRange` returns the height, but not the hash. Compute the hash from the
  block header.
- Hashes in messages are in display order, like in JSON-RPC. The previous block
  hash inside the block data is in the opposite byte order, so reverse one of them
  before you compare them.
- `GetBlock` takes a hash in display order, or a height as 4 big-endian bytes.

## Download finalized blocks

1. Call `GetBlockRange` from the height after your last stored block, or from 0 if
   you have none. If that block came from the live stream, first check that it is
   still on the best chain, as in step 3 of
   [Move on to live blocks](#move-on-to-live-blocks). The end can be above the
   finalized tip, but at most 2147483647. The range then stops at the finalized tip
   as it was when you made the call.
2. Store each block, and the height you have reached.
3. When the stream ends with `OK`, call again from the next height.
4. When a call fails with `NOT_FOUND`, your start is above the finalized tip. You
   have every finalized block.

The blocks in a range are contiguous, even if the stream ends early. So you can
resume from the height after the last block you received.

One range reads its blocks one after another, so parallel `GetBlock` calls can
download faster, especially on the same machine. You can also open several ranges.
Stay within the
[limits for each connection](./indexers.md#indexer-grpc-streams), and keep reading
every stream you open, because an unread one can stall the others.

## Move on to live blocks

Zebra keeps finalizing blocks while you download, so subscribe first and then
close the gap:

1. Subscribe to `NonFinalizedStateChange` without any chain tips. Zebra sends
   every block that isn't finalized yet, and then new blocks as they arrive. Keep
   reading them into a buffer during the next steps, in a separate task: if you
   stop reading for about a minute, Zebra can end the subscription. Expect about
   1,000 blocks, plus forks, of up to 2 MB each.
2. Look at the previous block hash of the first block. If you have that block,
   there is no gap, so go to step 4.
3. Otherwise, find your newest block that is still on the best chain: call
   `GetBlock` with the hash of your last stored block, and while it returns
   `NOT_FOUND`, go back to that block's parent. Remove the blocks above the one
   you find. If you have no blocks, or none is found, start from height 0. Then
   download the blocks up to the first streamed block with `GetBlockRange`. They are
   all finalized.
4. Add the buffered blocks in order, and skip the ones you already have. Before
   you add a block, check that you have its parent. If you don't, start again from
   step 1.
5. Keep adding blocks from the stream, with the same checks.

If the stream stays empty, Zebra has no blocks above its finalized tip, for
example during its initial sync. Keep downloading ranges until a block arrives.

### Follow the best chain

The stream contains blocks from every fork that Zebra tracks, so:

- **Connect blocks by their previous block hash, not by height.** Several blocks
  can have the same height.
- **Keep the blocks of every fork.** Zebra doesn't send a block again when its
  fork becomes the best chain.
- **Use the tip hash to choose a chain.** `ChainTipChange` sends the new tip when
  the best chain changes. It can skip tips when they change quickly, and can
  repeat the current one. At startup and after each reconnect, subscribe first,
  and then call JSON-RPC `getbestblockhash`.
- **Handle reorgs yourself.** When the new tip isn't a child of your tip, go back
  to the block they share, and then add the blocks up to the new tip. No message
  says that a block was removed.
- **The two streams aren't synchronized.** A tip can arrive before its block. If
  the block doesn't arrive soon, fetch it with `GetBlock`. `NOT_FOUND` means that
  the tip has already changed. During initial sync, tips are finalized blocks,
  which are never on the block stream.

### Reconnect

If you aren't sure which blocks you have, subscribe without any chain tips, and
follow the steps above.

To receive fewer blocks, subscribe with the hash of the newest block of each fork
you have, at most 100. Only send a hash if you also have every block below it,
because Zebra skips those blocks. It can still send a block you have, so always
check.

A quiet stream doesn't mean that you have every block. Until the first block
arrives, keep downloading ranges as in
[Download finalized blocks](#download-finalized-blocks).

Zebra doesn't replay blocks that were finalized while you were away. When the
first block arrives, continue from step 2 above.

## When a call or stream ends

Streams send every message that is already queued before they end with an error,
unless the connection itself is closed.

| Status | What it means | What to do |
| --- | --- | --- |
| `OK` | `GetBlockRange` sent every block in the range | Ask for the next range |
| `NOT_FOUND` | `GetBlockRange` starts above the finalized tip, or `GetBlock` found no such block on the best chain | Wait for new blocks, or check for a reorg |
| `DEADLINE_EXCEEDED` | You read a stream too slowly, or your own deadline passed | Read faster, or open fewer streams. Don't set a deadline on subscriptions. Resume a range from the next height, or subscribe again |
| `ABORTED` | `MempoolChange` skipped updates | Rebuild your mempool view |
| `RESOURCE_EXHAUSTED` | Too many streams are open | Close a stream, or wait and retry |
| `CANCELLED` | The response didn't start within 30 seconds | Wait and retry |
| `UNAVAILABLE` | Zebra can't answer right now, or is shutting down | Wait and retry |
| `INVALID_ARGUMENT`, `OUT_OF_RANGE` | The request is wrong or too large | Fix the request. Retrying won't help |
| `UNIMPLEMENTED` | This Zebra version doesn't have the method | Upgrade Zebra, or use `GetBlock` in place of `GetBlockRange` |
| `FAILED_PRECONDITION` | The block's body isn't stored | Stop, and tell the operator. Use another node for that height |
| `DATA_LOSS` | The stored block is missing or corrupt | Stop, and tell the operator |
| `INTERNAL` | Zebra failed | Retry a few times, then tell the operator |

Wait longer after each failed retry, and start again from a short wait once a call
succeeds.

### When the connection closes

Your client reports this as a transport error, and the status code depends on your
gRPC library. Every call and stream on the connection ends, and queued messages
are lost. Zebra closes a connection when:

- it is a new connection, and 32 are already open,
- the client doesn't finish the HTTP/2 handshake within 10 seconds,
- the client doesn't answer a keepalive ping within 60 seconds,
- the client takes no response data for 90 seconds while some is waiting, or
- Zebra shuts down.

Reconnect after a short wait, resume ranges from the next height, and subscribe
again. If it keeps happening, read faster, use fewer connections, or put large
downloads on their own connection.
