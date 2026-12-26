//! `generate` subcommand - generates a default `zebrad.toml` config.

use crate::config::ZebradConfig;
use abscissa_core::{Command, Runnable};
use clap::Parser;

/// Generate a default `zebrad.toml` configuration
#[derive(Command, Debug, Default, Parser)]
pub struct GenerateCmd {
    /// The file to write the generated config to.
    //
    // TODO: use PathBuf here instead, to support non-UTF-8 paths
    #[clap(
        long,
        short,
        help = "The file to write the generated config to (stdout if unspecified)"
    )]
    output_file: Option<String>,
}

impl Runnable for GenerateCmd {
    /// Start the application.
    #[allow(clippy::print_stdout)]
    fn run(&self) {
        let default_config = ZebradConfig::default();
        let mut output = r"# Default configuration for zebrad.
#
# This file can be used as a skeleton for custom configs.
#
# Unspecified fields use default values. Optional fields are Some(field) if the
# field is present and None if it is absent.
#
# This file is generated as an example using zebrad's current defaults.
# You should set only the config options you want to keep, and delete the rest.
# Optional fields that are unset by default are listed as commented-out
# examples. To set one, uncomment its line and change the example value.
#
# The config format (including a complete list of sections and fields) is
# documented here:
# https://docs.rs/zebrad/latest/zebrad/config/struct.ZebradConfig.html
#
# CONFIGURATION SOURCES (in order of precedence, highest to lowest):
#
# 1. Environment variables with ZEBRA_ prefix (highest precedence)
#    - Format: ZEBRA_SECTION__KEY (double underscore for nested keys)
#    - Examples:
#      - ZEBRA_NETWORK__NETWORK=Testnet
#      - ZEBRA_RPC__LISTEN_ADDR=127.0.0.1:8232
#      - ZEBRA_STATE__CACHE_DIR=/path/to/cache
#      - ZEBRA_TRACING__FILTER=debug
#      - ZEBRA_METRICS__ENDPOINT_ADDR=0.0.0.0:9999
#
# 2. Configuration file (TOML format)
#    - At the path specified via -c flag, e.g. `zebrad -c myconfig.toml start`, or
#    - At the default path in the user's preference directory (platform-dependent, see below)
#
# 3. Hard-coded defaults (lowest precedence)
#
# The user's preference directory and the default path to the `zebrad` config are platform dependent,
# based on `dirs::preference_dir`, see https://docs.rs/dirs/latest/dirs/fn.preference_dir.html :
#
# | Platform | Value                                 | Example                                        |
# | -------- | ------------------------------------- | ---------------------------------------------- |
# | Linux    | `$XDG_CONFIG_HOME` or `$HOME/.config` | `/home/alice/.config/zebrad.toml`              |
# | macOS    | `$HOME/Library/Preferences`           | `/Users/Alice/Library/Preferences/zebrad.toml` |
# | Windows  | `{FOLDERID_RoamingAppData}`           | `C:\Users\Alice\AppData\Local\zebrad.toml`     |

"
        .to_owned();

        output += &config_body(&default_config, Examples::Commented);
        match self.output_file {
            Some(ref output_file) => {
                use std::{fs::File, io::Write};
                File::create(output_file)
                    .expect("must be able to open output file")
                    .write_all(output.as_bytes())
                    .expect("must be able to write output");
            }
            None => {
                println!("{output}");
            }
        }
    }
}

/// An optional config field that is unset by default, so it is missing from the serialized
/// default config.
///
/// `zebrad generate` writes these fields as commented-out examples, so operators can find
/// every config option in the generated file.
struct OptionalField {
    /// The config section that contains the field.
    section: &'static str,

    /// The field's key in its section.
    key: &'static str,

    /// An example TOML value for the field.
    example: &'static str,

    /// A short description, written as comment lines above the example.
    description: &'static [&'static str],
}

/// Optional fields that are unset by default, in the order they are written in each section.
const OPTIONAL_FIELDS: &[OptionalField] = &[
    OptionalField {
        section: "consensus",
        key: "shielded_pool_freeze_heights",
        example: "{ sapling = 3_500_000 }",
        description: &[
            "Heights from which the Sapling, Orchard or Ironwood pools are frozen.",
            "Set a height only when a freeze announcement asks you to.",
        ],
    },
    OptionalField {
        section: "health",
        key: "listen_addr",
        example: r#""127.0.0.1:8080""#,
        description: &["Address for the health check HTTP server. Disabled when unset."],
    },
    OptionalField {
        section: "mempool",
        key: "debug_enable_at_height",
        example: "0",
        description: &[
            "Always enable the mempool once the best chain tip reaches this height,",
            "regardless of the sync status.",
        ],
    },
    OptionalField {
        section: "mempool",
        key: "reject_shielded_pools",
        example: r#"["sapling"]"#,
        description: &[
            "Shielded pools whose transactions this node won't accept, relay or mine:",
            r#"any of "sapling", "orchard" and "ironwood"."#,
        ],
    },
    OptionalField {
        section: "metrics",
        key: "endpoint_addr",
        example: r#""127.0.0.1:9999""#,
        description: &[
            "Address for the Prometheus metrics endpoint. Disabled when unset.",
            "Needs zebrad built with the `prometheus` feature.",
        ],
    },
    OptionalField {
        section: "mining",
        key: "miner_address",
        example: r#""t1at7nVNsv6taLRrNRvnQdtfLNRDfsGc3Ak""#,
        description: &["Address that receives the miner subsidy and transaction fees."],
    },
    OptionalField {
        section: "mining",
        key: "extra_coinbase_data",
        example: r#""my pool""#,
        description: &["Tag appended to the coinbase data of every block Zebra builds."],
    },
    OptionalField {
        section: "mining",
        key: "miner_memo",
        example: r#""Mined by Zebra""#,
        description: &[
            "Memo for the shielded coinbase output, up to 512 bytes.",
            "Applies only if `miner_address` has a shielded receiver.",
        ],
    },
    OptionalField {
        section: "network",
        key: "external_addr",
        example: r#""203.0.113.1:8233""#,
        description: &[
            "Address advertised to peers, if it differs from `listen_addr`,",
            "for example behind a firewall, load balancer or NAT.",
        ],
    },
    OptionalField {
        section: "notify",
        key: "block_notify_command",
        example: r#""echo %s >> /tmp/zebrad-tips.log""#,
        description: &[
            "Command run when the best chain tip changes, like zcashd's `-blocknotify`.",
            "Every `%s` is replaced with the new tip's block hash.",
        ],
    },
    OptionalField {
        section: "rpc",
        key: "listen_addr",
        example: r#""127.0.0.1:8232""#,
        description: &[
            "Address for the JSON-RPC server. Disabled when unset.",
            "Use 127.0.0.1:8232 on Mainnet or 127.0.0.1:18232 on Testnet.",
            "Don't expose it publicly: anyone who can reach it can query the node and send transactions.",
        ],
    },
    OptionalField {
        section: "rpc",
        key: "indexer_listen_addr",
        example: r#""127.0.0.1:8230""#,
        description: &[
            "Address for the indexer gRPC server. Disabled when unset.",
            "Needs zebrad built with the `indexer` feature. It has no TLS and no authentication.",
        ],
    },
    OptionalField {
        section: "rpc",
        key: "lightwalletd_listen_addr",
        example: r#""127.0.0.1:9067""#,
        description: &[
            "Address for the experimental lightwalletd-compatible gRPC server. Disabled when unset.",
            "It has no TLS and no authentication.",
        ],
    },
    OptionalField {
        section: "rpc",
        key: "rpc_user",
        example: r#""zebra""#,
        description: &[
            "Username for static HTTP Basic RPC authentication, instead of cookie authentication.",
            "Needs `rpc_password` or `rpc_password_file`.",
        ],
    },
    OptionalField {
        section: "rpc",
        key: "rpc_password",
        example: r#""change-me""#,
        description: &["Password for static HTTP Basic RPC authentication."],
    },
    OptionalField {
        section: "rpc",
        key: "rpc_password_file",
        example: r#""/run/secrets/zebra-rpc-password""#,
        description: &[
            "File containing the password for static HTTP Basic RPC authentication.",
            "Takes precedence over `rpc_password`.",
        ],
    },
    OptionalField {
        section: "state",
        key: "debug_stop_at_height",
        example: "1000",
        description: &["Commit blocks up to this height, then exit Zebra."],
    },
    OptionalField {
        section: "state",
        key: "debug_validity_check_interval",
        example: r#""1h""#,
        description: &["Check the state format validity this often while Zebra is running."],
    },
    OptionalField {
        section: "tracing",
        key: "filter",
        example: r#""warn,zebrad=info,zebra_network=debug""#,
        description: &[
            "Tracing filter directives. Defaults to `info` with the `-v` flag, and `warn` without it.",
        ],
    },
    OptionalField {
        section: "tracing",
        key: "endpoint_addr",
        example: r#""127.0.0.1:3000""#,
        description: &[
            "Address for an endpoint that changes the tracing filter at runtime. Disabled when unset.",
            "Needs zebrad built with the `filter-reload` feature.",
        ],
    },
    OptionalField {
        section: "tracing",
        key: "flamegraph",
        example: r#""/path/to/flamegraph""#,
        description: &[
            "Path for a flamegraph of tracing spans. Disabled when unset.",
            "Needs zebrad built with the `flamegraph` feature.",
        ],
    },
    OptionalField {
        section: "tracing",
        key: "progress_bar",
        example: r#""summary""#,
        description: &[
            r#"Show "summary" or "detailed" progress bars, and send logs to the default log file."#,
            "Needs zebrad built with the `progress-bar` feature.",
        ],
    },
    OptionalField {
        section: "tracing",
        key: "log_file",
        example: r#""/path/to/zebrad.log""#,
        description: &["Write logs to this file instead of the terminal."],
    },
    OptionalField {
        section: "tracing",
        key: "opentelemetry_endpoint",
        example: r#""http://localhost:4318""#,
        description: &[
            "OpenTelemetry OTLP HTTP endpoint for distributed tracing. Disabled when unset.",
            "Needs zebrad built with the `opentelemetry` feature.",
        ],
    },
    OptionalField {
        section: "tracing",
        key: "opentelemetry_service_name",
        example: r#""zebra""#,
        description: &[r#"Service name reported to OpenTelemetry. Defaults to "zebra"."#],
    },
    OptionalField {
        section: "tracing",
        key: "opentelemetry_sample_percent",
        example: "10",
        description: &["Percentage of traces exported to OpenTelemetry, from 0 to 100."],
    },
    OptionalField {
        section: "zcashd_compat",
        key: "zcashd_path",
        example: r#""/usr/local/bin/zcashd""#,
        description: &[
            "Path to a local zcashd binary with zcashd-compat support, instead of a download.",
        ],
    },
    OptionalField {
        section: "zcashd_compat",
        key: "zcashd_datadir",
        example: r#""/path/to/zcashd-datadir""#,
        description: &["zcashd datadir. Defaults to a subdirectory of `state.cache_dir`."],
    },
    OptionalField {
        section: "zcashd_compat",
        key: "p2p_connect_addr",
        example: r#""127.0.0.1:8233""#,
        description: &[
            "Zebra P2P address that the supervised zcashd connects to.",
            "Defaults to Zebra's own `network.listen_addr`.",
        ],
    },
];

/// Whether [`config_body`] writes the [`OPTIONAL_FIELDS`] examples as comments.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum Examples {
    /// Comment out the examples, so the config keeps its default values.
    Commented,

    /// Write the examples as config lines, so tests can check that they parse.
    #[cfg(test)]
    Uncommented,
}

/// Returns `config` as TOML, with the [`OPTIONAL_FIELDS`] examples added to their sections.
fn config_body(config: &ZebradConfig, examples: Examples) -> String {
    // this avoids a ValueAfterTable error
    // https://github.com/alexcrichton/toml-rs/issues/145
    let conf = toml::Value::try_from(config).expect("config should be serializable");
    let sections = conf
        .as_table()
        .expect("the config is a struct, so it serializes to a table");

    let mut output = String::new();

    for (name, values) in sections {
        let mut section = toml::Table::new();
        section.insert(name.clone(), values.clone());
        let section =
            toml::to_string_pretty(&section).expect("config section should be serializable");

        // Keys added after a nested table would belong to that table,
        // so the examples go before the first nested table.
        let nested_tables = section
            .find(&format!("\n[{name}."))
            .map_or(section.len(), |newline| newline + 1);
        let (keys, nested_tables) = section.split_at(nested_tables);

        output += keys;

        for field in OPTIONAL_FIELDS.iter().filter(|field| field.section == name) {
            output += "\n";
            for line in field.description {
                output += &format!("# {line}\n");
            }

            let comment = match examples {
                Examples::Commented => "# ",
                #[cfg(test)]
                Examples::Uncommented => "",
            };
            output += &format!("{comment}{} = {}\n", field.key, field.example);
        }

        if !nested_tables.is_empty() {
            output += "\n";
            output += nested_tables;
        }

        output += "\n";
    }

    output.truncate(output.trim_end().len());
    output += "\n";

    output
}

#[cfg(test)]
mod tests;
