//! Fuzz oracle for ZIP 273 / ZIP 274 post-quantum transparent spend
//! verification (`zebra_script::CachedFfiTransaction::is_valid_pq`,
//! `zebra_script::authenticate_pq_input`, and
//! `zebra_consensus::transaction::check::mempool_standard_pq_inputs`).
//!
//! Operates in three complementary modes:
//! 1. **Untrusted raw PQ unlock-script & lock fuzzing** (mode 0): builds a V7 transaction
//!    spending a PQ coin with fuzzer-driven unlock scripts, lock formats (all 256 values),
//!    schemes, sequences, and commitment modes (both whole-script mismatch and extracted-body
//!    commitment). Asserts agreement across `authenticate_pq_input`,
//!    `mempool_standard_pq_inputs`, `CachedFfiTransaction::is_valid_pq`, and
//!    `pq_context_digest` domain separation.
//! 2. **Committed-body multi-argument script fuzzing** (mode 1): constructs a properly framed
//!    `<arg_0> ... <arg_k> <body>` PQ unlock script (0–3 arguments with 16-bit lossless length
//!    selectors covering empty bodies, 520/521-byte boundaries, and 7,812-byte Bonsai
//!    signatures, plus fuzzed `sequence` for `OP_CHECKLOCKTIMEVERIFY`), asserting cross-layer
//!    agreement between authentication, mempool standardness, and script evaluation.
//! 3. **Anti-forgery tamper-rejection oracle** (modes 2–3): starts from a cached, genuinely
//!    Bonsai-signed V7 PQ transaction and applies fuzzer-directed nonzero XOR mutations to one
//!    committed field, asserting that every mutation fails `is_valid_pq(0)`.

use std::sync::{Arc, OnceLock};

use zebra_chain::amount::Amount;
use zebra_chain::block::Height;
use zebra_chain::parameters::NetworkUpgrade;
use zebra_chain::transaction::test_signing_pq::pq_unlock_script;
use zebra_chain::transaction::{Hash, LockTime, PqSigningKey, SigHasher, Transaction};
use zebra_chain::transparent::{self, PqFormat, PqLock, PqOutput, PqScheme};
use zebra_consensus::error::TransactionError;
use zebra_consensus::transaction::check;
use zebra_script::{authenticate_pq_input, CachedFfiTransaction, Error as ScriptError};

/// Pre-signed baseline valid Bonsai PQ transaction, computed once per process
/// so libFuzzer runs at high throughput without repeating SPHINCS+ signing.
struct SignedPqBaseline {
    key_body: Vec<u8>,
    signature: Vec<u8>,
    spent_outpoint: transparent::OutPoint,
    spent_coin: PqOutput,
    output_value: u64,
    output_lock: PqLock,
    lock_time: u32,
    expiry_height: u32,
}

fn baseline() -> &'static SignedPqBaseline {
    static BASELINE: OnceLock<SignedPqBaseline> = OnceLock::new();
    BASELINE.get_or_init(|| {
        let key = PqSigningKey::from_seed(&[0x5a; PqSigningKey::SEED_BYTES]);
        let key_body = key.body();
        let spent_outpoint = transparent::OutPoint {
            hash: Hash([0xa1; 32]),
            index: 0,
        };
        let spent_coin = PqOutput::new(Amount::try_from(100_000_u64).unwrap(), key.lock());
        let output_value = 90_000_u64;
        let output_lock = PqLock {
            format: PqFormat::ZERO,
            scheme: PqScheme::BONSAI,
            commitment: [0xb2; transparent::PQ_COMMITMENT_LEN],
        };
        let lock_time = 4_726_000_u32;
        let expiry_height = 4_726_500_u32;

        let unsigned_tx = Transaction::test_v7(
            Vec::new(),
            Vec::new(),
            vec![transparent::PqInput {
                outpoint: spent_outpoint,
                sequence: u32::MAX,
                unlock_script: transparent::Script::new(&[]),
            }],
            vec![PqOutput::new(
                Amount::try_from(output_value).unwrap(),
                output_lock,
            )],
            LockTime::Height(Height(lock_time)),
            Height(expiry_height),
        );
        let sighasher = SigHasher::new(
            &unsigned_tx,
            NetworkUpgrade::Nu8,
            Arc::new(Vec::new()),
            Arc::new(vec![(spent_outpoint, spent_coin)]),
        )
        .expect("baseline PQ sighasher");
        let signature = key.sign_pq_input(&sighasher, 0);

        SignedPqBaseline {
            key_body,
            signature,
            spent_outpoint,
            spent_coin,
            output_value,
            output_lock,
            lock_time,
            expiry_height,
        }
    })
}

/// Runs one check on `data`. Panics if it fails.
pub fn check_pq_spend(data: &[u8]) {
    if data.len() < 4 {
        return;
    }

    match data[0] & 0x03 {
        0 => fuzz_raw_unlock_and_lock(&data[1..]),
        1 => fuzz_committed_body_script(&data[1..]),
        _ => fuzz_tamper_signed_pq(&data[1..]),
    }
}

/// Verification mode for [`PqVerificationCase`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum VerificationMode {
    /// Raw mode with a paired legacy input (checks `new_legacy` and digest domain separation).
    RawWithLegacy,
    /// Committed-body mode with PQ input only.
    CommittedOnly,
}

/// Decoded mode-0 raw PQ spend input.
struct RawPqInput<'a> {
    format: PqFormat,
    scheme: PqScheme,
    sequence: u32,
    commit_extracted_body: bool,
    raw_script: &'a [u8],
}

impl<'a> RawPqInput<'a> {
    fn from_bytes(data: &'a [u8]) -> Option<Self> {
        if data.len() < 3 {
            return None;
        }
        let seq_mode = data[2];
        let sequence = match seq_mode & 0x03 {
            0 => u32::MAX,
            1 => u32::MAX - 1,
            2 => 0,
            _ => u32::from(seq_mode),
        };
        Some(Self {
            format: PqFormat::from_u8(data[0]),
            scheme: PqScheme::from_u8(data[1]),
            sequence,
            commit_extracted_body: seq_mode & 0x04 != 0,
            raw_script: &data[3..],
        })
    }

    /// Extracts the payload of the final minimal data push in `raw_script`, if cleanly framed,
    /// so mode 0 can also commit to the revealed body and reach script evaluation.
    fn committed_slice(&self) -> &'a [u8] {
        if !self.commit_extracted_body {
            return self.raw_script;
        }
        let mut rest = self.raw_script;
        let mut last: Option<&'a [u8]> = None;
        while let Some((&op, tail)) = rest.split_first() {
            let Some((item, next)) = (match op {
                0x00 => Some((&[][..], tail)),
                0x01..=0x4b => tail.split_at_checked(usize::from(op)),
                0x4c => tail
                    .split_first()
                    .and_then(|(&len, data)| data.split_at_checked(usize::from(len))),
                0x4d => tail.split_at_checked(2).and_then(|(hdr, data)| {
                    let len = usize::from(u16::from_le_bytes([hdr[0], hdr[1]]));
                    data.split_at_checked(len)
                }),
                _ => None,
            }) else {
                return self.raw_script;
            };
            last = Some(item);
            rest = next;
        }
        last.unwrap_or(self.raw_script)
    }

    fn build_tx(&self, outpoint: transparent::OutPoint) -> Arc<Transaction> {
        let legacy_in = transparent::Input::PrevOut {
            outpoint: transparent::OutPoint {
                hash: Hash([0xd1; 32]),
                index: 0,
            },
            unlock_script: transparent::Script::new(&[0x51]),
            sequence: u32::MAX,
        };
        Arc::new(Transaction::test_v7(
            vec![legacy_in],
            vec![transparent::Output {
                value: Amount::try_from(1_000_u64).unwrap(),
                lock_script: transparent::Script::new(&[0x51]),
            }],
            vec![transparent::PqInput {
                outpoint,
                sequence: self.sequence,
                unlock_script: transparent::Script::new(self.raw_script),
            }],
            vec![PqOutput::new(
                Amount::try_from(10_000_u64).unwrap(),
                PqLock {
                    format: PqFormat::ZERO,
                    scheme: PqScheme::BONSAI,
                    commitment: [0xee; transparent::PQ_COMMITMENT_LEN],
                },
            )],
            LockTime::Height(Height(4_726_000)),
            Height(4_726_500),
        ))
    }
}

/// Decoded mode-1 committed-body multi-argument spend input.
struct CommittedBodyInput<'a> {
    sequence: u32,
    args: Vec<&'a [u8]>,
    body: &'a [u8],
}

impl<'a> CommittedBodyInput<'a> {
    /// Splits `data` into a sequence selector, 0–3 arguments (16-bit lossless selectors so
    /// 520/521-byte and 7,812-byte arguments and empty bodies are reachable), and the body.
    fn from_bytes(data: &'a [u8]) -> Option<Self> {
        let (&flags, mut rest) = data.split_first()?;
        let sequence = match flags & 0x03 {
            0 => u32::MAX,
            1 => u32::MAX - 1,
            2 => 0,
            _ => u32::from(flags),
        };
        let arg_count = usize::from((flags >> 2) & 0x03);
        let mut args = Vec::with_capacity(arg_count);
        for _ in 0..arg_count {
            let Some((hdr, tail)) = rest.split_at_checked(2) else {
                break;
            };
            let raw_len = usize::from(u16::from_le_bytes([hdr[0], hdr[1]]));
            let len = raw_len % (tail.len() + 1);
            let (arg, next) = tail.split_at(len);
            args.push(arg);
            rest = next;
        }
        Some(Self {
            sequence,
            args,
            body: rest,
        })
    }
}

/// Shared inputs for cross-layer mempool and script verification checks.
struct PqVerificationCase {
    tx: Arc<Transaction>,
    legacy_spent: Arc<Vec<transparent::Output>>,
    outpoint: transparent::OutPoint,
    coin: PqOutput,
    unlock_len: usize,
    auth_res: Result<u32, ScriptError>,
    mode: VerificationMode,
}

impl PqVerificationCase {
    fn assert_mempool_agreement(&self, pq_spent: &[(transparent::OutPoint, PqOutput)]) {
        let std_res = check::mempool_standard_pq_inputs(&self.tx, pq_spent);
        match self.auth_res {
            Ok(sigops) if self.unlock_len <= check::MAX_STANDARD_PQ_SCRIPTSIG_SIZE => {
                assert_eq!(
                    std_res,
                    Ok(sigops),
                    "mempool_standard_pq_inputs sigop count must equal authenticate_pq_input",
                );
            }
            Ok(_) => {
                assert_eq!(
                    std_res,
                    Err(TransactionError::NonStandardInputs),
                    "oversized authenticated PQ script must fail mempool standardness",
                );
            }
            Err(_) => {
                assert!(
                    std_res.is_err(),
                    "mempool_standard_pq_inputs must reject whenever authenticate_pq_input fails",
                );
            }
        }
    }

    fn assert_cached_verification(self) {
        let pq_spent = Arc::new(vec![(self.outpoint, self.coin)]);
        self.assert_mempool_agreement(&pq_spent);

        // Only format 0 locks can be placed in V7 `PqOutput` for `CachedFfiTransaction`.
        if self.coin.lock.format != PqFormat::ZERO {
            return;
        }

        if self.mode == VerificationMode::RawWithLegacy {
            assert_eq!(
                CachedFfiTransaction::new_legacy(
                    Arc::clone(&self.tx),
                    Arc::clone(&self.legacy_spent),
                    NetworkUpgrade::Nu8
                )
                .unwrap_err(),
                ScriptError::PqCoinsMissing,
            );
        }

        let cached =
            CachedFfiTransaction::new(self.tx, self.legacy_spent, pq_spent, NetworkUpgrade::Nu8)
                .expect("CachedFfiTransaction::new with valid format-0 spent PQ coin");

        if self.mode == VerificationMode::RawWithLegacy {
            let legacy_digest = cached.context_digest();
            let pq_digest = cached.pq_context_digest();
            assert!(legacy_digest.is_some());
            assert!(pq_digest.is_some());
            assert_ne!(
                legacy_digest, pq_digest,
                "legacy and PQ verification context digests must be domain-separated",
            );
        }

        assert_eq!(cached.is_valid_pq(1), Err(ScriptError::TxIndex));

        let valid_res = cached.is_valid_pq(0);
        if !self.coin.lock.is_defined() {
            assert_eq!(valid_res, Err(ScriptError::PqLockUndefined));
        }
        if let Err(error) = &self.auth_res {
            assert_eq!(
                valid_res.as_ref(),
                Err(error),
                "is_valid_pq must return the same error as authenticate_pq_input",
            );
        }
    }
}

/// Mode 0: Arbitrary raw unlock script bytes + arbitrary format/scheme/sequence.
fn fuzz_raw_unlock_and_lock(data: &[u8]) {
    let Some(input) = RawPqInput::from_bytes(data) else {
        return;
    };
    let outpoint = transparent::OutPoint {
        hash: Hash([0xc1; 32]),
        index: 0,
    };
    let coin = PqOutput::new(
        Amount::try_from(50_000_u64).unwrap(),
        PqLock {
            format: input.format,
            scheme: input.scheme,
            commitment: transparent::pq_commitment(input.committed_slice()),
        },
    );

    let auth_res = authenticate_pq_input(input.raw_script, &coin);
    if !coin.lock.is_defined() {
        assert_eq!(
            auth_res,
            Err(ScriptError::PqLockUndefined),
            "undefined PQ lock (format={}, scheme={}) must fail authenticate_pq_input",
            input.format.to_u8(),
            input.scheme.to_u8(),
        );
    }

    let tx = input.build_tx(outpoint);
    let legacy_spent = Arc::new(vec![transparent::Output {
        value: Amount::try_from(2_000_u64).unwrap(),
        lock_script: transparent::Script::new(&[0x51]),
    }]);
    PqVerificationCase {
        tx,
        legacy_spent,
        outpoint,
        coin,
        unlock_len: input.raw_script.len(),
        auth_res,
        mode: VerificationMode::RawWithLegacy,
    }
    .assert_cached_verification();
}

/// Mode 1: Construct a properly framed `<arg_0> ... <arg_k> <body>` PQ unlock script whose
/// coin commitment matches `body`, reaching `pq::eval_script` with both final and non-final
/// sequences (for `OP_CHECKLOCKTIMEVERIFY`), empty bodies, large arguments, and multi-arg scripts.
fn fuzz_committed_body_script(data: &[u8]) {
    let Some(input) = CommittedBodyInput::from_bytes(data) else {
        return;
    };

    let unlock = pq_unlock_script(&input.args, input.body);
    let outpoint = transparent::OutPoint {
        hash: Hash([0xe2; 32]),
        index: 1,
    };
    let coin = PqOutput::new(
        Amount::try_from(50_000_u64).unwrap(),
        PqLock {
            format: PqFormat::ZERO,
            scheme: PqScheme::BONSAI,
            commitment: transparent::pq_commitment(input.body),
        },
    );

    let tx = Arc::new(Transaction::test_v7(
        Vec::new(),
        Vec::new(),
        vec![transparent::PqInput {
            outpoint,
            sequence: input.sequence,
            unlock_script: unlock.clone(),
        }],
        vec![PqOutput::new(
            Amount::try_from(40_000_u64).unwrap(),
            coin.lock,
        )],
        LockTime::Height(Height(4_726_000)),
        Height(4_726_500),
    ));

    let auth_res = authenticate_pq_input(unlock.as_raw_bytes(), &coin);
    PqVerificationCase {
        tx,
        legacy_spent: Arc::new(Vec::new()),
        outpoint,
        coin,
        unlock_len: unlock.as_raw_bytes().len(),
        auth_res,
        mode: VerificationMode::CommittedOnly,
    }
    .assert_cached_verification();
}

/// Committed field targeted by the anti-forgery tamper oracle.
#[derive(Debug, Clone, Copy)]
enum TamperField {
    Signature,
    ScriptBody,
    SpentCoinValue,
    OutputValue,
    OutputCommitment,
    LockTime,
    ExpiryHeight,
    Sequence,
    Outpoint,
}

/// Fuzzer-directed mutation applied to a [`TamperedSpend`].
#[derive(Debug, Clone, Copy)]
struct TamperMutation {
    field: TamperField,
    offset: usize,
    xor_mask: u8,
    recommit: bool,
}

impl TamperMutation {
    fn from_bytes(data: &[u8]) -> Option<Self> {
        if data.len() < 3 {
            return None;
        }
        let field = match data[0] % 9 {
            0 => TamperField::Signature,
            1 => TamperField::ScriptBody,
            2 => TamperField::SpentCoinValue,
            3 => TamperField::OutputValue,
            4 => TamperField::OutputCommitment,
            5 => TamperField::LockTime,
            6 => TamperField::ExpiryHeight,
            7 => TamperField::Sequence,
            _ => TamperField::Outpoint,
        };
        let raw_mask = data.get(3).copied().unwrap_or(1);
        let xor_mask = if raw_mask == 0 { 1 } else { raw_mask };
        Some(Self {
            field,
            offset: usize::from(u16::from_le_bytes([data[1], data[2]])),
            xor_mask,
            recommit: data.get(4).copied().unwrap_or(0) & 1 == 1,
        })
    }
}

/// Mutable copy of [`SignedPqBaseline`] used by the anti-forgery tamper oracle.
struct TamperedSpend {
    sig: Vec<u8>,
    body: Vec<u8>,
    spent_outpoint: transparent::OutPoint,
    spent_coin: PqOutput,
    sequence: u32,
    output_value: u64,
    output_lock: PqLock,
    lock_time: u32,
    expiry_height: u32,
}

impl TamperedSpend {
    fn from_baseline(base: &SignedPqBaseline) -> Self {
        Self {
            sig: base.signature.clone(),
            body: base.key_body.clone(),
            spent_outpoint: base.spent_outpoint,
            spent_coin: base.spent_coin,
            sequence: u32::MAX,
            output_value: base.output_value,
            output_lock: base.output_lock,
            lock_time: base.lock_time,
            expiry_height: base.expiry_height,
        }
    }

    fn mutate_body(&mut self, mutation: TamperMutation) {
        if mutation.recommit {
            // Recommit the coin to the changed body. The coin is then a different coin, so
            // only a changed public key keeps this a forgery check: a changed opcode could
            // turn the body into a script that needs no signature, such as
            // `OP_CHECKPQSIG` into `OP_1`, which a different coin may validly use.
            let key_len = self.body.len() - 2;
            let idx = 1 + mutation.offset % key_len;
            self.body[idx] ^= mutation.xor_mask;
            self.spent_coin.lock.commitment = transparent::pq_commitment(&self.body);
        } else {
            // The coin still commits to the original body, so any change must fail the
            // commitment check.
            let idx = mutation.offset % self.body.len();
            self.body[idx] ^= mutation.xor_mask;
        }
    }

    fn apply_mutation(&mut self, mutation: TamperMutation) {
        match mutation.field {
            TamperField::Signature => {
                let idx = mutation.offset % self.sig.len();
                self.sig[idx] ^= mutation.xor_mask;
            }
            TamperField::ScriptBody => self.mutate_body(mutation),
            TamperField::SpentCoinValue => {
                let value = u64::from(self.spent_coin.value) + u64::from(mutation.xor_mask);
                self.spent_coin.value = Amount::try_from(value).unwrap();
            }
            TamperField::OutputValue => {
                self.output_value = self
                    .output_value
                    .saturating_add(u64::from(mutation.xor_mask));
            }
            TamperField::OutputCommitment => {
                let idx = mutation.offset % self.output_lock.commitment.len();
                self.output_lock.commitment[idx] ^= mutation.xor_mask;
            }
            TamperField::LockTime => {
                self.lock_time = self.lock_time.saturating_add(u32::from(mutation.xor_mask));
            }
            TamperField::ExpiryHeight => {
                self.expiry_height = self
                    .expiry_height
                    .saturating_add(u32::from(mutation.xor_mask));
            }
            TamperField::Sequence => {
                self.sequence ^= u32::from(mutation.xor_mask);
            }
            TamperField::Outpoint => {
                if mutation.recommit {
                    self.spent_outpoint.index ^= u32::from(mutation.xor_mask);
                } else {
                    let idx = mutation.offset % self.spent_outpoint.hash.0.len();
                    self.spent_outpoint.hash.0[idx] ^= mutation.xor_mask;
                }
            }
        }
    }

    fn into_tx_and_spent(
        self,
    ) -> (
        Arc<Transaction>,
        Arc<Vec<(transparent::OutPoint, PqOutput)>>,
    ) {
        let unlock = pq_unlock_script(&[self.sig.as_slice()], &self.body);
        let tx = Arc::new(Transaction::test_v7(
            Vec::new(),
            Vec::new(),
            vec![transparent::PqInput {
                outpoint: self.spent_outpoint,
                sequence: self.sequence,
                unlock_script: unlock,
            }],
            vec![PqOutput::new(
                Amount::try_from(self.output_value).unwrap(),
                self.output_lock,
            )],
            LockTime::Height(Height(self.lock_time)),
            Height(self.expiry_height),
        ));
        (tx, Arc::new(vec![(self.spent_outpoint, self.spent_coin)]))
    }
}

/// Mode 2: Anti-forgery oracle — mutates one field of a genuinely Bonsai-signed
/// V7 PQ transaction and asserts that `is_valid_pq(0)` rejects every mutation.
fn fuzz_tamper_signed_pq(data: &[u8]) {
    let Some(mutation) = TamperMutation::from_bytes(data) else {
        return;
    };

    let mut spend = TamperedSpend::from_baseline(baseline());
    spend.apply_mutation(mutation);
    let (tx, pq_spent) = spend.into_tx_and_spent();

    let cached = CachedFfiTransaction::new(tx, Arc::new(Vec::new()), pq_spent, NetworkUpgrade::Nu8)
        .expect("tampered tx still constructs CachedFfiTransaction");

    assert!(
        cached.is_valid_pq(0).is_err(),
        "anti-forgery violation: tampered signed Bonsai PQ tx passed is_valid_pq ({mutation:?})",
    );
}

/// Returns inputs for the seed corpus: raw/extracted-body modes, committed-body modes (final and
/// non-final sequences, empty body, multi-arg, and large argument boundary), and every tamper mode.
pub fn seed_inputs() -> Vec<Vec<u8>> {
    let mut seeds = vec![
        // Raw unlock script for a format 0 Bonsai coin (whole-script and extracted-body commit).
        vec![0, 0, 1, 0, 0x01, 0x51],
        vec![0, 0, 1, 5, 0x01, 0x51],
        // Undefined format and scheme (exercising mempool rejection across formats).
        vec![0, 1, 9, 1, 0x51],
        // Committed empty body with 1 argument (final sequence).
        vec![1, 0x04, 0x01, 0x00, 0x01],
        // Committed body with non-final sequence (CLTV-reachable) and 1 argument -> OP_1.
        vec![1, 0x05, 0x01, 0x00, 0xaa, 0x51],
        // Committed body with 2 arguments and OP_CHECKPQSIG.
        vec![
            1, 0x08, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x01, 0x51, 0xba,
        ],
    ];
    // Large-argument boundary seed (521-byte argument + OP_1).
    let mut large_arg = vec![1, 0x04, 0x09, 0x02]; // 521 little-endian
    large_arg.resize(4 + 521, 0x42);
    large_arg.push(0x51);
    seeds.push(large_arg);

    // Signature-sized argument (7,812 bytes) + 32-byte key push + OP_CHECKPQSIG, plus a padded
    // variant leaving headroom above the exact size so libFuzzer's default max_len reaches full
    // Bonsai signatures and mutations can grow the input.
    let base = baseline();
    let sig_len = u16::try_from(base.signature.len()).expect("Bonsai signature fits in u16");
    let mut full_sig = Vec::with_capacity(4 + base.signature.len() + base.key_body.len());
    full_sig.extend_from_slice(&[1, 0x04]); // mode 1, final sequence, 1 argument
    full_sig.extend_from_slice(&sig_len.to_le_bytes());
    full_sig.extend_from_slice(&base.signature);
    full_sig.extend_from_slice(&base.key_body);
    seeds.push(full_sig.clone());

    let mut sig_headroom = full_sig;
    sig_headroom[1] = 0x05; // non-final sequence
    sig_headroom.resize(sig_headroom.len() + 512, 0x61); // OP_NOP padding headroom
    seeds.push(sig_headroom);

    for field in 0..9 {
        for recommit in [0, 1] {
            seeds.push(vec![2, field, 0x05, 0x00, 0x80, recommit]);
        }
    }
    seeds
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unmodified_baseline_bonsai_pq_tx_passes_is_valid_pq() {
        let (tx, pq_spent) = TamperedSpend::from_baseline(baseline()).into_tx_and_spent();
        let sigops = check::mempool_standard_pq_inputs(&tx, &pq_spent)
            .expect("valid Bonsai PQ spend passes mempool standard check");
        assert_eq!(sigops, 1);

        let cached =
            CachedFfiTransaction::new(tx, Arc::new(Vec::new()), pq_spent, NetworkUpgrade::Nu8)
                .expect("CachedFfiTransaction");
        cached
            .is_valid_pq(0)
            .expect("valid signed Bonsai PQ transaction must pass is_valid_pq");
    }

    #[test]
    fn pq_spend_errors_keep_their_misbehavior_scores() {
        assert_eq!(
            TransactionError::LegacyInputSpendsPqCoin { input_index: 0 }
                .mempool_misbehavior_score(),
            100
        );
        assert_eq!(
            TransactionError::PqInputSpendsLegacyCoin { pq_input_index: 0 }
                .mempool_misbehavior_score(),
            100
        );
    }

    #[test]
    fn baseline_body_is_a_single_key_checkpqsig_script() {
        let body = &baseline().key_body;
        assert_eq!(usize::from(body[0]), body.len() - 2);
        assert_eq!(body[body.len() - 1], 0xba);
    }

    #[test]
    fn tamper_mutation_preserves_nonzero_single_bit_masks() {
        assert_eq!(
            TamperMutation::from_bytes(&[0, 0, 0, 0x80, 0])
                .unwrap()
                .xor_mask,
            0x80
        );
        assert_eq!(
            TamperMutation::from_bytes(&[0, 0, 0, 0x00, 0])
                .unwrap()
                .xor_mask,
            0x01
        );
    }

    #[test]
    fn tamper_oracle_rejects_every_committed_field_mutation() {
        for field in 0..9u8 {
            for extra in [0u8, 1u8] {
                check_pq_spend(&[2, field, 0, 0, 0x01, extra]);
                check_pq_spend(&[3, field, 7, 0, 0x80, extra]);
            }
        }
    }

    #[test]
    fn raw_and_committed_body_modes_cover_boundaries_and_cross_checks() {
        for seed in seed_inputs() {
            check_pq_spend(&seed);
        }
        // Full 7,812-byte argument boundary + empty body.
        let mut bonsai_sized = vec![1, 0x04];
        bonsai_sized.extend_from_slice(&7_812u16.to_le_bytes());
        bonsai_sized.resize(4 + 7_812, 0x11);
        check_pq_spend(&bonsai_sized);
    }
}
