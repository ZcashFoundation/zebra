# Securing the RPC Server

Zebra's JSON-RPC server is disabled by default. When you enable it by setting
`rpc.listen_addr`, cookie authentication is on by default.

## Which option to use

- **Running a node on your own machine:** keep cookie authentication on. It is
  intended as a safe default for hobbyists: it needs no setup, and it protects the
  node from web pages and from other users on the machine.
- **Running a production deployment:** use static credentials, or no
  authentication, and restrict access to the RPC port with proper protections such
  as firewalls and private networks. The cookie changes each time Zebra restarts and
  clients must read it from a file, which is hard to manage across services and
  machines.

Static credentials don't replace network protections. Without authentication, those
protections are the only thing that keeps attackers from controlling your node.

## Authentication options

| Option             | Configuration                                            | Use it when                                                                                   |
| ------------------ | -------------------------------------------------------- | --------------------------------------------------------------------------------------------- |
| Cookie (default)   | `enable_cookie_auth = true`                              | You run a node on your own machine                                                            |
| Static credentials | `rpc_user` with `rpc_password_file` or `rpc_password`    | Production deployments, behind network protections                                            |
| None               | `enable_cookie_auth = false`, without static credentials | Production deployments, [only behind network protections](#before-you-disable-authentication) |

### Cookie

Zebra writes a new random cookie to `<cookie_dir>/.cookie` each time the RPC
server starts, and deletes it at shutdown. `rpc.cookie_dir` defaults to Zebra's
cache directory. The file contains a username and password, separated by a colon,
which clients send using HTTP Basic authentication.

### Static credentials

Static credentials are a fixed username and password that survive restarts. They
need Zebra 7.2.0 or later.

```toml
[rpc]
listen_addr = "127.0.0.1:8232"
rpc_user = "zebra"
rpc_password_file = "/path/to/rpc_password"
```

- `rpc_user` is required, and can't contain a colon.
- `rpc_password_file` is the path to a file that contains the password. Zebra
  reads it once at startup and ignores trailing line endings.
- `rpc_password` sets the password directly in the config file. Prefer
  `rpc_password_file`, which takes precedence if you set both.

Zebra exits at startup if the username or password is missing or empty.
When static credentials are set, Zebra ignores `enable_cookie_auth` and doesn't
write a cookie.

You can also set `ZEBRA_RPC__RPC_USER` and `ZEBRA_RPC__RPC_PASSWORD_FILE` as
environment variables. Zebra rejects `ZEBRA_RPC__RPC_PASSWORD`.

Use a long, randomly generated password. Make the password file readable only by
the user running Zebra (for example, mode `0400`), and do the same for the config
file if it contains `rpc_password`.

Give clients the same credentials: for example, `rpcuser` and `rpcpassword` for
`zcash-cli` and `lightwalletd`. To change the password, restart Zebra and update
the clients at the same time.

### Encrypt remote connections

The JSON-RPC server uses plain HTTP, so both cookie and static credentials are
sent unencrypted with every request. If clients connect from another machine, use
a reverse proxy that terminates TLS, or an encrypted tunnel. Keep Zebra's listener
on a loopback or private address, so that remote clients can only reach it through
the proxy or tunnel.

## Before you disable authentication

Setting `enable_cookie_auth = false` without configuring
[static credentials](#static-credentials) lets anything that can
connect to the RPC port call every RPC method. That includes methods that change
your node's state: for example, `invalidateblock` can make your node reject
valid blocks and leave the best chain.

Only disable authentication on a dedicated machine where network protections
control who can reach the RPC port. If your clients support static credentials,
prefer those. If you disable authentication:

- **Restrict who can connect.** Listen on `127.0.0.1`, or on a private network
  that only trusted clients can reach. Use a firewall to allow only those clients.
  Never expose the port to the internet or to a shared network.
- **Check published container ports.** Docker's `-p 8232:8232` publishes the port
  on every host interface. Use `-p 127.0.0.1:8232:8232`, or don't publish the
  port if only other containers need it.
- **Trust everything on the host.** Any local user or process can connect to a
  loopback port.
- **Don't use a web browser on that machine.** See below.

## Don't browse the web on a node without RPC authentication

**Do not use a web browser on a machine that runs Zebra with RPC authentication
disabled, or on any other machine that can reach its RPC port.**

Listening on `127.0.0.1` does not protect you from this. A web page runs its
scripts inside your browser, so its requests come from your own machine. Any
page you visit, including an ad or a compromised site, can send commands to an
unauthenticated RPC server. The browser's same-origin policy usually stops the
page from reading the response, but it doesn't stop the command from running.

With authentication on, Zebra rejects these requests, because the page doesn't
know the credentials.

## gRPC servers

Authentication settings apply only to JSON-RPC. The indexer
(`rpc.indexer_listen_addr`) and lightwalletd-compatible
(`rpc.lightwalletd_listen_addr`) gRPC servers have no authentication. Keep them on
a loopback or private address. See
[Security boundaries](./indexers.md#security-boundaries) and
[The port is not protected](./lightwalletd.md#the-port-is-not-protected).

## Reporting vulnerabilities

Attacks that depend on an RPC server being left unprotected are outside the
scope of Zebra's
[security policy](https://github.com/ZcashFoundation/zebra/blob/main/SECURITY.md#scope).
