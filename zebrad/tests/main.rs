//! Zebrad tests.
//!
//! ## Test tiers
//!
//! The top-level module says what a test needs to run. Put a test in the first tier where it
//! can pass:
//!
//! - **`integration::`** runs several Zebra components together on one machine, in process or
//!   as child processes, with no outside network. The `integration::zcashd_compat` tests also need
//!   `zcashd`, so they are ignored by default and run under the `zcashd-compat-*` profiles.
//!   The `integration::lightwalletd` tests need `lightwalletd` on PATH, so they are ignored by
//!   default. PR CI installs it and runs them.
//! - **`live::`** needs public Zcash peers. Each test must finish within 10 minutes.
//! - **`e2e::`** needs a real chain on disk. `e2e::<network>::build::<disk>` tests save a
//!   chain disk, and `e2e::<network>::<disk>` tests start from one.
//!
//! Tests that need only one crate live in that crate's `src/**/tests` modules.
//!
//! `live` and `e2e` tests are `#[ignore]`d with a reason, so `cargo test` skips them.
//! Each tier has a Nextest profile whose default filter selects it.
//!
//! ## Running tests
//!
//! ```console
//! # Unit and integration tests:
//! cargo test-integration
//!
//! # Live network tests, which also need `lightwalletd` on PATH:
//! cargo test-live
//!
//! # End-to-end tests that start from one chain disk:
//! cargo test-e2e -E 'test(/^e2e::mainnet::tip::/)'
//! ```
//!
//! These commands are cargo aliases in `.cargo/config.toml`. Every tier builds with the same
//! features, and each alias sets its tier's nextest profile and ignored-test selection.
//!
//! See `docs/decisions/testing/0005-test-architecture-refactor.md` for the tier rules.

#![allow(clippy::unwrap_in_result)]

#[macro_use]
mod common;
mod e2e;
mod integration;
mod live;
