# Zebra Health Endpoints

`zebrad` can serve two lightweight HTTP endpoints for liveness and readiness checks.
These endpoints are intended for Kubernetes probes and load balancers. They are
disabled by default and can be enabled via configuration.

## Endpoints

- `GET /healthy`
  - `200 OK`: process is up and has at least the configured number of recently
    live peers (default: 1)
  - `503 Service Unavailable`: not enough peers

- `GET /ready`
  - `200 OK`: node is near the network tip, it added its latest block within
    `ready_max_tip_age` (default: 5 minutes), and its block lag is within
    `ready_max_blocks_behind` (default: 2 blocks)
  - `503 Service Unavailable`: insufficient peers, still syncing, tip is too
    old, or lag exceeds threshold

The block lag is how far behind the network tip the node was when it started
waiting for its latest block, but no earlier than `ready_max_tip_age` before
that block arrived. Waiting for the next block doesn't increase it.

A node that stops receiving blocks is reported not ready after
`ready_max_tip_age`. Lower it to detect stalls sooner.

## Configuration

Add a `health` section to your `zebrad.toml`:

```toml
[health]
listen_addr = "0.0.0.0:8080"      # enable server; omit to disable
min_connected_peers = 1            # /healthy threshold
ready_max_blocks_behind = 2        # /ready block lag threshold
ready_max_tip_age = "5m"           # /ready tip age threshold (default: 5 minutes)
enforce_on_test_networks = false   # if false, /ready is always 200 on regtest/testnet
```

Config struct reference: [`components::health::Config`][health_config].

## Kubernetes Probes

Example Deployment probes:

```yaml
livenessProbe:
  httpGet:
    path: /healthy
    port: 8080
  initialDelaySeconds: 10
  periodSeconds: 10
readinessProbe:
  httpGet:
    path: /ready
    port: 8080
  initialDelaySeconds: 10
  periodSeconds: 5
```

## Security

- Endpoints are unauthenticated and return minimal plain text.
- Bind to an internal address and restrict exposure with network policies,
  firewall rules, or Service selectors.
- Each connection serves one request. The server closes connections that don't
  send their request headers within 5 seconds, and serves at most 32 concurrent
  connections and 10,000 requests per 5 seconds. A client that can reach the
  endpoints can still use up these limits and make probes fail.

## Notes

- Adjust thresholds based on your SLA and desired routing behavior.

[health_config]: https://docs.rs/zebrad/latest/zebrad/components/health/struct.Config.html
