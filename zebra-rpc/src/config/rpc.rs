//! RPC config

use std::{fmt, net::SocketAddr, path::PathBuf};

use serde::{de, Deserialize, Serialize};

use zebra_chain::common::default_cache_dir;

/// The default maximum number of concurrent in-flight HTTP JSON-RPC requests.
///
/// Matches `jsonrpsee`'s default (`100`) as an explicit Zebra setting.
pub const DEFAULT_MAX_CONNECTIONS: u32 = 100;

/// The default maximum number of parked `getblocktemplate` long-poll requests.
///
/// Sized to half of [`DEFAULT_MAX_CONNECTIONS`] so parked long polls cannot starve
/// `submitblock`, `getblockchaininfo`, or wallet/indexer RPCs.
// Safe: `DEFAULT_MAX_CONNECTIONS / 2` is 50, which fits in `usize` on all supported targets.
pub(crate) const DEFAULT_MAX_LONG_POLLS: usize = (DEFAULT_MAX_CONNECTIONS / 2) as usize;

/// A [`String`] whose `Debug` output is redacted, so secrets do not reach the logs.
///
/// Serialization is unaffected. Use [`RedactedString::as_str()`] to read the contents.
#[derive(Clone, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(transparent)]
pub struct RedactedString(String);

impl fmt::Debug for RedactedString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad("[REDACTED]")
    }
}

impl RedactedString {
    /// Returns the secret contents.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<S> From<S> for RedactedString
where
    S: Into<String>,
{
    fn from(value: S) -> Self {
        Self(value.into())
    }
}

/// The error returned when the static RPC credentials in [`Config`] are incomplete or unreadable.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum StaticCredentialsError {
    /// A password is configured without a user.
    #[error("rpc.rpc_password or rpc.rpc_password_file is set, but rpc.rpc_user is missing")]
    MissingUser,

    /// A user is configured without a password.
    #[error("rpc.rpc_user is set, but neither rpc.rpc_password nor rpc.rpc_password_file is")]
    MissingPassword,

    /// The configured user is an empty string.
    #[error("rpc.rpc_user must not be empty")]
    EmptyUser,

    /// The configured user contains a colon, so no HTTP Basic client could send it.
    #[error("rpc.rpc_user must not contain ':', which separates the user from the password in HTTP Basic authentication")]
    UserContainsColon,

    /// The configured or loaded password is an empty string.
    #[error("the RPC password must not be empty")]
    EmptyPassword,

    /// The password file could not be read.
    #[error("reading rpc.rpc_password_file {path}: {source}")]
    ReadPasswordFile {
        /// The configured path.
        path: PathBuf,
        /// The I/O error.
        source: std::io::Error,
    },
}

/// The error returned when [`Config::max_connections`] is zero.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum MaxConnectionsError {
    /// `rpc.max_connections` was set to zero, which would reject every HTTP RPC request.
    #[error("rpc.max_connections must be at least 1")]
    Zero,
}

/// Deserializes [`Config::max_connections`], rejecting `0` during config loading.
fn deserialize_max_connections<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = u32::deserialize(deserializer)?;
    if value == 0 {
        return Err(de::Error::custom(MaxConnectionsError::Zero));
    }
    Ok(value)
}

/// RPC configuration section.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    /// IP address and port for the RPC server.
    ///
    /// Note: The RPC server is disabled by default.
    /// To enable the RPC server, set a listen address in the config:
    /// ```toml
    /// [rpc]
    /// listen_addr = '127.0.0.1:8232'
    /// ```
    ///
    /// The recommended ports for the RPC server are:
    /// - Mainnet: 127.0.0.1:8232
    /// - Testnet: 127.0.0.1:18232
    ///
    /// # Security
    ///
    /// If you bind Zebra's RPC port to a public IP address,
    /// anyone on the internet can send transactions via your node.
    /// They can also query your node's state.
    pub listen_addr: Option<SocketAddr>,

    /// IP address and port for the indexer RPC server.
    ///
    /// Note: The indexer RPC server is disabled by default.
    /// To enable the indexer RPC server, compile `zebrad` with the
    /// `indexer` feature flag and set a listen address in the config:
    /// ```toml
    /// [rpc]
    /// indexer_listen_addr = '127.0.0.1:8230'
    /// ```
    ///
    /// # Security
    ///
    /// The port serves plaintext HTTP/2, with no TLS and no authentication —
    /// JSON-RPC cookie and HTTP Basic authentication do not apply to it.
    /// Anyone who can reach the port can query your node's state, and anyone on
    /// the network path can read or modify the traffic.
    ///
    /// Bind Zebra to a loopback address (`127.0.0.1`) or an isolated private
    /// network interface, and never expose this port to untrusted networks.
    pub indexer_listen_addr: Option<SocketAddr>,

    /// IP address and port for the lightwalletd-compatible gRPC server.
    ///
    /// Note: The lightwalletd gRPC server is disabled by default.
    /// To enable it, set a listen address in the config:
    /// ```toml
    /// [rpc]
    /// lightwalletd_listen_addr = '127.0.0.1:9067'
    /// ```
    ///
    /// This server implements the lightwalletd `CompactTxStreamer` service, so
    /// Zcash light clients can connect directly to Zebra.
    ///
    /// This server is experimental: its behaviour and configuration may change
    /// in any release, including in ways that break clients.
    ///
    /// # Security
    ///
    /// The port serves plaintext HTTP/2, with no TLS and no authentication —
    /// cookie authentication does not apply to it. Anyone who can reach the
    /// port can query your node's state and send transactions through it, and
    /// anyone on the network path can read and modify the traffic, including
    /// the addresses a light client is querying. Terminate TLS in a reverse
    /// proxy, and bind Zebra to a loopback or private address.
    ///
    /// Run this on infrastructure you operate, not on end users' machines: a
    /// loopback port is reachable by any local process, and by web pages
    /// loaded in a browser on that machine.
    pub lightwalletd_listen_addr: Option<SocketAddr>,

    /// The number of threads used to process RPC requests and responses.
    ///
    /// This field is deprecated and could be removed in a future release.
    /// We keep it just for backward compatibility but it actually do nothing.
    /// It was something configurable when the RPC server was based in the jsonrpc-core crate,
    /// not anymore since we migrated to jsonrpsee.
    // TODO: Prefix this field name with an underscore so it's clear that it's now unused, and
    //       use serde(rename) to continue successfully deserializing old configs.
    pub parallel_cpu_threads: usize,

    /// Test-only option that makes Zebra say it is at the chain tip,
    /// no matter what the estimated height or local clock is.
    pub debug_force_finished_sync: bool,

    /// The directory where Zebra stores RPC cookies.
    pub cookie_dir: PathBuf,

    /// Enable cookie-based authentication for RPCs.
    ///
    /// Ignored when static credentials are configured, see [`Self::rpc_user`].
    pub enable_cookie_auth: bool,

    /// Username for static HTTP Basic RPC authentication.
    ///
    /// Must be set together with `rpc_password` or `rpc_password_file`, and must not
    /// contain `:`. When set, every request to `listen_addr` needs these credentials, and
    /// no cookie is written. The indexer and lightwalletd gRPC servers have no authentication.
    ///
    /// # Security
    ///
    /// HTTP Basic authentication sends the password unencrypted with every request.
    pub rpc_user: Option<String>,

    /// Password for static HTTP Basic RPC authentication.
    ///
    /// Prefer `rpc_password_file`, which keeps the secret out of the config file.
    /// It can't be set through an environment variable.
    pub rpc_password: Option<RedactedString>,

    /// Path to a file containing the password for static HTTP Basic RPC authentication.
    ///
    /// Read once at startup with trailing newlines trimmed, so a new password needs a restart.
    /// Takes precedence over `rpc_password`.
    pub rpc_password_file: Option<PathBuf>,

    /// The maximum size of the response body in bytes.
    pub max_response_body_size: u32,

    /// The maximum number of concurrent in-flight HTTP JSON-RPC requests on `listen_addr`.
    ///
    /// Requests past this limit receive HTTP `429 Too Many Requests`. Does not apply to
    /// `indexer_listen_addr` or `lightwalletd_listen_addr`. Must be at least `1`.
    ///
    /// At most `max_connections / 2` requests (`50` at the default `100`) may wait in
    /// `getblocktemplate` long polling at once, reserving the remaining capacity for
    /// `submitblock`, `getblockchaininfo`, and other RPCs. Excess long polls receive the
    /// retryable JSON-RPC error `-32009` (`Server is busy`).
    ///
    /// At `max_connections = 1`, no long poll may wait: a long poll for the current template
    /// receives `-32009`, while plain requests and long polls with an outdated `longpollid` still
    /// receive the current template.
    #[serde(deserialize_with = "deserialize_max_connections")]
    pub max_connections: u32,
}

impl Config {
    /// Validates [`Self::max_connections`], returning [`MaxConnectionsError::Zero`] if it is `0`.
    pub(crate) fn validate_max_connections(&self) -> Result<u32, MaxConnectionsError> {
        if self.max_connections == 0 {
            return Err(MaxConnectionsError::Zero);
        }
        Ok(self.max_connections)
    }

    /// Returns the maximum number of parked `getblocktemplate` long-poll requests allowed at once.
    pub(crate) fn max_long_polls(&self) -> usize {
        usize::try_from(self.max_connections / 2)
            .expect("u32 fits in usize on all supported 32-bit and 64-bit targets")
    }

    /// Returns `true` if any static credential field is set.
    pub(crate) fn uses_static_auth(&self) -> bool {
        self.rpc_user.is_some() || self.rpc_password.is_some() || self.rpc_password_file.is_some()
    }

    /// Returns the static user and password, `None` if they are not configured,
    /// or an error if the configuration is partial or the password file is unreadable.
    pub(crate) fn static_credentials(
        &self,
    ) -> Result<Option<(String, RedactedString)>, StaticCredentialsError> {
        if !self.uses_static_auth() {
            return Ok(None);
        }

        let user = self
            .rpc_user
            .clone()
            .ok_or(StaticCredentialsError::MissingUser)?;
        if user.is_empty() {
            return Err(StaticCredentialsError::EmptyUser);
        }
        if user.contains(':') {
            return Err(StaticCredentialsError::UserContainsColon);
        }

        let password = match (&self.rpc_password_file, &self.rpc_password) {
            (Some(path), _) => {
                let contents = std::fs::read_to_string(path).map_err(|source| {
                    StaticCredentialsError::ReadPasswordFile {
                        path: path.clone(),
                        source,
                    }
                })?;
                RedactedString::from(contents.trim_end_matches(['\r', '\n']))
            }
            (None, Some(password)) => password.clone(),
            (None, None) => return Err(StaticCredentialsError::MissingPassword),
        };
        if password.as_str().is_empty() {
            return Err(StaticCredentialsError::EmptyPassword);
        }

        Ok(Some((user, password)))
    }
}

// This impl isn't derivable because it depends on features.
#[allow(clippy::derivable_impls)]
impl Default for Config {
    fn default() -> Self {
        Self {
            // Disable RPCs by default.
            listen_addr: None,

            // Disable indexer RPCs by default.
            indexer_listen_addr: None,

            // Disable the lightwalletd gRPC server by default.
            lightwalletd_listen_addr: None,

            // Use multiple threads, because we pause requests during getblocktemplate long polling
            parallel_cpu_threads: 0,

            // Debug options are always off by default.
            debug_force_finished_sync: false,

            // Use the default cache dir for the auth cookie.
            cookie_dir: default_cache_dir(),

            // Enable cookie-based authentication by default.
            enable_cookie_auth: true,

            rpc_user: None,
            rpc_password: None,
            rpc_password_file: None,

            // 50 MiB
            max_response_body_size: 52_428_800,

            // Match jsonrpsee's default explicitly so Zebra owns the connection bound.
            max_connections: DEFAULT_MAX_CONNECTIONS,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::{
        Config, MaxConnectionsError, RedactedString, StaticCredentialsError,
        DEFAULT_MAX_CONNECTIONS,
    };

    fn config_with(user: Option<&str>, password: Option<&str>) -> Config {
        Config {
            rpc_user: user.map(str::to_string),
            rpc_password: password.map(RedactedString::from),
            ..Config::default()
        }
    }

    #[test]
    fn static_credentials_from_config_password() {
        let config = config_with(Some("user"), Some("hunter2"));
        assert_eq!(
            config.static_credentials().unwrap(),
            Some(("user".to_string(), RedactedString::from("hunter2")))
        );
    }

    /// Zebra logs the whole config at startup, so the password must never appear in it.
    #[test]
    fn config_debug_does_not_contain_rpc_password() {
        let config = config_with(Some("user"), Some("hunter2"));
        let debug = format!("{config:?}");
        assert!(!debug.contains("hunter2"), "{debug}");
        assert!(debug.contains("[REDACTED]"), "{debug}");
    }

    #[test]
    fn static_credentials_reject_partial_config() {
        let cases = [
            ("user without password", Some("user"), None),
            ("password without user", None, Some("hunter2")),
            ("empty user", Some(""), Some("hunter2")),
            ("user with a colon", Some("us:er"), Some("hunter2")),
            ("empty password", Some("user"), Some("")),
        ];

        for (case, user, password) in cases {
            let result = config_with(user, password).static_credentials();
            assert!(result.is_err(), "{case} should be rejected, got {result:?}");
        }
    }

    #[test]
    fn static_credentials_from_password_file_take_precedence_and_trim_newline() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(b"from-file\n").unwrap();

        let config = Config {
            rpc_password_file: Some(file.path().to_path_buf()),
            ..config_with(Some("user"), Some("from-config"))
        };
        assert_eq!(
            config.static_credentials().unwrap(),
            Some(("user".to_string(), RedactedString::from("from-file")))
        );
    }

    #[test]
    fn static_credentials_reject_missing_password_file() {
        let config = Config {
            rpc_password_file: Some("/nonexistent/rpc-password".into()),
            ..config_with(Some("user"), None)
        };
        assert!(matches!(
            config.static_credentials(),
            Err(StaticCredentialsError::ReadPasswordFile { .. })
        ));
    }

    #[test]
    fn max_connections_defaults_and_long_poll_limit() {
        let config = Config::default();
        assert_eq!(config.max_connections, DEFAULT_MAX_CONNECTIONS);
        assert_eq!(config.max_connections, 100);
        assert_eq!(config.max_long_polls(), 50);

        for (max_connections, expected_long_polls) in [(1, 0), (2, 1), (3, 1), (6, 3), (100, 50)] {
            let config = Config {
                max_connections,
                ..Config::default()
            };
            assert_eq!(config.validate_max_connections(), Ok(max_connections));
            assert_eq!(config.max_long_polls(), expected_long_polls);
        }
    }

    #[test]
    fn max_connections_rejects_zero() {
        let zero_config = Config {
            max_connections: 0,
            ..Config::default()
        };
        assert_eq!(
            zero_config.validate_max_connections(),
            Err(MaxConnectionsError::Zero)
        );

        let defaulted: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(defaulted.max_connections, DEFAULT_MAX_CONNECTIONS);

        let explicit: Config = serde_json::from_str(r#"{"max_connections":200}"#).unwrap();
        assert_eq!(explicit.max_connections, 200);
        assert_eq!(explicit.max_long_polls(), 100);

        let err = serde_json::from_str::<Config>(r#"{"max_connections":0}"#)
            .expect_err("zero max_connections must be rejected during deserialization");
        assert!(err.to_string().contains("at least 1"), "{err}");
    }
}
