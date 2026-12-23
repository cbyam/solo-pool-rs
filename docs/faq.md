# FAQ

Answers to questions operators have asked, and to each warning the dashboard
can show. Config keys refer to `config.toml`; the annotated reference is
[`config.toml.example`](../config.toml.example).

## My Bitaxe falls back to its backup pool on SV2

The device is set to a standard channel. The pool serves extended channels
only, so it refuses a `SetupConnection` that requires standard jobs, with
`unsupported-feature-flags`. Bitaxe firmware discards the reason, so its log
shows only a `msg_type=0x02` reject before it moves to the next pool.

Set the channel type back to extended, the firmware default. SV2 details are
in the [README](../README.md#stratum-v2-eg-nerdqaxe).

## My small miner shows little or no hashrate

Every connection is kept between `[vardiff] min_difficulty` and
`max_difficulty`. A device too slow to reach one share per 15 s at the floor
sits there and submits less often. That changes nothing about payout: a
block pays in full whichever device finds it.

What can bite is `[pool] idle_timeout_secs` (default 300). A miner that sends
nothing for that long is disconnected, and it reconnects on its own. A
device's share interval at the floor is `min_difficulty × 2^32 / hashrate`
seconds. At the example floor of 512 that stays under 300 s down to about
10 GH/s. For anything slower, lower `min_difficulty` or raise
`idle_timeout_secs` above that interval.

## A miner is marked degraded

The status light turns amber when a connected miner with an established
share rate goes quiet for five times its usual interval (at least two
minutes). The pool has heard nothing from it, so look at the device: its own
web page, temperature, fan, or network link. A miner that overheats and
throttles often shows up here first.

## A miner is marked rejecting

The dashboard judges each miner's rejects over the last hour, in two kinds.

Stale shares are work that arrived after a new block made its job obsolete.
Some are unavoidable, because a device needs a moment to switch jobs, so they
are judged as a rate once the miner has sent about 200 shares in the hour:
amber at 1%, red at 2%. Under 0.5% is healthy on a LAN. A miner well above
its neighbours on the same hardware is slow to receive or switch jobs; check
Wi-Fi, a busy switch port, or a firmware difference.

Every other reject is a device fault that healthy hardware never produces.
The first one turns the miner amber; three or more that also make up 1% of
its shares turn it red.

| Reject | Usual cause |
|---|---|
| Invalid | failing chip or hashboard, or an overclock the device cannot hold |
| Duplicate | firmware bug |
| Low diff | firmware ignoring the difficulty it agreed to at connect |
| Bad extranonce | firmware or config mismatch; the miner's log says "Wrong extranonce2 size: got N bytes, expected M" |

Five invalid, duplicate or bad-extranonce shares on one connection also
disconnect it (`[security] max_invalid_shares`).

The flag clears on its own once a clean hour has passed. The worker row then
shows "recovered" with the age of the last fault for a day.

## Stats not saving

The stats database (`[metrics] stats_db_path`) failed to open at startup, or
a write to it failed. The pool keeps mining without it. What is at risk is
the found-block list, the current round, the best shares and a payout address
saved while the warning is up, which will not survive a restart until this
is fixed. The hover text on the pill carries
the database's own error.

Common causes:

- The service user cannot write the file or its directory. Under the
  systemd unit the path must be in `/var/lib/solo-pool-rs`; in Docker it
  must be in the `data/` volume, owned by uid 10001.
- The disk is full.
- Another program holds a write lock, such as an open `sqlite3` session.
  The pool waits up to 5 seconds for a lock before a write fails.

After a write failure the pool writes the missing records again every 10
seconds, and the warning clears once they are all on disk. A failure at
startup stays until you fix the cause and restart the pool.

## A miner's panel shows no stats

Clicking a name in the Workers table asks that miner for its own readings.
The pool contacts the address the miner is connected from, on port 80 (AxeOS) and then port 4028 (Avalon).

- **The miner did not answer.** With Docker's default network, or a router
  between miner and pool, that address belongs to something else on the way.
  The device's own web page still has the same readings.
- **No stats the pool can read.** AxeOS and firmware derived from it (Bitaxe,
  NerdAxe, NerdQAxe) and Avalon miners are supported. An Avalon shows no
  power or efficiency, because it does not label its power reading.
- **Not on a private network address.** The pool never contacts an address on
  the public internet.

Mining is not affected in any of these cases.

## How the Efficiency card works out J/TH

It adds up the power your miners report and divides it by the hashrate they
report. AxeOS and firmware derived from it report their power. The Avalon
Nano 3 and Nano 3S do not label theirs, so the pool uses the rated figures: 35
and 23.3 J/TH at the hashrate they run at, up to 140 W. A `~` marks a figure
that includes an estimate, and the card says how much of the hashrate is
measured. For exact numbers, use a power meter at the wall.

"Not counted" miners did not answer, or report no power and are not one of
those two models. The reasons are the same as for
[a panel with no stats](#a-miners-panel-shows-no-stats). With no miner to read,
the card is hidden.

The pool asks the miners once a minute while a dashboard is open and in view,
and not at all otherwise.

## Check payout address

A payout address saved from the dashboard is kept in the stats database. At
startup the pool could not read that database, so it does not know whether
an address was saved, and it is paying `coinbase_address` from `config.toml`.
Mining continues.

1. Open Settings and look at the address shown there. If it is not the right
   one, enter the right one and save. It takes effect at once, but only until
   the pool restarts, because there is no working database to keep it in.
   With `allow_runtime_settings = false`, change `coinbase_address` in
   `config.toml` instead and restart.
2. Fix the database as described under
   [Stats not saving](#stats-not-saving) and restart the pool.
3. Open Settings again. The pool now uses whatever address the database
   holds, which can be an older one than you entered in step 1. If it is
   wrong, enter the right one and save again. An address in the database
   wins over `config.toml`, so with `allow_runtime_settings = false` you have
   to set that to `true` and restart to change it.

## Node stale

The pool has not built a job from a fresh block template for 90 seconds
(amber) or 5 minutes (red). Miners keep working on the old template, so a
new block on the network goes unnoticed until the node answers again. The
Network section shows the error the node returned.

- bitcoind is stopped, restarting, or still loading after a restart.
  `bitcoin-cli getblockchaininfo` on the pool host shows which.
- The RPC credentials changed. The pool re-reads the cookie file when it
  changes, but a Docker container with the cookie mounted as a single file
  keeps the old one: restart the container after restarting the node.

## Mining paused

The payout address is not valid for the network the node is on, for example
a testnet address with a mainnet node. The pool builds no jobs until that is
fixed, so miners receive no work. Set a valid address in Settings or in
`[pool] coinbase_address`. An address saved from Settings takes precedence
over the config file on later starts.

## Miners that reach the pool over the internet

If your miners and the pool share a LAN, nothing here applies. It matters
when Stratum crosses the public internet: miners at another site, or a
Stratum port forwarded through your router.

Plain Stratum V1 is unencrypted, and the miner has no way to check which
server it is talking to. In November 2026 attackers used forged internet
routes (BGP hijacks) to send miners' Stratum V1 traffic for several large
pools to their own servers. The miners reconnected to the usual address, a
fake server answered, and they hashed for the attacker for minutes to hours
while reporting the pool as alive
([Braiins write-up](https://braiins.com/blog/bitcoin-hashrate-hijacking-unencrypted-stratum-v1)).
On a solo pool the loss is not only shares: a block found during a hijack
pays the attacker.

What protects a remote miner:

- **Stratum V2 with the pool's key pinned.** The miner checks the server's
  identity on every connection and refuses one that cannot prove it is your
  pool. Pinning is the part that matters (next section). SV2 without a
  pinned key is encrypted, but an impostor can encrypt too, and the miner
  cannot tell it from your pool.
- **No plain `stratum+tcp://` fallback over the internet.** A miner that
  fails its SV2 connection moves to its backup pool. If that backup is plain
  SV1 across the internet, an attacker who breaks the SV2 connection gets
  the miner anyway. Remove such entries, or point the backup at something
  on the miner's own LAN.
- **A VPN for SV1-only miners.** Carry Stratum through a WireGuard or other
  VPN tunnel between the sites instead of forwarding the port. The pool
  does not offer SV1 over TLS.

Signs of a hijack, seen from the miner: a share difficulty far above your
`[vardiff] max_difficulty` (the attacks above set hundreds of millions and
more), or a miner that says it is connected while the pool's dashboard
shows it offline.

## Pinning the pool's identity on an SV2 miner

The pool's authority public key is printed at startup, shown in the
dashboard's Connect dialog, and returned by `GET /api/info` as
`sv2_authority_pubkey`. Enter it on the miner as the pool (authority) public
key. The miner then refuses any server that cannot prove it holds the
matching private key.

The key lives in `[sv2] authority_key_file`, so keep that file in persistent
storage (`data/` in Docker, `/var/lib/solo-pool-rs` under systemd). Deleting
it, or setting `persist_authority_key = false`, gives the pool a new
identity, and pinned miners refuse to connect until they are given the new
key. Miners without a pinned key connect either way, but they cannot tell
your pool from an impostor, so pin the key on any miner that reaches the
pool over the internet.

## What are my odds of finding a block

The Block odds card shows your chance per day and per month and the expected
wait. The expected wait is the network hashrate divided by yours, times ten
minutes. At 30 TH/s against a 940 EH/s network that is about 600 years on
average. Each block is an independent draw, so a find can come at any time,
and time already spent mining does not bring the next one closer.
[So you want to mine bitcoin](so-you-want-to-mine.md) puts these numbers in
context.

## Which version am I running

`solo-pool-rs --version`, the bottom of the dashboard's side menu (expand
the menu if it is collapsed to icons), or `version` in `GET /api/info`.
