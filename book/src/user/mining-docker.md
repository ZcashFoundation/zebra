# Mining with Zebra in Docker

Zebra's [Docker images](https://hub.docker.com/r/zfnd/zebra/tags) can be used
for your mining operations. If you don't have Docker, see the [manual
configuration instructions](https://zebra.zfnd.org/user/mining.html).

Using docker, you can start mining by running:

```bash
docker run -d --name zebra_local \
  -e ZEBRA_MINING__MINER_ADDRESS="t3dvVE3SQEi7kqNzwrfNePxZ1d4hUyztBA1" \
  -e ZEBRA_RPC__LISTEN_ADDR=0.0.0.0:8232 \
  -p 8233:8233 \
  -p 8232:8232 \
  -v zebrad-cache:/home/zebra/.cache/zebra \
  zfnd/zebra:latest
```

This command starts a container on Mainnet and binds the P2P port (8233) and
the RPC port (8232) on your Docker host. The P2P port lets other Zcash nodes
connect to your node. If you want to start generating blocks, you need to let
Zebra sync first.

Note that you must pass the address for your mining rewards via the
`ZEBRA_MINING__MINER_ADDRESS` environment variable when you are starting the
container, as we did with the ZF funding stream address above. The address we
used starts with the prefix `t3`, meaning it is a Mainnet P2SH address. Please
remember to set your own address for the rewards.

If you'd rather run a complete mining setup with a single command, the
repository also ships a ready-made compose stack in
[`docker/mining/`](https://github.com/ZcashFoundation/zebra/tree/main/docker/mining)
that starts Zebra together with a mining pool and miner.

Instead of listing the environment variables on the command line, you can use
Docker's `--env-file` flag to specify a file containing the variables. You can
find more info here
<https://docs.docker.com/engine/reference/commandline/run/#env>.

If you don't want to set any environment variables, you can edit the
`docker/default-zebra-config.toml` file, and pass it to Zebra before starting
the container. There's an example in `docker/docker-compose.yml` of how to do
that.

If you want to mine on Testnet, you need to set the `ZEBRA_NETWORK__NETWORK` environment
variable to `Testnet` and use a Testnet address for the rewards. For example,
running

```bash
docker run -d --name zebra_local \
  -e ZEBRA_NETWORK__NETWORK="Testnet" \
  -e ZEBRA_MINING__MINER_ADDRESS="t27eWDgjFYJGVXmzrXeVjnb5J3uXDM9xH9v" \
  -e ZEBRA_RPC__LISTEN_ADDR=0.0.0.0:18232 \
  -p 18233:18233 \
  -p 18232:18232 \
  -v zebrad-cache:/home/zebra/.cache/zebra \
  zfnd/zebra:latest
```

will start a container on Testnet and bind the P2P port (18233) and the RPC port
(18232) on your Docker host. Notice that we also used a different rewards
address. It starts with the prefix `t2`, indicating that it is a Testnet
address. A Mainnet address would prevent Zebra from starting on Testnet, and
conversely, a Testnet address would prevent Zebra from starting on Mainnet.

To connect to the RPC port, you will need the contents of the [cookie
file](https://zebra.zfnd.org/user/mining.html?highlight=cookie#testing-the-setup)
Zebra uses for authentication. By default, it is stored at
`/home/zebra/.cache/zebra/.cookie`. You can print its contents by running

```bash
docker exec -it zebra_local cat /home/zebra/.cache/zebra/.cookie
```

If you want to avoid authentication, you can turn it off by setting

```toml
[rpc]
enable_cookie_auth = false
```

in Zebra's config file before you start the container.

**WARNING:** Without authentication, anything that can reach the RPC port can control your node, including web pages open in a browser on the same machine. The `-p 18232:18232` option above also publishes the port on every host interface, so change it to `-p 127.0.0.1:18232:18232` before you disable authentication, and don't use a web browser on that machine. See [Securing the RPC Server](./rpc-security.md).
