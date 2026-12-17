//! Signing post-quantum (PQ) transparent inputs in tests, with Bonsai keys.
//!
//! A PQ coin is locked to the format 0 commitment of a script, its body. A PQ input spends the
//! coin with an unlock script that pushes the arguments of the body, then the body itself.

use crate::{
    transaction::SigHasher,
    transparent::{self, PqFormat, PqScheme},
};

/// The opcode that checks one PQ signature and pushes whether it is valid.
const OP_CHECKPQSIG: u8 = 0xba;

/// A Bonsai key that owns PQ coins, for tests.
pub struct PqSigningKey(zpq_blake2_160::SigningKey);

impl std::fmt::Debug for PqSigningKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("PqSigningKey")
            .field(&hex::encode(self.public_key()))
            .finish()
    }
}

impl PqSigningKey {
    /// The length of a seed: a 40-byte secret, then a 20-byte public seed.
    pub const SEED_BYTES: usize = 3 * zpq_blake2_160::params::N;

    /// Returns the regular-mode key of `seed`.
    ///
    /// Splits the seed into the secret and the public seed like Common's
    /// `bonsai::SigningKey::from_seed`, so the same seed gives the same key in both.
    pub fn from_seed(seed: &[u8; Self::SEED_BYTES]) -> Self {
        let (secret, public_seed) = seed.split_at(2 * zpq_blake2_160::params::N);
        let mut secret = secret.try_into().expect("the seed starts with the secret");

        Self(zpq_blake2_160::SigningKey::from_seed(
            zpq_blake2_160::KeyMode::Regular,
            &mut secret,
            public_seed
                .try_into()
                .expect("the seed ends with the public seed"),
        ))
    }

    /// Returns the public key.
    pub fn public_key(&self) -> [u8; zpq_blake2_160::PUBLIC_KEY_BYTES] {
        self.0.public_key()
    }

    /// Returns the body that this key spends alone: `<public key> OP_CHECKPQSIG`.
    pub fn body(&self) -> Vec<u8> {
        let public_key = self.public_key();
        let mut body = vec![u8::try_from(public_key.len()).expect("a key fits in a direct push")];
        body.extend_from_slice(&public_key);
        body.push(OP_CHECKPQSIG);
        body
    }

    /// Returns the lock of the coins that this key spends alone: the Bonsai commitment to
    /// [`Self::body`].
    pub fn lock(&self) -> transparent::PqLock {
        transparent::PqLock {
            format: PqFormat::ZERO,
            scheme: PqScheme::BONSAI,
            commitment: transparent::pq_commitment(&self.body()),
        }
    }

    /// Returns the signature of `message`: the argument that a PQ script checks. It signs with
    /// the context `ZcashT`, and has no hash type byte ([ZIP 273]).
    ///
    /// [ZIP 273]: https://zips.z.cash/zip-0273#signed-message
    pub fn sign(&self, message: &[u8]) -> Vec<u8> {
        self.0
            .sign(message, zcash_transparent::bundle::pq::SIGNING_CONTEXT)
            .expect("the signing context is short")
            .to_vec()
    }

    /// Returns the signature of PQ input `index` of the transaction that `sighasher` hashes. It
    /// signs the input's signature hash, which is the same on every network.
    ///
    /// # Panics
    ///
    /// If the transaction is not V7, or has no PQ input `index`.
    pub fn sign_pq_input(&self, sighasher: &SigHasher, index: usize) -> Vec<u8> {
        let sighash = sighasher
            .v7_pq_input_sighash(index)
            .expect("the transaction is V7 and has this PQ input");

        self.sign(&sighash.0)
    }
}

/// Returns the unlock script of a PQ input that spends a coin locked to `body`: the shortest
/// push of each argument, in order, then of `body`.
pub fn pq_unlock_script(arguments: &[&[u8]], body: &[u8]) -> transparent::Script {
    let mut script = Vec::new();
    for item in arguments.iter().chain([&body]) {
        script.extend(minimal_push(item));
    }

    transparent::Script::new(&script)
}

/// Returns the shortest push of `data`, which a PQ unlock script must use.
pub fn minimal_push(data: &[u8]) -> Vec<u8> {
    const OP_0: u8 = 0x00;
    const OP_PUSHDATA1: u8 = 0x4c;
    const OP_PUSHDATA2: u8 = 0x4d;
    const OP_PUSHDATA4: u8 = 0x4e;
    const OP_1NEGATE: u8 = 0x4f;
    const OP_1: u8 = 0x51;

    let mut push = match data {
        [] => return vec![OP_0],
        [byte @ 1..=16] => return vec![OP_1 + byte - 1],
        [0x81] => return vec![OP_1NEGATE],
        _ => {
            let len = data.len();
            if let Ok(len @ 0..=0x4b) = u8::try_from(len) {
                vec![len]
            } else if let Ok(len) = u8::try_from(len) {
                vec![OP_PUSHDATA1, len]
            } else if let Ok(len) = u16::try_from(len) {
                [&[OP_PUSHDATA2][..], &len.to_le_bytes()].concat()
            } else {
                let len = u32::try_from(len).expect("test data is shorter than 4 GiB");
                [&[OP_PUSHDATA4][..], &len.to_le_bytes()].concat()
            }
        }
    };
    push.extend_from_slice(data);
    push
}
