# Mining Zcash with zebra

Zebra's RPC methods support miners and mining pools.

Contents:

- [Download Zebra](#download-and-build-zebra)
- [Configure zebra for mining](#configure-zebra-for-mining)
  - [Miner address](#miner-address)
  - [Extra coinbase data](#extra-coinbase-data)
  - [Miner memo](#miner-memo)
  - [Rejected shielded pools](#rejected-shielded-pools)
  - [RPC section](#rpc-section)
- [Running zebra](#running-zebra)
- [Testing the setup](#testing-the-setup)
- [Run a mining pool](#run-a-mining-pool)
- [Miner sentiment polls](#miner-sentiment-polls)

## Download Zebra

[#download-and-build-zebra]: #download-and-build-zebra

The easiest way to run Zebra for mining is with [our docker images](https://zebra.zfnd.org/user/mining-docker.html).

If you have [installed Zebra another way](https://zebra.zfnd.org/user/install.html), follow the
instructions below to start mining:

## Configure zebra for mining

[#configure-zebra-for-mining]: #configure-zebra-for-mining

We need a configuration file. First, we create a file with the default settings:

```console
mkdir -p ~/.config
zebrad generate -o ~/.config/zebrad.toml
```

The above command places the generated `zebrad.toml` config file in the default preferences directory of Linux. For other OSes default locations [see here](https://docs.rs/dirs/latest/dirs/fn.preference_dir.html).

Tweak the following options in order to prepare for mining.

### Miner address

[#miner-address]: #miner-address

A miner address is required. Zebra accepts:

- a transparent `p2pkh` or `p2sh` address,
- a Unified Address, including one with a post-quantum (PQ) receiver (see [Post-quantum payouts](#post-quantum-payouts)), or
- a Sapling shielded address, on a network with no NU8 activation height (see [Sapling payouts](#sapling-payouts)).

```toml
[mining]
miner_address = 't3dvVE3SQEi7kqNzwrfNePxZ1d4hUyztBA1'
```

The above address is the ZF Mainnet funding stream address. It is used here purely as an example.

If `miner_address` is a Unified Address with more than one receiver, Zebra sends the block reward (and the [miner memo](#miner-memo), if set) to a single receiver, preferring Orchard, then Sapling, then transparent or post-quantum — whichever is the first of those present in the address. From NU8, Zebra skips the Sapling receiver. Before NU8, Zebra skips the post-quantum receiver.

For a shielded payout, use a Unified Address with an Orchard receiver: from NU6.3, Zebra pays an Orchard receiver into the Ironwood pool. Otherwise, use a transparent address, or a Unified Address with a transparent receiver.

#### Sapling payouts

[#sapling-payouts]: #sapling-payouts

The draft [ZIP 219](https://zips.z.cash/zip-0219), [Disabling Sapling Pool Deposits](https://github.com/zcash/zips/blob/main/zips/draft-valargroup-sapling-disable-deposits.md), closes the Sapling pool to new value from NU8: from then on, coinbase transactions can't have Sapling outputs, and no transaction can move value into the Sapling pool.

Mainnet activates NU8 at block 3,685,000. If your Mainnet miner address has only a Sapling receiver, configure a transparent or Orchard receiver before restarting with this release.

Once the configured network has an NU8 activation height, Zebra refuses to start when `miner_address` has only a Sapling receiver, because it couldn't pay that address from NU8. Before NU8, a Sapling address and the Sapling receiver of a Unified Address are still paid. On Regtest, `generatetoaddress` returns an error that names ZIP 219 for such an address from the NU8 height.

#### Post-quantum payouts

[#post-quantum-payouts]: #post-quantum-payouts

From NU8, a v7 coinbase transaction can pay a post-quantum (PQ) P2SH receiver ([ZIP 273](https://zips.z.cash/zip-0273)), such as a Bonsai key ([ZIP 274](https://zips.z.cash/zip-0274)), with a PQ output. A Unified Address can hold a PQ receiver, alone or beside an Orchard receiver. Zebra pays the Orchard receiver if the address has one that the coinbase can pay, and otherwise the PQ receiver.

Before NU8, no coinbase transaction can pay a PQ receiver, so `getblocktemplate` returns an error that names ZIP 273 when `miner_address` has no other receiver. Zebra refuses to start with such an address on a network with no NU8 activation height. Zebra also refuses a PQ receiver whose signature scheme isn't Bonsai, the only scheme that the consensus rules define.

Like a transparent coinbase output, a coinbase PQ output can only be spent 100 blocks after its block, and only by a transaction that has no transparent or PQ outputs ([ZIP 248](https://zips.z.cash/zip-0248#pq-transparent-coinbase-outputs)), so the reward must be shielded. Spending it needs a wallet that signs with the Bonsai key.

#### Shielded pool freezes

[#shielded-pool-freezes]: #shielded-pool-freezes

From the freeze height of a [shielded pool freeze](shielded-pool-freeze.md), coinbase transactions can't pay into the frozen pool. The coinbase transaction of a block template skips each `miner_address` receiver in a pool that is frozen at its height, like a receiver in a [rejected pool][#rejected-shielded-pools]. When the frozen pools, alone or with the rejected pools, leave no receiver to pay, `getblocktemplate` returns an error that names them, and Zebra logs a warning at startup with the first height where that happens. A Unified Address with a transparent receiver can always be paid.

### Extra coinbase data

[#extra-coinbase-data]: #extra-coinbase-data

Zebra prepends a `🦓` marker to the coinbase data of every block it builds. Setting `extra_coinbase_data` adds your own tag (such as a pool name) after it, separated by `": "`:

```toml
[mining]
miner_address = 't3dvVE3SQEi7kqNzwrfNePxZ1d4hUyztBA1'
extra_coinbase_data = "/MyPoolName/"
```

How it's used:

- Inserted into the coinbase input script, after the block height, `🦓` marker, and `": "` separator. From NU8, the coinbase is a v7 transaction ([ZIP 248](https://zips.z.cash/zip-0248)) without an input, and its coinbase bundle has the marker, separator, and your data instead.
- Limited to 86 bytes. If exceeded, Zebra refuses to start.
- Optional. If unset, the block still carries the `🦓` marker, just no extra data.

You can confirm the marker is applied by calling `getblocktemplate` and checking the `coinbasetxn.data` field (see [Testing the setup](#testing-the-setup)): after the height bytes (and, from NU8, the block subsidy and the lockbox deposits) you'll see the `🦓` marker (`f0 9f a6 93`), then — if `extra_coinbase_data` is set — the `": "` separator (`3a 20`) and your text.

### Miner memo

[#miner-memo]: #miner-memo

`miner_memo` sets the memo field attached to the miner's shielded reward output. Like `extra_coinbase_data`, it is public: consensus requires shielded coinbase outputs to decrypt with an all-zero outgoing viewing key, so anyone can read the memo.

```toml
[mining]
miner_address = 'u1cymdny2u2vllkx7t5jnelp0kde0dgnwu0jzmggzguxvxj6fe7gpuqehywejndlrjwgk9snr6g69azs8jfet78s9zy60uepx6tltk7ee57jlax49dezkhkgvjy2puuue6dvaevt53nah7t2cc2k4p0h0jxmlu9sx58m2xdm5f9sy2n89jdf8llflvtml2ll43e334avu2fwytuna404a'
miner_memo = "Mined by MyPoolName"
```

- Like `extra_coinbase_data`, the value is always encoded as raw UTF-8 bytes (no hex-decoding), and is limited to 512 bytes.
- It only takes effect if the block reward is actually paid to a shielded receiver. That means `miner_address` must be a Unified Address whose preferred receiver (per the [miner address](#miner-address) rules above) is Orchard or, before NU8, Sapling, or a Sapling address before NU8. If `miner_address` resolves to a transparent receiver, `miner_memo` is configured but silently has no effect, since there is no shielded output to attach it to.

### Rejected shielded pools

[#rejected-shielded-pools]: #rejected-shielded-pools

`reject_shielded_pools` in the `[mempool]` section lists the shielded pools (`"sapling"`, `"orchard"`, `"ironwood"`) whose transactions this node refuses to accept into its mempool, relay, or mine. A transaction is refused when it has a part in a listed pool. The list is empty by default. `ZEBRA_MEMPOOL__REJECT_SHIELDED_POOLS=sapling,orchard` sets it from the environment, where an empty value is an error. `zebrad start --reject-shielded-pool sapling,orchard` adds pools to the list from the command line, and the flag can be repeated.

This is node policy, not a consensus rule: blocks that contain these transactions stay valid, and Zebra accepts them. It works only on the nodes that set it: a miner without it still mines these transactions, so the effect on the network depends on how many miners and relaying nodes list the pool. The coinbase transaction of the node's block templates skips each `miner_address` receiver that it would pay into a listed pool, as does `generatetoaddress` for the address it is given, and Zebra refuses to start when that leaves no receiver to pay. An Orchard receiver is paid into the Ironwood pool from NU6.3, and into the Orchard pool before it. Zebra judges the address at startup by the pool its network pays that receiver into once all its network upgrades are active, so on a test network that has not reached its NU6.3 height yet, `getblocktemplate` can still return an error that names the rejected pools. While the shielded pools are listed, the node does not relay spends of its own transparent coinbase rewards, because a transparent coinbase output can only be spent into a shielded pool.

### RPC section

[#rpc-section]: #rpc-section

This change is required for zebra to behave as an RPC endpoint. The standard port for RPC endpoint is `8232` on mainnet.

```toml
[rpc]
listen_addr = "127.0.0.1:8232"
```

## Running zebra

[#running-zebra]: #running-zebra

If the configuration file is in the default directory, then zebra will just read from it. All we need to do is to start zebra as follows:

```console
zebrad
```

You can specify the configuration file path with `-c /path/to/config.file`.

Wait until Zebra is in sync. You will see the sync at 100% when this happens:

```console
INFO zebrad::components::sync::progress: finished initial sync to chain tip, using gossiped blocks sync_percent=100.000% current_height=Height(...) network_upgrade=Nu6 remaining_sync_blocks=1 time_since_last_state_block=0s
```

## Testing the setup

[#testing-the-setup]: #testing-the-setup

The easiest way to check your setup is to call the `getblocktemplate` RPC method and check the result.

Starting with Zebra v2.0.0, a cookie authentication method similar to the one used by the `zcashd` node is enabled by default. The cookie is stored in the default cache directory when the RPC endpoint starts and is deleted at shutdown. By default, the cookie is located in the cache directory; for example, on Linux, it may be found at `/home/user/.cache/zebra/.cookie`. You can change the cookie's location using the `rpc.cookie_dir` option in the configuration, or disable cookie authentication altogether by setting `rpc.enable_cookie_auth` to false. Read [Securing the RPC Server](./rpc-security.md) before you disable it: without authentication, even a web page open in a browser on the same machine can send commands to your node. The contents of the cookie file look like this:

```text
__cookie__:YwDDua GzvtEmWG6KWnhgd9gilo5mKdi6m38v__we3Ko=
```

The password is an encoded, randomly generated string. You can use it in your call as follows:

```console
curl --silent --data-binary '{"jsonrpc": "1.0", "id":"curltest", "method": "getblocktemplate", "params": [] }' -H 'Content-type: application/json' http://__cookie__:YwDDuaGzvtEmWG6KWnhgd9gilo5mKdi6m38v__we3Ko=@127.0.0.1:8232/ | jq
```

If you can see something similar to the following then you are good to go.

<details><summary>Click to see demo command output</summary>

```console
{
  "result": {
    "capabilities": [
      "proposal"
    ],
    "version": 4,
    "previousblockhash": "000000000173ae4123b7cb0fbed51aad913a736b846eaa9f23c3bb7f6c65b011",
    "blockcommitmentshash": "84ac267e51ce10e6e4685955e3a3b08d96a7f862d74b2d60f141c8e91f1af3a7",
    "lightclientroothash": "84ac267e51ce10e6e4685955e3a3b08d96a7f862d74b2d60f141c8e91f1af3a7",
    "finalsaplingroothash": "84ac267e51ce10e6e4685955e3a3b08d96a7f862d74b2d60f141c8e91f1af3a7",
    "defaultroots": {
      "merkleroot": "5e312942e7f024166f3cb9b52627c07872b6bfa95754ccc96c96ca59b2938d11",
      "chainhistoryroot": "97be47b0836d629f094409f5b979e011cbdb51d4a7e6f1450acc08373fe0901a",
      "authdataroot": "dc40ac2b3a4ae92e4aa0d42abeea6934ef91e6ab488772c0466d7051180a4e83",
      "blockcommitmentshash": "84ac267e51ce10e6e4685955e3a3b08d96a7f862d74b2d60f141c8e91f1af3a7"
    },
    "transactions": [
      {
        "data": "0400008085202f890120a8b2e646b5c5ee230a095a3a19ffea3c2aa389306b1ee3c31e9abd4ac92e08010000006b483045022100fb64eac188cb0b16534e0bd75eae7b74ed2bdde20102416f2e2c18638ec776dd02204772076abbc4f9baf19bd76e3cdf953a1218e98764f41ebc37b4994886881b160121022c3365fba47d7db8422d8b4a410cd860788152453f8ab75c9e90935a7a693535ffffffff015ca00602000000001976a914411d4bb3c17e67b5d48f1f6b7d55ee3883417f5288ac000000009d651e000000000000000000000000",
        "hash": "63c939ad16ef61a1d382a2149d826e3a9fe9a7dbb8274bfab109b8e70f469012",
        "authdigest": "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
        "depends": [],
        "fee": 11300,
        "sigops": 1,
        "required": false
      },
      {
        "data": "0400008085202f890192e3403f2fb04614a7faaf66b5f59a78101fe3f721aee3291dea3afcc5a4080d000000006b483045022100b39702506ff89302dcde977e3b817c8bb674c4c408df5cd14b0cc3199c832be802205cbbfab3a14e80c9765af69d21cd2406cea4e8e55af1ff5b64ec00a6df1f5e6b01210207d2b6f6b3b500d567d5cf11bc307fbcb6d342869ec1736a8a3a0f6ed17f75f4ffffffff0147c717a8040000001976a9149f68dd83709ae1bc8bc91d7068f1d4d6418470b688ac00000000000000000000000000000000000000",
        "hash": "d5c6e9eb4c378c8304f045a43c8a07c1ac377ab6b4d7206e338eda38c0f196ba",
        "authdigest": "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
        "depends": [],
        "fee": 185,
        "sigops": 1,
        "required": false
      },
      {
        "data": "0400008085202f8901dca2e357fe25c062e988a90f6e055bf72b631f286833bcdfcc140b47990e22cc040000006a47304402205423166bba80f5d46322a7ea250f2464edcd750aa8d904d715a77e5eaad4417c0220670c6112d7f6dc3873143bdf5c3652c49c3e306d4d478632ca66845b2bfae2a6012102bc7156d237dbfd2f779603e3953dbcbb3f89703d21c1f5a3df6f127aa9b10058feffffff23da1b0000000000001976a914227ea3051630d4a327bcbe3b8fcf02d17a2c8f9a88acc2010000000000001976a914d1264ed5acc40e020923b772b1b8fdafff2c465c88ac661c0000000000001976a914d8bae22d9e23bfa78d65d502fbbe32e56f349e5688ac02210000000000001976a91484a1d34e31feac43b3965beb6b6dedc55d134ac588ac92040000000000001976a91448d9083a5d92124e8c1b6a2d895874bb6a077d1d88ac78140000000000001976a91433bfa413cd714601a100e6ebc99c49a8aaec558888ac4c1d0000000000001976a91447aebb77822273df8c9bc377e18332ce2af707f488ac004c0000000000001976a914a095a81f6fb880c0372ad3ea74366adc1545490888ac16120000000000001976a914d1f2052f0018fb4a6814f5574e9bc1befbdfce9388acbfce0000000000001976a914aa052c0181e434e9bbd87566aeb414a23356116088ac5c2b0000000000001976a914741a131b859e83b802d0eb0f5d11c75132a643a488ac40240000000000001976a914c5e62f402fe5b13f31f5182299d3204c44fc2d5288ace10a0000000000001976a914b612ff1d9efdf5c45eb8e688764c5daaf482df0c88accc010000000000001976a9148692f64b0a1d7fc201d7c4b86f5a6703b80d7dfe88aca0190000000000001976a9144c998d1b661126fd82481131b2abdc7ca870edc088ac44020000000000001976a914bd60ea12bf960b3b27c9ea000a73e84bbe59591588ac00460000000000001976a914b0c711a99ff21f2090fa97d49a5403eaa3ad9e0988ac9a240000000000001976a9145a7c7d50a72355f07340678ca2cba5f2857d15e788ac2a210000000000001976a91424cb780ce81cc384b61c5cc5853585dc538eb9af88ac30430000000000001976a9148b9f78cb36e4126920675fe5420cbd17384db44288ac981c0000000000001976a9145d1c183b0bde829b5363e1007f4f6f1d29d3bb4a88aca0140000000000001976a9147f44beaacfb56ab561648a2ba818c33245b39dbb88acee020000000000001976a914c485f4edcefcf248e883ad1161959efc14900ddf88acc03a0000000000001976a91419bfbbd0b5f63590290e063e35285fd070a36b6a88ac98030000000000001976a9147a557b673a45a255ff21f3746846c28c1b1e53b988acdc230000000000001976a9146c1bf6a4e0a06d3498534cec7e3b976ab5c2dcbc88ac3187f364000000001976a914a1a906b35314449892f2e6d674912e536108e06188ace61e0000000000001976a914fcaafc8ae90ac9f5cbf139d626cfbd215064034888ace4020000000000001976a914bb1bfa7116a9fe806fb3ca30fa988ab8f98df94088ac88180000000000001976a9146a43a0a5ea2b421c9134930d037cdbcd86b9e84c88ac0a3c0000000000001976a91444874ae13b1fa73f900b451f4b69dbabb2b2f93788ac0a410000000000001976a914cd89fbd4f8683d97c201e34c8431918f6025c50d88ac76020000000000001976a91482035b454977ca675328c4c7de097807d5c842d688ac1c160000000000001976a9142c9a51e381b27268819543a075bbe71e80234a6b88ac70030000000000001976a914a8f48fd340da7fe1f8bb13ec5856c9d1f5f50c0388ac6c651e009f651e000000000000000000000000",
        "hash": "2e9296d48f036112541b39522b412c06057b2d55272933a5aff22e17aa1228cd",
        "authdigest": "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
        "depends": [],
        "fee": 1367,
        "sigops": 35,
        "required": false
      }
    ],
    "coinbasetxn": {
      "data": "0400008085202f89010000000000000000000000000000000000000000000000000000000000000000ffffffff050378651e00ffffffff04b4e4e60e0000000017a9140579e6348f398c5e78611da902ca457885cda2398738c94d010000000017a9145d190948e5a6982893512c6d269ea14e96018f7e8740787d010000000017a914931fec54c1fea86e574462cc32013f5400b8912987286bee000000000017a914d45cb1adffb5215a42720532a076f02c7c778c90870000000078651e000000000000000000000000",
      "hash": "f77c29f032f4abe579faa891c8456602f848f423021db1f39578536742e8ff3e",
      "authdigest": "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
      "depends": [],
      "fee": -12852,
      "sigops": 0,
      "required": true
    },
    "longpollid": "0001992055c6e3ad7916770099070000000004516b4994",
    "target": "0000000001a11f00000000000000000000000000000000000000000000000000",
    "mintime": 1677004508,
    "mutable": [
      "time",
      "transactions",
      "prevblock"
    ],
    "noncerange": "00000000ffffffff",
    "sigoplimit": 20000,
    "sizelimit": 2000000,
    "curtime": 1677004885,
    "bits": "1c01a11f",
    "height": 1992056,
    "maxtime": 1677009907
  },
  "id": "curltest"
}
```

</details>

## How Zebra keeps mining work current

[#how-zebra-keeps-mining-work-current]: #how-zebra-keeps-mining-work-current

Zebra keeps a block template ready, so `getblocktemplate` answers without building one. It
replaces that template when the chain tip changes, and when the mempool verifies a new transaction,
at most once a second.

When a block arrives from a peer, Zebra builds a coinbase-only template on top of it as soon as its
proof of work, difficulty and header commitments are checked, while its transactions are still
being verified. Zebra serves that template as soon as the block is committed, so miners get work on
the new block without waiting for a template build, and never work on a block that Zebra hasn't
fully verified. If the block turns out to be invalid, miners keep working on the previous tip.

Zebra validates each template as a block proposal in the background. When a miner submits that
template with only a nonce and an Equihash solution added, Zebra checks the proof of work and
commits the block without validating it again. A template with a changed coinbase transaction or
time is verified when it is submitted.

When Zebra verifies a block or a block proposal on its mempool's chain tip, it reuses the mempool's
verification of the block's transactions that are in the mempool. For those transactions, it only
checks the rules that depend on the block, such as expiry heights and lock times, and the state
still checks their spends. Zebra verifies the block's other transactions, and only skips the
proofs, signatures and transparent scripts that it has already verified for the same transaction.

## Run a mining pool

[#run-a-mining-pool]: #run-a-mining-pool

Just point your mining pool software to the Zebra RPC endpoint (127.0.0.1:8232). Zebra supports the RPC methods needed to run most mining pool software.

If you want to run an experimental `s-nomp` mining pool with Zebra on testnet, please refer to [this document](mining-testnet-s-nomp.md) for a very detailed guide. `s-nomp` is not compatible with NU5, so some mining functions are disabled.

If your mining pool software needs additional support, or if you as a miner need additional RPC methods, then please open a ticket in the [Zebra repository](https://github.com/ZcashFoundation/zebra/issues/new).

## Miner sentiment polls

[#miner-sentiment-polls]: #miner-sentiment-polls

Miners can answer the questions of ZCAP polls on upcoming network upgrades by putting a ballot in the blocks they mine, as specified in [this revision](https://github.com/zcash/zips/blob/f0ef61170599fbec2f5f9dfd0d35da6980cc431b/zips/draft-marek-miner-sentiment-polling.md) of the draft ZIP "Miner Sentiment Polling". Each poll announces an Election Identifier, its questions, and a Voting Period of block heights. Every block in the Voting Period counts as one vote.

A ballot is `zpoll:<election>:<answers>`, with one answer per question, in order: `1` to `9` select options 1 to 9, `A` to `Z` select options 10 to 35, and `-` leaves the question unanswered. For an Election `nu8` with five questions, `zpoll:nu8:2311-` selects options 2, 3, 1, and 1 for the first four questions, and leaves the fifth unanswered. The answer to a question that allows selecting several options lists them in ascending order in parentheses, such as `(135)` for options 1, 3, and 5.

[`miner-poll encode`](https://github.com/ZcashFoundation/zebra/tree/main/zebra-utils/README.md#miner-poll) builds the ballot from the selected options, and rejects options that don't exist:

```console
$ miner-poll encode --election nu8 --options 4,4,4,3,4 --answers 2,3,1,1,-
zpoll:nu8:2311-
```

Put the ballot in the [extra coinbase data](#extra-coinbase-data), the [miner memo](#miner-memo), or both. If both have a ballot, the one in the coinbase data counts.

```toml
[mining]
extra_coinbase_data = "/MyPoolName/ zpoll:nu8:2311-"
```

- End the text with the ballot, or follow the ballot with a character other than `1`-`9`, `A`-`Z`, `-`, `(`, or `)`, such as a space or `/`.
- A ballot in `miner_memo` only counts if the block reward goes to a shielded receiver.
- Ballots are public, and linked to the blocks that carry them.
- Configure the ballot before the Voting Period starts. Blocks mined without a valid ballot count as not answering any question.

Before the Voting Period, check the ballot with [`miner-poll check`](https://github.com/ZcashFoundation/zebra/tree/main/zebra-utils/README.md#miner-poll). During and after it, [`miner-poll tally`](https://github.com/ZcashFoundation/zebra/tree/main/zebra-utils/README.md#miner-poll) shows how many blocks carried a ballot.

Mining software that builds its own coinbase transactions can append the ballot to the data after the block height in the coinbase script, or to `coinbaseData` in a v7 coinbase transaction.
