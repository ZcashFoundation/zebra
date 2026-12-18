---
status: proposed
date: 2026-12-18
---

# Answer discovery requests without claiming block service

## Context and Problem Statement

Zebra can ask a peer with no advertised services for block hashes or headers when full nodes are busy or unavailable. A silent crawler ties up the request until it times out. Dropping the connection would also interrupt the crawler's peer discovery.

An empty `inv` can answer a mempool request. Treating it as a block response could tell the syncer that a crawler had checked its chain tip. Empty `headers` replies also have a compatibility cost. Zakura 1.10.2 counts them as stalls and disconnects the peer after three consecutive stalls.

## Decision Outcome

The crawler asks peers to skip transaction announcements and returns empty address and mempool lists. For each nonempty `getdata` request, it sends the entire inventory back in one `notfound` message. Both messages use the same inventory encoding, so the request size also bounds the reply. Full nodes keep their existing limits on block and transaction processing.

For `getblocks` and `getheaders`, the crawler sends a `reject` naming the requested command, with code `Other` (`0x50`) and no object hash.

Zebra recognizes this refusal only when the command matches an outstanding request to a peer that advertised no services. The reason text is for humans. The request returns an error so the syncer can retry. The refusal neither increments nor clears the peer's stall count.

## Expected Consequences

Both sides can reuse the connection. Full nodes keep their existing behavior at the chain tip. Peers that ignore `reject` can still time out on either request.
