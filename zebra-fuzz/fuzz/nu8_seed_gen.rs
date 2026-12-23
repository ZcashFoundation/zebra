//! Seed generator for the NU8 fuzz targets.
//!
//! Writes each target's seeds to `<output_dir>/<target>/`. Every seed is
//! deterministic, so two runs write the same files.
//!
//! Generates wire-valid V7 transactions spanning:
//! - smallest V7 coinbase, transparent V7 coinbase, lockbox/miner-data coinbase,
//!   and PQ-output V7 coinbase;
//! - signed legacy transparent V7 transactions (1-in/2-out, multi-in/out);
//! - signed V7 transactions with ZIP 233 NSM removal (with and without change);
//! - mixed legacy + post-quantum (PQ) V7 transactions, including Bonsai-signed
//!   PQ unlock scripts;
//! - V7 transactions carrying Sapling, Orchard-v3, and Ironwood-v3 bundles across
//!   flag, action-count, and value-balance combinations.
//!
//! Every V7 seed must pass `check_v7_transaction` before it is written; any
//! skipped candidate fails the run.
//!
//! Usage: `generate_nu8_seeds <output_dir>`

use std::fs;
use std::process::ExitCode;
use std::sync::Arc;

use orchard::bundle::{Authorized, BundleVersion, Flags};
use orchard::Bundle;
use sapling_crypto::value::{NoteValue, ValueCommitTrapdoor, ValueCommitment};
use zcash_primitives::transaction::{
    self as zp_tx,
    zip248::{BundleId, BundleType, BundleVariant, ValuePoolDeltas},
};
use zcash_protocol::consensus::{BlockHeight, BranchId};
use zcash_protocol::value::ZatBalance;

use zebra_chain::amount::Amount;
use zebra_chain::block::Height;
use zebra_chain::parameters::{Network, NetworkUpgrade};
use zebra_chain::serialization::{ZcashDeserialize, ZcashSerialize};
use zebra_chain::transaction::arbitrary::fake_orchard_bundle;
use zebra_chain::transaction::test_signing_pq::pq_unlock_script;
use zebra_chain::transaction::{
    Hash, LockTime, PqSigningKey, SigHasher, Transaction, TransparentSigningKey, TxVersion,
    V7Coinbase,
};
use zebra_chain::transparent::{self, PqOutput};
use zebra_fuzz_targets::v7_transaction::{check_v7_transaction, Outcome};
use zebra_fuzz_targets::{nu8_freeze, nu8_pq_address, nu8_pq_spend};

type ShieldedV7Bundle = Bundle<Authorized, ZatBalance>;
type SaplingV7Bundle = sapling_crypto::Bundle<sapling_crypto::bundle::Authorized, ZatBalance>;

const NU8_HEIGHT: Height = Height(4_726_000);

/// Parameters for a synthetic Orchard-v3 or Ironwood-v3 bundle seed.
#[derive(Clone, Copy)]
struct BundleSpec {
    version: BundleVersion,
    flag_byte: u8,
    value_balance: i64,
}

/// Optional shielded bundles assembled into a single V7 transaction seed.
#[derive(Default)]
struct ShieldedBundles {
    sapling: Option<SaplingV7Bundle>,
    orchard: Option<ShieldedV7Bundle>,
    ironwood: Option<ShieldedV7Bundle>,
}

/// Writes validated V7 seeds into `<out_dir>` and tracks written/skipped counts.
struct SeedWriter {
    out_dir: String,
    written: usize,
    skipped: usize,
}

impl SeedWriter {
    fn new(out_dir: String) -> Self {
        fs::create_dir_all(&out_dir).expect("create output dir");
        Self {
            out_dir,
            written: 0,
            skipped: 0,
        }
    }

    fn emit(&mut self, tx: &Transaction, tag: &str) {
        match tx.zcash_serialize_to_vec() {
            Ok(bytes) if check_v7_transaction(&bytes) == Outcome::V7Checked => {
                let path = format!("{}/{}_{:05}.bin", self.out_dir, tag, self.written);
                fs::write(&path, &bytes).expect("write seed");
                self.written += 1;
            }
            _ => self.skipped += 1,
        }
    }

    fn emit_opt(&mut self, tx: Option<Transaction>, tag: &str) {
        match tx {
            Some(tx) => self.emit(&tx, tag),
            None => self.skipped += 1,
        }
    }
}

/// Builds a deterministic single-spend Sapling bundle via the V5 wire parser so
/// `generate_nu8_seeds` needs no randomness or extra crate dependencies.
fn build_sapling_bundle(value_balance: i64, nullifier_byte: u8) -> Option<SaplingV7Bundle> {
    let mut rcv_bytes = [0u8; 32];
    rcv_bytes[0] = 1;
    let rcv = ValueCommitTrapdoor::from_bytes(rcv_bytes).into_option()?;
    let cv = ValueCommitment::derive(NoteValue::from_raw(1_000), rcv).to_bytes();

    // Minimal V5 transaction carrying one Sapling spend and zero transparent/Orchard items.
    let mut v5 = Vec::new();
    v5.extend_from_slice(&0x8000_0005_u32.to_le_bytes()); // V5 + fOverwintered
    v5.extend_from_slice(&0x26a7_270a_u32.to_le_bytes()); // V5 version group ID
    v5.extend_from_slice(&0x42e1_3092_u32.to_le_bytes()); // NU8 consensus branch ID
    v5.extend_from_slice(&0u32.to_le_bytes()); // lock_time
    v5.extend_from_slice(&4_726_500_u32.to_le_bytes()); // expiry_height
    v5.push(0); // n_tx_in
    v5.push(0); // n_tx_out
    v5.push(1); // n_spends_sapling
    v5.extend_from_slice(&cv); // cv
    v5.extend_from_slice(&[nullifier_byte; 32]); // nullifier
    v5.extend_from_slice(&cv); // rk (any valid non-small-order Jubjub point)
    v5.push(0); // n_outputs_sapling
    v5.extend_from_slice(&value_balance.to_le_bytes()); // valueBalanceSapling
    v5.extend_from_slice(&[0u8; 32]); // anchorSapling (Scalar::zero())
    v5.extend_from_slice(&[0u8; 192]); // vSpendProofsSapling
    v5.extend_from_slice(&[0u8; 64]); // vSpendAuthSigsSapling
    v5.extend_from_slice(&[0u8; 64]); // bindingSigSapling
    v5.push(0); // n_actions_orchard

    let zp = zp_tx::Transaction::read(v5.as_slice(), BranchId::Nu8).ok()?;
    zp.sapling_bundle().cloned()
}

fn push_pool_delta(
    entries: &mut Vec<(BundleId, ZatBalance)>,
    bundle_type: BundleType,
    balance: Option<ZatBalance>,
) -> i64 {
    let Some(balance) = balance else {
        return 0;
    };
    let vb: i64 = balance.into();
    if vb != 0 {
        entries.push((BundleId::new(bundle_type, BundleVariant::DEFAULT), balance));
    }
    vb
}

fn append_balancing_delta(entries: &mut Vec<(BundleId, ZatBalance)>, sum: i64) -> Option<()> {
    let bundle_type = match sum.cmp(&0) {
        std::cmp::Ordering::Greater => BundleType::FEE,
        std::cmp::Ordering::Less => BundleType::TRANSPARENT,
        std::cmp::Ordering::Equal => return Some(()),
    };
    entries.push((
        BundleId::new(bundle_type, BundleVariant::DEFAULT),
        ZatBalance::from_i64(-sum).ok()?,
    ));
    Some(())
}

/// Writes `seeds` to `<root>/<target>/`.
fn write_seeds(root: &str, target: &str, seeds: impl IntoIterator<Item = Vec<u8>>) {
    let dir = format!("{root}/{target}");
    fs::create_dir_all(&dir).expect("create output dir");
    let mut written = 0;
    for (index, seed) in seeds.into_iter().enumerate() {
        fs::write(format!("{dir}/seed_{index:05}.bin"), seed).expect("write seed");
        written += 1;
    }
    println!("wrote {written} seeds to {dir}");
}

fn build_shielded_v7_tx(bundles: ShieldedBundles, expiry_height: u32) -> Option<Transaction> {
    let mut entries = Vec::new();
    let sum = push_pool_delta(
        &mut entries,
        BundleType::SAPLING,
        bundles.sapling.as_ref().map(|b| *b.value_balance()),
    ) + push_pool_delta(
        &mut entries,
        BundleType::ORCHARD,
        bundles.orchard.as_ref().map(|b| *b.value_balance()),
    ) + push_pool_delta(
        &mut entries,
        BundleType::IRONWOOD,
        bundles.ironwood.as_ref().map(|b| *b.value_balance()),
    );
    append_balancing_delta(&mut entries, sum)?;

    let deltas = ValuePoolDeltas::from_entries(entries).ok()?;
    let tx_data = zp_tx::TransactionData::from_parts_with_value_pool_deltas(
        TxVersion::V7,
        BranchId::Nu8,
        0,
        BlockHeight::from_u32(expiry_height),
        deltas,
        None,
        None,
        bundles.sapling,
        bundles.orchard,
        bundles.ironwood,
        None,
        Default::default(),
    )
    .ok()?;
    let zp = tx_data.freeze().ok()?;
    let mut bytes = Vec::new();
    zp.write(&mut bytes).ok()?;
    Transaction::zcash_deserialize(bytes.as_slice()).ok()
}

fn build_bundle(spec: BundleSpec, seed: u64) -> ShieldedV7Bundle {
    let flags = Flags::from_byte(spec.flag_byte, spec.version)
        .expect("generator flags are valid for their bundle version");
    let value_balance =
        ZatBalance::from_i64(spec.value_balance).expect("generator value balance is in range");
    fake_orchard_bundle(flags, value_balance, 2, seed, spec.version)
}

fn emit_coinbase_seeds(writer: &mut SeedWriter, net: &Network, addr: transparent::Address) {
    writer.emit_opt(
        Transaction::smallest_v7_coinbase(net, NU8_HEIGHT).ok(),
        "coinbase_min",
    );

    let mut rich_cb = V7Coinbase {
        height: Height(4_726_005),
        block_subsidy: Amount::try_from(156_250_000_u64).unwrap(),
        lockbox_deposits: vec![
            (0, Amount::try_from(12_500_000_u64).unwrap()),
            (1, Amount::try_from(6_250_000_u64).unwrap()),
        ],
        miner_data: b"zebra-nu8-fuzz-seed".to_vec(),
        transaction_fees: Amount::try_from(2_000_u64).unwrap(),
        transparent_outputs: Vec::new(),
        ironwood_outputs: Vec::new(),
        sapling_outputs: Vec::new(),
        outgoing_viewing_key: [0x77; 32],
    };
    let payout = rich_cb.payout().expect("compute V7Coinbase payout");
    rich_cb.transparent_outputs.push((addr, payout));
    writer.emit_opt(
        Transaction::v7_coinbase(net, &rich_cb).ok(),
        "coinbase_rich",
    );

    let pq_key_a = PqSigningKey::from_seed(&[0x11; PqSigningKey::SEED_BYTES]);
    let pq_key_b = PqSigningKey::from_seed(&[0x22; PqSigningKey::SEED_BYTES]);
    let pq_outputs = vec![
        PqOutput::new(Amount::try_from(50_000_u64).unwrap(), pq_key_a.lock()),
        PqOutput::new(Amount::try_from(75_000_u64).unwrap(), pq_key_b.lock()),
    ];
    let transparent_outputs = vec![transparent::Output {
        value: Amount::try_from(25_000_u64).unwrap(),
        lock_script: addr.script(),
    }];
    writer.emit_opt(
        Transaction::test_v7_coinbase_with_pq_outputs(
            net,
            Height(4_726_010),
            transparent_outputs,
            pq_outputs,
        )
        .ok(),
        "coinbase_pq",
    );
}

fn emit_transparent_seeds(writer: &mut SeedWriter, net: &Network, key: &TransparentSigningKey) {
    let addr = key.address(net.kind());
    let spent_utxo = transparent::Output {
        value: Amount::try_from(100_000_u64).unwrap(),
        lock_script: addr.script(),
    };
    let outpoint_1 = transparent::OutPoint {
        hash: Hash([0x31; 32]),
        index: 0,
    };
    let outpoint_2 = transparent::OutPoint {
        hash: Hash([0x32; 32]),
        index: 1,
    };

    writer.emit_opt(
        Transaction::signed_transparent_v7(
            net,
            NU8_HEIGHT,
            key,
            &[(outpoint_1, spent_utxo.clone())],
            &[(addr, Amount::try_from(20_000_u64).unwrap())],
        )
        .ok(),
        "signed_legacy",
    );

    writer.emit_opt(
        Transaction::signed_transparent_v7_with_zip233(
            net,
            NU8_HEIGHT,
            key,
            &[(outpoint_1, spent_utxo.clone()), (outpoint_2, spent_utxo)],
            &[(addr, Amount::try_from(30_000_u64).unwrap())],
            Amount::try_from(10_000_u64).unwrap(),
        )
        .ok(),
        "signed_zip233",
    );
}

fn build_signed_pq_unlock(
    addr: transparent::Address,
    pq_key_a: &PqSigningKey,
    pq_out_a: PqOutput,
    pq_out_b: PqOutput,
) -> transparent::Script {
    let pq_outpoint = transparent::OutPoint {
        hash: Hash([0x41; 32]),
        index: 0,
    };
    let unsigned_pq_tx = Transaction::test_v7(
        Vec::new(),
        vec![transparent::Output {
            value: Amount::try_from(40_000_u64).unwrap(),
            lock_script: addr.script(),
        }],
        vec![transparent::PqInput {
            outpoint: pq_outpoint,
            sequence: u32::MAX,
            unlock_script: transparent::Script::new(&[]),
        }],
        vec![pq_out_b],
        LockTime::Height(NU8_HEIGHT),
        Height(4_726_200),
    );
    let sighasher = SigHasher::new(
        &unsigned_pq_tx,
        NetworkUpgrade::Nu8,
        Arc::new(Vec::new()),
        Arc::new(vec![(pq_outpoint, pq_out_a)]),
    )
    .expect("build PQ sighasher");
    let sig = pq_key_a.sign_pq_input(&sighasher, 0);
    pq_unlock_script(&[sig.as_slice()], &pq_key_a.body())
}

fn build_mixed_pq_tx(
    addr: transparent::Address,
    unlock: transparent::Script,
    pq_out_a: PqOutput,
    pq_out_b: PqOutput,
) -> Transaction {
    Transaction::test_v7(
        vec![transparent::Input::PrevOut {
            outpoint: transparent::OutPoint {
                hash: Hash([0x31; 32]),
                index: 0,
            },
            unlock_script: transparent::Script::new(&[0x51]),
            sequence: u32::MAX - 1,
        }],
        vec![transparent::Output {
            value: Amount::try_from(15_000_u64).unwrap(),
            lock_script: addr.script(),
        }],
        vec![
            transparent::PqInput {
                outpoint: transparent::OutPoint {
                    hash: Hash([0x41; 32]),
                    index: 0,
                },
                sequence: u32::MAX,
                unlock_script: unlock,
            },
            transparent::PqInput {
                outpoint: transparent::OutPoint {
                    hash: Hash([0x42; 32]),
                    index: 2,
                },
                sequence: 0,
                unlock_script: transparent::Script::new(&[0x01, 0x51]),
            },
        ],
        vec![pq_out_a, pq_out_b],
        LockTime::Time(chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap()),
        Height(4_726_300),
    )
}

fn emit_pq_seeds(writer: &mut SeedWriter, addr: transparent::Address) {
    let pq_key_a = PqSigningKey::from_seed(&[0x11; PqSigningKey::SEED_BYTES]);
    let pq_key_b = PqSigningKey::from_seed(&[0x22; PqSigningKey::SEED_BYTES]);
    let pq_out_a = PqOutput::new(Amount::try_from(50_000_u64).unwrap(), pq_key_a.lock());
    let pq_out_b = PqOutput::new(Amount::try_from(75_000_u64).unwrap(), pq_key_b.lock());
    let unlock = build_signed_pq_unlock(addr, &pq_key_a, pq_out_a, pq_out_b);

    let signed_pq_tx = Transaction::test_v7(
        Vec::new(),
        vec![transparent::Output {
            value: Amount::try_from(40_000_u64).unwrap(),
            lock_script: addr.script(),
        }],
        vec![transparent::PqInput {
            outpoint: transparent::OutPoint {
                hash: Hash([0x41; 32]),
                index: 0,
            },
            sequence: u32::MAX,
            unlock_script: unlock.clone(),
        }],
        vec![pq_out_b],
        LockTime::Height(NU8_HEIGHT),
        Height(4_726_200),
    );
    writer.emit(&signed_pq_tx, "pq_signed");

    let mixed_pq_tx = build_mixed_pq_tx(addr, unlock, pq_out_a, pq_out_b);
    writer.emit(&mixed_pq_tx, "pq_mixed");
}

fn emit_sapling_seeds(writer: &mut SeedWriter) {
    for (tag, vb, nf) in [
        ("sapling_pos", 1_000i64, 0x61u8),
        ("sapling_neg", -1_000, 0x62),
    ] {
        let tx = build_sapling_bundle(vb, nf).and_then(|sapling| {
            build_shielded_v7_tx(
                ShieldedBundles {
                    sapling: Some(sapling),
                    ..Default::default()
                },
                4_726_500,
            )
        });
        writer.emit_opt(tx, tag);
    }
}

fn next_seed(seed: &mut u64) -> u64 {
    *seed = seed.wrapping_add(1);
    *seed
}

fn emit_orchard_grid(writer: &mut SeedWriter, seed: &mut u64) {
    for &flag_byte in &[0b000u8, 0b001, 0b010, 0b011] {
        for &value_balance in &[0i64, 1_000, -1_000] {
            let spec = BundleSpec {
                version: BundleVersion::orchard_v3(),
                flag_byte,
                value_balance,
            };
            let bundles = ShieldedBundles {
                orchard: Some(build_bundle(spec, next_seed(seed))),
                ..Default::default()
            };
            writer.emit_opt(build_shielded_v7_tx(bundles, 4_726_500), "orchard");
        }
    }
}

fn emit_ironwood_grid(writer: &mut SeedWriter, seed: &mut u64) {
    for &flag_byte in &[0b000u8, 0b011, 0b100, 0b111] {
        for &value_balance in &[0i64, 1_000, -1_000] {
            let spec = BundleSpec {
                version: BundleVersion::ironwood_v3(),
                flag_byte,
                value_balance,
            };
            let bundles = ShieldedBundles {
                ironwood: Some(build_bundle(spec, next_seed(seed))),
                ..Default::default()
            };
            writer.emit_opt(build_shielded_v7_tx(bundles, 4_726_500), "ironwood");
        }
    }
}

fn emit_dual_shielded_seed(writer: &mut SeedWriter, seed: &mut u64) {
    let orchard = build_bundle(
        BundleSpec {
            version: BundleVersion::orchard_v3(),
            flag_byte: 0b011,
            value_balance: 500,
        },
        next_seed(seed),
    );
    let ironwood = build_bundle(
        BundleSpec {
            version: BundleVersion::ironwood_v3(),
            flag_byte: 0b111,
            value_balance: -500,
        },
        next_seed(seed),
    );
    let bundles = ShieldedBundles {
        orchard: Some(orchard),
        ironwood: Some(ironwood),
        ..Default::default()
    };
    writer.emit_opt(build_shielded_v7_tx(bundles, 4_726_600), "shielded_both");
}

fn emit_shielded_seeds(writer: &mut SeedWriter) {
    emit_sapling_seeds(writer);
    let mut seed: u64 = 100;
    emit_orchard_grid(writer, &mut seed);
    emit_ironwood_grid(writer, &mut seed);
    emit_dual_shielded_seed(writer, &mut seed);
}

fn main() -> ExitCode {
    let root = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "nu8_seeds".to_string());
    let mut writer = SeedWriter::new(format!("{root}/v7_transaction_fuzz"));

    let net = Network::new_default_testnet();
    let key = TransparentSigningKey::from_secret_bytes([0x01; 32]).expect("a valid secret key");
    let addr = key.address(net.kind());

    emit_coinbase_seeds(&mut writer, &net, addr);
    emit_transparent_seeds(&mut writer, &net, &key);
    emit_pq_seeds(&mut writer, addr);
    emit_shielded_seeds(&mut writer);

    println!(
        "wrote {} seeds to {} ({} skipped)",
        writer.written, writer.out_dir, writer.skipped
    );

    write_seeds(&root, "nu8_pq_address_fuzz", nu8_pq_address::seed_inputs());
    write_seeds(&root, "nu8_pq_spend_fuzz", nu8_pq_spend::seed_inputs());

    // The freeze target takes a header, then a transaction: reuse the V7 seeds.
    let mut v7_seeds: Vec<_> = fs::read_dir(&writer.out_dir)
        .expect("read the V7 seeds")
        .map(|entry| entry.expect("a directory entry").path())
        .collect();
    v7_seeds.sort();
    write_seeds(
        &root,
        "nu8_freeze_and_rules_fuzz",
        v7_seeds.iter().enumerate().map(|(index, path)| {
            nu8_freeze::seed_inputs(&fs::read(path).expect("read a V7 seed"), index)
        }),
    );

    if writer.skipped != 0 {
        eprintln!("seed generation incomplete: fix skipped candidates before using corpus");
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
