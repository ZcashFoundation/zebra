# Zebra with Docker

The foundation maintains a Docker infrastructure for deploying and testing Zebra.

## Quick Start

To get Zebra quickly up and running, you can use an off-the-rack image from
[Docker Hub](https://hub.docker.com/r/zfnd/zebra/tags):

```shell
docker run -d \
  --name zebra \
  -p 8233:8233 \
  -v zebrad-cache:/home/zebra/.cache/zebra \
  zfnd/zebra
```

The `-p 8233:8233` flag publishes Zebra's P2P port so other Zcash nodes can
connect to yours (use `-p 18233:18233` for Testnet), and `-v` mounts a named
volume so the chain state survives container restarts. To skip the multi-day
initial sync, you can seed that volume from a
[state snapshot](./snapshots.md#docker).

You can also use `docker compose`, which we recommend. First get the repo:

```shell
git clone --depth 1 https://github.com/ZcashFoundation/zebra.git
cd zebra
```

Then run:

```shell
docker compose -f docker/docker-compose.yml up
```

The default compose file already exposes the Mainnet P2P port.

## Custom Images

If you want to use your own images with, for example, some opt-in compilation
features enabled, pass the desired features to the `FEATURES` build argument
and build the image:

```shell
docker build \
  --file docker/Dockerfile \
  --build-arg FEATURES="default-release-binaries internal-miner" \
  --target runtime \
  --tag zebra:local \
  .
```

### Alternatives

See [Building Zebra](https://github.com/ZcashFoundation/zebra#manual-build) for more information.

### Building with Custom Features

Zebra supports various features that can be enabled during build time using the `FEATURES` build argument:

For example, if you'd like to add an extra feature on top of the default release feature set, you'd build it using the following `build-arg`:

> [!IMPORTANT]
> Some optional features need extra runtime services or configuration. Check the
> matching User Guide page for the feature you enable before using the image in
> production.

```shell
# Build with specific features
docker build -f ./docker/Dockerfile --target runtime \
    --build-arg FEATURES="default-release-binaries internal-miner" \
    --tag zebra:custom-features .
```

All available Cargo features are listed at
<https://docs.rs/zebrad/latest/zebrad/index.html#zebra-feature-flags>.

## Startup and permissions

The image starts as `root` so the entrypoint can prepare directories, then drops
privileges and runs `zebrad` as the `zebra` user (UID and GID `10001`).

To start the published Zebra 7.1.0 image directly as UID 10001, bypass its
root-oriented entrypoint and mount a writable cache directory:

```shell
mkdir -p /srv/zebra-cache
chgrp 10001 /srv/zebra-cache
chmod 0770 /srv/zebra-cache
docker run --user 10001:10001 --cap-drop=ALL --entrypoint zebrad \
  -v /srv/zebra-cache:/home/zebra/.cache/zebra \
  zfnd/zebra:7.1.0 start
```

Images with the non-root entrypoint fix can use the default command. The
entrypoint skips ownership changes when started as a non-root user. Each
configured data directory must already be writable by that user or its group.

## Configuring Zebra

Zebra uses [config-rs](https://crates.io/crates/config) to layer configuration from defaults, an optional TOML file, and `ZEBRA_`-prefixed environment variables. When running with Docker, configure Zebra using any of the following (later items override earlier ones):

1. **Provide a specific config file path:** Set the `CONFIG_FILE_PATH` environment variable to point to your config file within the container. The entrypoint will pass it to `zebrad` via `--config`.
2. **Use the default config file:** Mount a config file to `/home/zebra/.config/zebrad.toml` (for example using the `configs:` mapping in `docker-compose.yml`). This file is loaded if `CONFIG_FILE_PATH` is not set.
3. **Use environment variables:** Set `ZEBRA_`-prefixed environment variables to override settings from the config file. Examples: `ZEBRA_NETWORK__NETWORK`, `ZEBRA_RPC__LISTEN_ADDR`, `ZEBRA_RPC__ENABLE_COOKIE_AUTH`, `ZEBRA_RPC__COOKIE_DIR`, `ZEBRA_METRICS__ENDPOINT_ADDR`, `ZEBRA_MINING__MINER_ADDRESS`.

`ZEBRA_NETWORK__INITIAL_MAINNET_PEERS` and `ZEBRA_NETWORK__INITIAL_TESTNET_PEERS` take comma-separated peers with ports, such as `'203.0.113.1:8233,mainnet.seeder.example.com:8233'`. They replace the config file's list, and an empty value means no initial peers.

You can verify your configuration by inspecting Zebra's logs at startup.

### RPC

Zebra's RPC server is disabled by default. Enable and configure it via the TOML configuration file, or configuration environment variables:

- **Using a config file:** Add or uncomment the `[rpc]` section in your `zebrad.toml`. Set `listen_addr` (e.g., `"0.0.0.0:8232"` for Mainnet).
- **Using environment variables:** Set `ZEBRA_RPC__LISTEN_ADDR` (e.g., `0.0.0.0:8232`). To disable cookie auth, set `ZEBRA_RPC__ENABLE_COOKIE_AUTH=false`. To change the cookie directory, set `ZEBRA_RPC__COOKIE_DIR=/path/inside/container`.

See [Securing the RPC Server](./rpc-security.md) for the authentication options and
how to use them safely. The rest of this section covers what is specific to Docker.

#### Reaching the RPC port

Inside a container, `listen_addr` must be `0.0.0.0` for clients outside the
container to connect. Limit who can reach the port using Docker instead:

- Clients on the same user-defined Docker network can reach a container named
  `zebra` at `zebra:8232` without publishing a port.
- For clients on the Docker host, publish the port on host loopback with
  `-p 127.0.0.1:8232:8232`. `-p 8232:8232` publishes it on every host interface.

#### Cookie authentication

Cookie authentication is on by default. In the container, the cookie is typically
at `/home/zebra/.cache/zebra/.cookie`. To view it, run this command, replacing
`<container_name>` with your container's name (`zebra` in the default
`docker-compose.yml`):

```bash
docker exec <container_name> cat /home/zebra/.cache/zebra/.cookie
```

#### Static credentials

To use [static credentials](./rpc-security.md#static-credentials), mount the
password file read-only, for example at `/run/secrets/rpc_password`. The container
user that runs Zebra must be able to read it. Then set these environment variables:

```bash
ZEBRA_RPC__RPC_USER=zebra
ZEBRA_RPC__RPC_PASSWORD_FILE=/run/secrets/rpc_password
```

#### Disabling authentication

Read [Before you disable authentication](./rpc-security.md#before-you-disable-authentication)
first, then set `ZEBRA_RPC__ENABLE_COOKIE_AUTH=false`. Don't publish the RPC port
on every host interface, and don't use a web browser on the Docker host.

### Health Endpoints

Zebra can expose two lightweight HTTP endpoints for liveness and readiness:

- `GET /healthy`: returns `200 OK` when the process is up and has at least the configured number of recently live peers; otherwise `503`.
- `GET /ready`: returns `200 OK` when the node is near the tip and within the configured lag threshold; otherwise `503`.

Enable the endpoints by adding a `[health]` section to your config (see the default Docker config at `docker/default-zebra-config.toml`):

```toml
[health]
listen_addr = "0.0.0.0:8080"
min_connected_peers = 1
ready_max_blocks_behind = 2
enforce_on_test_networks = false
```

To set the same values with environment variables:

- `ZEBRA_HEALTH__LISTEN_ADDR=0.0.0.0:8080`
- `ZEBRA_HEALTH__MIN_CONNECTED_PEERS=1`
- `ZEBRA_HEALTH__READY_MAX_BLOCKS_BEHIND=2`
- `ZEBRA_HEALTH__ENFORCE_ON_TEST_NETWORKS=false`

If you want to expose the endpoints to the host, add a port mapping to your compose file:

```yaml
ports:
  - "8080:8080" # Health endpoints (/healthy, /ready)
```

For Kubernetes, configure liveness and readiness probes against `/healthy` and `/ready` respectively. See the [Health Endpoints](./health.md) page for details.

### P2P Networking

Zebra uses TCP port 8233 on Mainnet and 18233 on Testnet for peer-to-peer connections. When running in Docker, publish this port with `-p` (as shown in the [Quick Start](#quick-start)) so other nodes can connect to yours. Without it, Zebra still syncs via outbound connections but does not accept inbound peers.

If Zebra is behind a NAT, firewall, or load balancer, set `external_addr` so it advertises your public address to peers instead of the internal bind address:

```toml
[network]
external_addr = "203.0.113.42:8233"
```

Or via environment variable:

```shell
-e ZEBRA_NETWORK__EXTERNAL_ADDR=203.0.113.42:8233
```

For reference, the ports Zebra can use are:

| Port  | Protocol | Purpose            | Default  |
|-------|----------|--------------------|----------|
| 8233  | TCP      | P2P (Mainnet)      | Enabled  |
| 18233 | TCP      | P2P (Testnet)      | Enabled  |
| 8232  | TCP      | RPC (Mainnet)      | Disabled |
| 18232 | TCP      | RPC (Testnet)      | Disabled |
| 9999  | TCP      | Prometheus metrics | Disabled |
| 8080  | TCP      | Health endpoints   | Disabled |

## Examples

To make the initial setup of Zebra with other services easier, we provide some
example files for `docker compose`. The following subsections will walk you
through those examples.

### Running Zebra with Lightwalletd

The following command will run Zebra with Lightwalletd:

```shell
docker compose -f docker/docker-compose.lwd.yml up
```

Note that Docker will run Zebra with the RPC server enabled and the cookie
authentication mechanism disabled when running `docker compose -f docker/docker-compose.lwd.yml up`, since Lightwalletd doesn't support cookie authentication. In this
example, the RPC server is configured by setting `ZEBRA_` environment variables
directly in `docker/docker-compose.lwd.yml` (or an accompanying `.env` file).

**WARNING:** This example also publishes the unauthenticated RPC port on every
host interface. Unless you need that, remove the `8232:8232` port mapping, or
change it to `127.0.0.1:8232:8232`. Lightwalletd doesn't use the mapping, because
it connects over the Docker network. See
[Securing the RPC Server](./rpc-security.md).

### Running Zebra with Prometheus and Grafana

The following commands will run Zebra with the observability stack (Prometheus,
Grafana, Jaeger, and AlertManager):

```shell
docker compose -f docker/docker-compose.observability.yml build --no-cache
docker compose -f docker/docker-compose.observability.yml up
```

This builds a local Zebra image with the default release feature set, which now includes OpenTelemetry support, and starts all observability services. Once running:

- Grafana: `http://localhost:3000` (default login: admin/admin)
- Prometheus: `http://localhost:9094`
- Jaeger: `http://localhost:16686`
- Zebra metrics: `http://localhost:9999`

See `docker/observability/README.md` for dashboard setup and configuration.

### Running CI Tests Locally

To run CI tests locally, first set the variables in the `test.env` file to
configure the tests, then run:

```shell
docker-compose -f docker/docker-compose.test.yml up
```
