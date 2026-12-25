# Indexing block ranges with the indexer gRPC service

The indexer gRPC service streams finalized block ranges. A consumer that
wants a fixed window of 4,096 consecutive blocks can build it from
consecutive stream responses without polling the JSON-RPC surface.

Two properties matter for consumers that derive deterministic artifacts:

- ranges arrive in ascending height order, and a gap is reported as an
  error rather than skipped;
- a range that is reorged out is re-sent after the replay point, so a
  consumer can discard and rebuild instead of patching.

Consumers should treat the node as part of their trust boundary. Header
hashes are not verified by the stream.
