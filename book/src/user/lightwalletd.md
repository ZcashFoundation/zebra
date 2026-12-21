# Running lightwalletd with zebra

Zebra's RPC methods can support a lightwalletd service backed by zebrad. We
recommend using
[zcash/lightwalletd](https://github.com/zcash/lightwalletd) because we
use it in testing. Other `lightwalletd` forks have limited support, see the
[Sync lightwalletd](#sync-lightwalletd) section for more info.

> [!NOTE]
> You can also use `docker` to run lightwalletd with zebra. Please see our [docker documentation](./docker.md#running-zebra-with-lightwalletd) for more information.

Contents:

- [Running lightwalletd with zebra](#running-lightwalletd-with-zebra)
  - [Configure zebra for lightwalletd](#configure-zebra-for-lightwalletd)
    - [JSON-RPC](#json-rpc)
  - [Sync Zebra](#sync-zebra)
  - [Download and build lightwalletd](#download-and-build-lightwalletd)
  - [Sync lightwalletd](#sync-lightwalletd)
  - [Run tests](#run-tests)
  - [Connect a wallet to lightwalletd](#connect-a-wallet-to-lightwalletd)
    - [Download and build the cli-wallet](#download-and-build-the-cli-wallet)
    - [Run the wallet](#run-the-wallet)
  - [Experimental: serving light clients directly from Zebra](#experimental-serving-light-clients-directly-from-zebra)
    - [The port is not protected](#the-port-is-not-protected)
    - [Do not run it on a user's machine](#do-not-run-it-on-a-users-machine)
    - [Serving mobile wallets through a TLS proxy](#serving-mobile-wallets-through-a-tls-proxy)
    - [What has not been verified](#what-has-not-been-verified)

## Configure zebra for lightwalletd

[#configure-zebra-for-lightwalletd]: #configure-zebra-for-lightwalletd

We need a zebra configuration file. First, we create a file with the default settings:

```console
zebrad generate -o ~/.config/zebrad.toml
```

The above command places the generated `zebrad.toml` config file in the default preferences directory of Linux. For other OSes default locations [see here](https://docs.rs/dirs/latest/dirs/fn.preference_dir.html).

Tweak the following option in order to prepare for lightwalletd setup.

### JSON-RPC

[#rpc-section]: #json-rpc

We need to configure Zebra to behave as an RPC endpoint. The standard RPC port
for Zebra is:

- `8232` for Mainnet, and
- `18232` for Testnet.

Starting with Zebra v2.0.0, a cookie authentication method like the one used by the `zcashd` node is enabled by default for the RPC server. For lightwalletd, configure [static credentials](./rpc-security.md#static-credentials) when supported by your Zebra build. Set matching `rpcuser` and `rpcpassword` values in lightwalletd's protected `zcash.conf`. The loopback-only example below is for Zebra 7.1.0 on a trusted host.

For example, to use Zebra as a `lightwalletd` backend on Mainnet, give it this
`~/.config/zebrad.toml`:

```toml
[rpc]
# listen for RPC queries on localhost
listen_addr = '127.0.0.1:8232'

# disable cookie auth
enable_cookie_auth = false
```

**WARNING:** Without authentication, anything that can reach the RPC port can control your node, including web pages open in a browser on the same machine. Use this config only on a dedicated host where you don't use a web browser. See [Securing the RPC Server](./rpc-security.md).

**WARNING:** This config allows multiple Zebra instances to share the same RPC port.
See the [RPC config documentation](https://docs.rs/zebra-rpc/latest/zebra_rpc/config/rpc/struct.Config.html) for details.

## Sync Zebra

[#sync-zebra]: #sync-zebra

With the configuration in place you can start synchronizing Zebra with the Zcash blockchain. This may take a while depending on your hardware.

```console
zebrad start
```

Zebra will display information about sync process:

```console
...
zebrad::commands::start: estimated progress to chain tip sync_percent=10.783 %
...
```

Until eventually it will get there:

```console
...
zebrad::commands::start: finished initial sync to chain tip, using gossiped blocks sync_percent=100.000 %
...
```

You can interrupt the process at any time with `ctrl-c` and Zebra will resume the next time at around the block you were downloading when stopping the process.

When deploying for production infrastructure, the above command can be run as a service or daemon.

For implementing zebra as a service please see the [zebrad systemd service file](https://github.com/ZcashFoundation/zebra/blob/main/zebrad/systemd/zebrad.service).

## Download and build lightwalletd

[#download-and-build-lightwalletd]: #download-and-build-lightwalletd

While you synchronize Zebra you can install [lightwalletd](https://github.com/zcash/lightwalletd).

Before installing, you need to have `go` in place. Please visit the [go install page](https://go.dev/doc/install) with download and installation instructions.

With go installed and in your path, download and install lightwalletd:

```console
git clone https://github.com/zcash/lightwalletd
cd lightwalletd
make
make install
```

If everything went good you should have a `lightwalletd` binary in `~/go/bin/`.

## Sync lightwalletd

[#sync-lightwalletd]: (#sync-lightwalletd)

Please make sure you have zebrad running (with RPC endpoint and up to date blockchain) to synchronize lightwalletd.

- `lightwalletd` requires a `zcash.conf` file, however this file can be empty if you are using the default Zebra rpc endpoint (`127.0.0.1:8232`) and the `zcash/lightwalletd` fork.
  - Some `lightwalletd` forks also require a `rpcuser` and `rpcpassword`, which Zebra ignores when authentication is disabled
  - When using a non-default port, use `rpcport=28232` and `rpcbind=127.0.0.1`
  - When using testnet, use `testnet=1`

- For production setups `lightwalletd` requires a `cert.pem`. For more information on how to do this please [see here](https://github.com/zcash/lightwalletd#production-usage).

- `lightwalletd` can run without the certificate (with the `--no-tls-very-insecure` flag) however this is not recommended for production environments.

With the cert in `./` and an empty `zcash.conf` we can start the sync with:

```console
lightwalletd --zcash-conf-path ~/.config/zcash.conf --data-dir ~/.cache/lightwalletd --log-file /dev/stdout
```

By default lightwalletd service will listen on `127.0.0.1:9067`

Lightwalletd will do its own synchronization, while it is doing you will see messages as:

```json
{"app":"lightwalletd","level":"info","msg":"Ingestor adding block to cache: 748000","time":"..."}
{"app":"lightwalletd","level":"info","msg":"Ingestor adding block to cache: 749540","time":"..."}
{"app":"lightwalletd","level":"info","msg":"Ingestor adding block to cache: 751074","time":"..."}
```

Wait until lightwalletd is in sync before connecting any wallet into it. You will know when it is in sync as those messages will not be displayed anymore.

## Run tests

[#run-tests]: (#run-tests)

The Zebra team created tests for the interaction of `zebrad` and `lightwalletd`.

To run all the Zebra `lightwalletd` tests:

1. install `lightwalletd`
2. install `protoc`
3. build Zebra with `--features=lightwalletd-grpc-tests`

See the [zebrad test entry point](https://github.com/ZcashFoundation/zebra/blob/main/zebrad/tests/main.rs) for the current test categories and commands. When running tests that use a cached lightwalletd state, the test harness will use a platform default cache directory (for example, `~/.cache/lwd` on Linux) unless overridden via the `LWD_CACHE_DIR` environment variable.

## Connect a wallet to lightwalletd

[#connect-wallet-to-lightwalletd]: (#connect-wallet-to-lightwalletd)

The final goal is to connect wallets to the lightwalletd service backed by Zebra.

For demo purposes we used [zecwallet-cli](https://github.com/adityapk00/zecwallet-light-cli) with the [adityapk00/lightwalletd](https://github.com/adityapk00/lightwalletd) fork.
We didn't test [zecwallet-cli](https://github.com/adityapk00/zecwallet-light-cli) with [zcash/lightwalletd](https://github.com/zcash/lightwalletd) yet.

Make sure both `zebrad` and `lightwalletd` are running and listening.

### Download and build the cli-wallet

[#download-and-build-the-cli-wallet]: (#download-and-build-the-cli-wallet)

```console
cargo install --locked --git https://github.com/adityapk00/zecwallet-light-cli
```

zecwallet-cli binary will be at `~/.cargo/bin/zecwallet-cli`.

### Run the wallet

[#run-the-wallet]: (#run-the-wallet)

```console
$ zecwallet-cli --server 127.0.0.1:9067
Lightclient connecting to http://127.0.0.1:9067/
{
  "result": "success",
  "latest_block": 1683911,
  "total_blocks_synced": 49476
}
Ready!
(main) Block:1683911 (type 'help') >>
```

## Experimental: serving light clients directly from Zebra

[#experimental-serving-light-clients-directly-from-zebra]: #experimental-serving-light-clients-directly-from-zebra

Everything above runs `lightwalletd` as a separate service in front of Zebra, which is
the supported way to serve light clients.

Zebra can also implement the `CompactTxStreamer` gRPC interface itself, so light clients
connect to Zebra with no `lightwalletd` process in between. This is **experimental**: its
behaviour and configuration may change in any release, including in ways that break
clients, and it has had far less production exposure than `lightwalletd`. Do not depend
on it for a service you operate for others yet: it has not been tested against the
light-client SDKs that mobile wallets are built on (see
[What has not been verified](#what-has-not-been-verified)). Read the caveats below before
enabling it.

It is disabled by default. To enable it, set a listen address:

```toml
[rpc]
lightwalletd_listen_addr = '127.0.0.1:9067'
```

### The port is not protected

[#the-port-is-not-protected]: #the-port-is-not-protected

The gRPC port serves plaintext HTTP/2, with no TLS and no authentication. Zebra will not
terminate TLS for you, and there is no equivalent of the JSON-RPC server's cookie
authentication.

Anyone who can reach the port can query your node's state and submit transactions
through it. Traffic to it is readable and modifiable in transit, which for a light client
means the queries it makes — and therefore which addresses it is interested in — are
visible to anyone on the path.

If you serve clients over a network, put a reverse proxy in front of the port to
terminate TLS, and bind Zebra itself to a loopback or private address so the plaintext
port is not reachable from the internet.

### Do not run it on a user's machine

[#do-not-run-it-on-a-users-machine]: #do-not-run-it-on-a-users-machine

Run the server on infrastructure you operate, not on end users' computers.

A port bound to `127.0.0.1` is not private to the applications you chose to run: any
local process can reach it, and so can a web page loaded in a browser on that machine,
which can make requests to loopback addresses. Since the port has no authentication, a
page the user did not trust can use their node to submit transactions or to learn what
their wallet is querying.

### Serving mobile wallets through a TLS proxy

[#serving-mobile-wallets-through-a-tls-proxy]: #serving-mobile-wallets-through-a-tls-proxy

Mobile light wallets connect to their server over TLS. To serve them from Zebra, bind the
gRPC port to loopback and put a reverse proxy that supports gRPC in front of it:

```toml
[rpc]
lightwalletd_listen_addr = '127.0.0.1:9067'
```

With nginx 1.25.1 or later:

```nginx
server {
    listen 443 ssl;
    http2 on;
    server_name lightwalletd.example.com;

    ssl_certificate     /etc/letsencrypt/live/lightwalletd.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/lightwalletd.example.com/privkey.pem;

    location / {
        grpc_pass grpc://127.0.0.1:9067;
        # Block range and mempool requests are long-lived streams.
        grpc_read_timeout 1h;
        grpc_send_timeout 1h;
    }
}
```

Or with Caddy, which obtains the certificate itself:

```caddyfile
lightwalletd.example.com {
    reverse_proxy h2c://127.0.0.1:9067
}
```

Wallet users then enter `lightwalletd.example.com:443` as a custom server in their
wallet's settings.

### What has not been verified

[#what-has-not-been-verified]: #what-has-not-been-verified

- No light-client SDK or mobile wallet has been tested against this server
  ([#11158](https://github.com/ZcashFoundation/zebra/issues/11158)).
- `Ping` returns `unimplemented`, as it does in `lightwalletd`'s default configuration.
- `GetLightdInfo` leaves `git_commit`, `branch`, `build_date`, `build_user`, and
  `donation_address` empty.
- Compact blocks have an empty `header` field.
