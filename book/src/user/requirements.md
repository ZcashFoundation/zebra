# System Requirements

Zebra has the following hardware requirements.

## Recommended Requirements

- 4 CPU cores
- 16 GB RAM
- 300 GB available disk space
- 100 Mbps network connection, with 300 GB of uploads and downloads per month

## Minimum Hardware Requirements

- 2 CPU cores
- 4 GB RAM
- 300 GB available disk space

[Zebra has successfully run on an Orange Pi Zero 2W with a 512 GB microSD card
without any issues.](https://x.com/Zerodartz/status/1811460885996798159)

## Disk Requirements

Zebra uses around 300 GB for cached Mainnet data, and 10 GB for cached Testnet
data. We expect disk usage to grow over time. Syncing from a
[state snapshot](./snapshots.md) temporarily needs about twice that while the
archive is extracted.

Zebra cleans up its database periodically, and also when you shut it down or
restart it. Changes are committed using RocksDB database transactions. If you
forcibly terminate Zebra, or it panics, any incomplete changes will be rolled
back the next time it starts. So Zebra's state should always be valid, unless
your OS or disk hardware is corrupting data.

## Network Requirements and Ports

Zebra uses the following inbound and outbound TCP ports:

- 8233 on Mainnet
- 18233 on Testnet

If you configure Zebra with a specific
[`listen_addr`](https://docs.rs/zebra-network/latest/zebra_network/config/struct.Config.html#structfield.listen_addr),
it will advertise this address to other nodes for inbound connections. Outbound
connections are required to sync, inbound connections are optional but
recommended. Zebra also needs access to the Zcash DNS seeders, via the OS DNS
resolver (usually port 53).

If Zebra runs in Docker, publish the P2P port with `-p 8233:8233` (Mainnet) or
`-p 18233:18233` (Testnet) so other peers can connect to it. See the
[P2P section of the Docker guide](./docker.md#p2p-networking) for details. If
the node sits behind a firewall or NAT, open the P2P port and consider setting
[`external_addr`](https://docs.rs/zebra-network/latest/zebra_network/config/struct.Config.html#structfield.external_addr)
to your public IP so peers can discover it.

When Zebra has more initial peers than connection slots, it selects peers from
your custom entries in `network.initial_mainnet_peers` or
`network.initial_testnet_peers` first. It fills the remaining slots from the
built-in DNS seeders and the [peer cache](./run.md#reconnecting-to-peers-after-a-restart).

Zebra selects public DNS results and recent responders before older cached
addresses. Within each group, it prefers the network's default P2P port.
All valid addresses stay in the address book. If no outbound connection
succeeds and the cache includes older addresses, the crawler tries any
remaining custom entries, recent responders, and older addresses, in that
order, before retrying failed seeds.

### Typical Mainnet Network Usage

- Initial sync: 300 GB download. As already noted, we expect the initial
  download to grow.
- Ongoing updates: 10 MB - 10 GB upload and download per day, depending on
  user-created transaction size and peer requests.

Zebra needs some peers which have a round-trip latency of 2 seconds or less. If
this is a problem for you, please [open a
ticket.](https://github.com/ZcashFoundation/zebra/issues/new/choose)
