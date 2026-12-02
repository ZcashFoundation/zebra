//! Build script for zebrad.
//!
//! Turns Zebra version information into build-time environmental variables,
//! so that it can be compiled into `zebrad`, and used in diagnostics.
//!
//! The variables keep the `VERGEN_` names and formats of the `vergen` crate this
//! script used to call, but come straight from Cargo, `rustc -vV` and the `git` CLI.
//!
//! When compiling the `lightwalletd` gRPC tests, also builds a gRPC client
//! Rust API for `lightwalletd`.

use std::{env, path::Path, process::Command};

/// Process entry point for `zebrad`'s build script
#[allow(clippy::print_stderr)]
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    emit_cargo_metadata();
    emit_rustc_metadata();

    // Get git information. This is used by e.g. ZebradApp::register_components()
    // to log the commit hash
    if let Err(e) = emit_git_metadata() {
        // The most common failure here is due to a missing `.git` directory,
        // e.g., when building from `cargo install zebrad`. We simply
        // proceed with the build.
        // Note that this won't be printed unless in cargo very verbose mode (-vv).
        // We could emit a build warning, but that might scare users.
        println!("git error in build script: skipping git env vars: {e}");
    }

    #[cfg(feature = "lightwalletd-grpc-tests")]
    tonic_prost_build::configure()
        .build_client(true)
        .build_server(false)
        .compile_protos(
            &["tests/common/lightwalletd/proto/service.proto"],
            &["tests/common/lightwalletd/proto"],
        )
        .expect("Failed to generate lightwalletd gRPC files");
}

/// Emits the enabled features, target triple, optimization level and debug setting.
fn emit_cargo_metadata() {
    let mut features: Vec<_> = env::vars()
        .filter_map(|(name, _)| name.strip_prefix("CARGO_FEATURE_").map(str::to_lowercase))
        .collect();
    features.sort_unstable();

    emit_env("VERGEN_CARGO_FEATURES", features.join(","));
    emit_env("VERGEN_CARGO_TARGET_TRIPLE", required_env("TARGET"));
    emit_env("VERGEN_CARGO_OPT_LEVEL", required_env("OPT_LEVEL"));
    emit_env("VERGEN_CARGO_DEBUG", required_env("DEBUG"));
}

/// Emits the compiler version and release date, from `rustc -vV`.
fn emit_rustc_metadata() {
    let rustc = env::var_os("RUSTC").expect("Cargo sets RUSTC for build scripts");
    let output = Command::new(rustc)
        .arg("-vV")
        .output()
        .expect("rustc must run to compile zebrad");
    assert!(output.status.success(), "rustc -vV must succeed");

    let version = String::from_utf8(output.stdout).expect("rustc -vV output is UTF-8");
    emit_env("VERGEN_RUSTC_SEMVER", rustc_field(&version, "release"));
    emit_env(
        "VERGEN_RUSTC_COMMIT_DATE",
        rustc_field(&version, "commit-date"),
    );
}

/// Emits the branch, short commit hash, commit timestamp and `git describe` output.
fn emit_git_metadata() -> Result<(), String> {
    if git(&["rev-parse", "--is-inside-work-tree"])? != "true" {
        return Err("not inside a git worktree".to_string());
    }

    // Rebuild when the checked-out commit changes, including commits to packed branch refs.
    // `--git-path` also resolves these paths correctly inside linked worktrees.
    rerun_if_exists(&git(&["rev-parse", "--git-path", "HEAD"])?);
    rerun_if_exists(&git(&["rev-parse", "--git-path", "logs/HEAD"])?);
    if let Ok(reference) = git(&["symbolic-ref", "HEAD"]) {
        rerun_if_exists(&git(&["rev-parse", "--git-path", &reference])?);
    }

    let branch = git(&["rev-parse", "--abbrev-ref", "HEAD"])?;
    let sha = git(&["rev-parse", "--short=7", "HEAD"])?;
    let commit_time = git(&["log", "-1", "--format=%ct"])?;
    let describe = git(&[
        "describe",
        "--always",
        "--tags",
        "--dirty",
        "--abbrev=7",
        "--match",
        "v*.*.*",
    ])?;

    emit_env("VERGEN_GIT_BRANCH", branch);
    emit_env("VERGEN_GIT_SHA", sha);
    emit_env("VERGEN_GIT_COMMIT_TIMESTAMP", utc_timestamp(&commit_time)?);
    emit_env("VERGEN_GIT_DESCRIBE", describe);

    Ok(())
}

/// Runs `git` with `args` and returns its trimmed output.
fn git(args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .map_err(|e| format!("could not run git: {e}"))?;

    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Formats Unix seconds as `YYYY-MM-DDTHH:MM:SS.000000000Z`, the format `vergen` used.
fn utc_timestamp(unix_seconds: &str) -> Result<String, String> {
    let seconds: i64 = unix_seconds
        .parse()
        .map_err(|e| format!("invalid commit time {unix_seconds:?}: {e}"))?;
    let (year, month, day) = civil_from_days(seconds.div_euclid(86_400));
    let time = seconds.rem_euclid(86_400);

    Ok(format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.000000000Z",
        time / 3_600,
        time % 3_600 / 60,
        time % 60,
    ))
}

/// Converts days since 1970-01-01 to a proleptic Gregorian (year, month, day).
///
/// <https://howardhinnant.github.io/date_algorithms.html#civil_from_days>
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);

    (year, month, day)
}

/// Returns the value of `field` in `rustc -vV` output.
fn rustc_field<'a>(version: &'a str, field: &str) -> &'a str {
    version
        .lines()
        .find_map(|line| line.strip_prefix(field)?.strip_prefix(": "))
        .unwrap_or_else(|| panic!("rustc -vV output has no {field} field"))
}

fn required_env(name: &str) -> String {
    env::var(name).unwrap_or_else(|_| panic!("Cargo sets {name} for build scripts"))
}

fn rerun_if_exists(path: &str) {
    if Path::new(path).exists() {
        println!("cargo:rerun-if-changed={path}");
    }
}

fn emit_env(name: &str, value: impl AsRef<str>) {
    println!("cargo:rustc-env={name}={}", value.as_ref());
}
