# Zebra zk-SNARK Parameters

The privacy features provided by Zcash are backed by different [zk-snarks proving systems](https://z.cash/technology/zksnarks/) which are basically cryptographic primitives that allow a prover to convince a verifier that a statement is true by revealing no more information than the proof itself.

One of these proving systems is [Groth16](https://eprint.iacr.org/2016/260.pdf) and it is the one used by the Zcash transactions version 4 and greater. More specifically, in the sapling spend/output descriptions circuits and in the sprout joinsplits descriptions circuit.

<https://zips.z.cash/protocol/protocol.pdf#groth>

The Groth16 proving system requires a trusted setup, this is a set of predefined parameters that every node should possess to verify the proofs that will show up in the blockchain.

The verifying keys from these parameters are built into the `zebrad` binary. They are predefined keys that will allow verification of the circuits. They were initially obtained by [this process](https://eprint.iacr.org/2017/1050.pdf).

3 parameters are needed, one for each circuit, this is part of the Zcash consensus protocol:

<https://zips.z.cash/protocol/protocol.pdf#grothparameters>

Zebra uses the [bellman crate groth16 implementation](https://crates.io/crates/groth16) for all groth16 types.

Each time a transaction has any sprout joinsplit, sapling spend or sapling output these verifying keys will be used for the verification process. Zebra verifies in parallel and by batches, these keys are used on each verification done.

Creating Sapling proofs needs the full Sapling proving parameters (about 50 MB). Zebra only creates them for a coinbase paid to a Sapling address, so the parameters are only included in builds with the `sapling-coinbase` feature.
