# Running Zebra

You can run Zebra as a backend for [`lightwalletd`][lwd], or a [mining][mining] pool.

[lwd]: <https://zebra.zfnd.org/user/lightwalletd.html>
[mining]: <https://zebra.zfnd.org/user/mining.html>

For Kubernetes and load balancer integrations, Zebra provides simple [HTTP
health endpoints](./health.md).

A first sync from genesis takes days on Mainnet. To start from a recent
height instead, see [Syncing from a State Snapshot](./snapshots.md).

## Optional Configs & Features

Zebra supports a variety of optional features which you can enable and configure
manually.

### Initializing Configuration File

The command below generates a `zebrad.toml` config file at the default location
for config files on GNU/Linux. The locations for other operating systems are
documented in the [dirs crate documentation][config-locations].

```console
zebrad generate -o ~/.config/zebrad.toml
```

The generated config file contains Zebra's default options, which take place if
no config is present. The contents of the config file is a TOML encoding of the
internal config structure. Optional options that are unset by default are listed
as commented-out examples with a short description, so you can uncomment and
edit the ones you need. All config options are documented
in the [ZebradConfig documentation][config-options].

[config-options]: https://docs.rs/zebrad/latest/zebrad/config/struct.ZebradConfig.html
[config-locations]: https://docs.rs/dirs/latest/dirs/fn.preference_dir.html

### Reconnecting to Peers After a Restart

The [peer cache](./requirements.md#network-requirements-and-ports) helps Zebra reconnect
when DNS seeders are unavailable. Zebra saves up to 75 addresses per network.
Only outbound peers that replied directly in the last three hours can enter
the cache. If none qualify, Zebra keeps the previous file.

When fewer than 75 peers qualify, Zebra keeps older addresses in the remaining
slots. These fallbacks can survive multiple restarts. Zebra lists them below
`# fallback` in the same `.peers` file. The file contains no timestamps.
Zebra 8.0.0 skips the marker and can still use every address.

### Configuring Progress Bars

Configure `tracing.progress_bar` in your `zebrad.toml` to show key metrics in
the terminal using progress bars. Progress bars are included in default release
builds. When progress bars are active, Zebra automatically sends logs to a file.
Note that there is a known issue where [progress bar estimates become extremely
large][1]. The `progress_bar = "summary"` config shows a few key metrics, and
`detailed` shows all available metrics.

[1]: https://github.com/console-rs/indicatif/issues/556

### Custom Build Features

Zebra release builds include several features by default:

- `progress-bar` for terminal progress bars (see above)
- `prometheus` for [Prometheus metrics](https://zebra.zfnd.org/user/metrics.html)
- `sentry` for [Sentry monitoring](https://zebra.zfnd.org/user/tracing.html#sentry-production-monitoring)
- `opentelemetry` for [OpenTelemetry trace export](https://zebra.zfnd.org/user/tracing.html#opentelemetry-export)

Additional [Cargo features](https://doc.rust-lang.org/cargo/reference/features.html#command-line-feature-options) that require explicit enabling:

- `internal-miner` for [Regtest internal mining](https://zebra.zfnd.org/user/regtest.html)

You can combine multiple features by listing them as parameters of the
`--features` flag:

```sh
cargo install --features="<feature1> <feature2> ..." ...
```

The full list of all features is in [the API
documentation](https://docs.rs/zebrad/latest/zebrad/index.html#zebra-feature-flags).
Some debugging and monitoring features are disabled in release builds to
increase performance.

## Return Codes

- `0`: Application exited successfully
- `1`: Application exited unsuccessfully
- `2`: Application crashed
- `zebrad` may also return platform-dependent codes.
