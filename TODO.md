# TODO

Backlog of known work since 1.0. The surface 1.x promises is in
`docs/stable-surface.md`: a change to it needs a major version, a new
capability ships in a minor release, and everything else in a patch release.
Line references are as of the review that raised each item and may drift.

Last checked against the code on 2026-12-21.

## Next release

- [ ] **Run the unreleased fixes on the production pool, then tag.** On `main`
  since v1.1.1: one clean job per new tip (#212), the retry of a failed
  template fetch and the ZMQ reconnect (#215), the pure-Rust `zeromq` crate
  (#213), the `serde_json` advisories (#204) and the MSRV of 1.98.1 (#214).
- [ ] Correct the `serde` entry under `[Unreleased]` in the changelog: it says
  the pool builds on Rust 1.90, and the same section raises the minimum to
  1.98.1.

## Next minor release: notifications

Planned for 1.1, which shipped template policy without them. A new config
section with defaults is a compatible minor change.

Work order, from the 2026-10-18 review of the plan below:

1. **Move health state into Rust.** Degraded, reject health and node stale
   are computed in the dashboard's JavaScript today (`isDegraded`,
   `rejectHealth`, `NODE_WARN_SECS` in `src/network/dashboard.rs`), so the
   server cannot alert on them. Port the rules, expose per-worker state in
   `/stats`, and have the dashboard read it, so alerts and dashboard cannot
   drift. The inputs (last-hour rejects, template age, store error) are in
   `/stats` already; the verdicts are what is missing.
2. **Notifier core and webhook**, the test route and the Settings button.
   The first evaluation after boot only records a baseline. The block-found
   event is queued after `submitblock` returns, never before it.
3. **ntfy and heartbeat.**
4. **Email** (`lettre`).

Events missing from the list below: **found block rejected by the node**
(urgent), **mining paused** (high) and **enforce mode stopped itself** (high).

TLS arrives with this work; the binary carries none today (#152). Pick one rustls
crypto provider and install it at boot, use the OS root store
(`rustls-native-certs`), offer no switch to skip verification (a `ca_file`
key if asked), keep plain `http://` for LAN targets, take rustls through
`reqwest` with default features off, ban `openssl-sys` and `native-tls` in
`deny.toml`, and give the TLS crates their own Dependabot group.

The original plan:

The operator is not always watching the dashboard. When a miner drops at 2 am,
the pool should say so. This adds a config section the stable surface will
promise, so the shape gets its own review before it ships.

- **Channels**, each off until its address is set, several at once allowed:
  - **Webhook** (first): JSON POST with `title`, `message`, `body` (same
    text, so Gotify and the Apprise API accept it as is), `priority`, `event`,
    `worker`, `ts`. Covers Home Assistant (and its phone push or SMS),
    Gotify, Node-RED, n8n, and Apprise (email, SMS gateways, and the rest).
    Confirm the Gotify and Apprise shapes against both before relying on it.
  - **Email** (second): native SMTP with `lettre` over the rustls stack this
    work adds. High-priority events only by default.
  - **ntfy** (third): plain-text POST with Title, Priority and Tags headers.
    The quickest phone push; self-hosted or ntfy.sh.
  - **Heartbeat** (fourth): GET a dead-man's-switch URL every few minutes
    (healthchecks.io, Uptime Kuma push monitor), the only way to hear that
    the pool host itself is down.
  - SMS is reached through the webhook (Home Assistant, Apprise) or email.
    A native Twilio adapter only if someone asks; carrier email-to-text
    gateways are being retired, so do not document them as a path.
  - Discord and Telegram: small adapters, not planned unless requested; the
    webhook reaches both through Apprise.
- **Config**, all flat scalars in `[notify]` so every key works through the
  `SOLO_POOL_NOTIFY__*` environment overrides (Umbrel):
  `webhook_url`, `ntfy_url`, `smtp_host`, `smtp_port`, `smtp_user`,
  `smtp_password`, `email_from`, `email_to`, `email_min_priority` (default
  high), `offline_after_secs` (default 600), `heartbeat_url`.
- **Events and priority**: block found (urgent); miner offline past the grace
  period, miner rejecting at red, node stale, stats not saving (high); miner
  degraded, rejecting at amber (normal); a recovery for each (low).
- **Behaviour**: one message per state change, never repeats while a state
  holds; events that land together are bundled (a switch taking four miners
  down sends one message); the grace period keeps pool restarts and miner
  reboots quiet. Quiet hours are left to the phone app.
- **Secrets**: URLs and passwords get the same treatment as the RPC password
  (readable-config warning at boot, redaction in logs; a Telegram token, if
  that adapter ever lands, sits in the URL).
- **Send test** button on the Settings page, behind the same Host/Origin
  guards as the other mutating routes.

## Backlog

### Correctness and hardening

- [ ] **SV2 spec conformance set.** Each is small on its own; group them and
  test against the NerdQAxe++ before merging, since they touch the handshake and
  channel-open path that hardware actually uses. The hold for the 1.0 soak
  ended on 2026-11-25, so this can start.
  - `OpenExtendedMiningChannel.max_target` is used once to clamp the initial
    target and then discarded, so later vardiff `SetTarget` messages can hand a
    device an easier target than it declared it would accept. Store it on the
    session and clamp every retarget. The open-time clamp also adjusts the wire
    target without adjusting `session.difficulty`, so the first retarget derives
    from a value the device was never assigned.
  - A repeat `OpenExtendedMiningChannel` on an open channel re-allocates the
    channel id and extranonce prefix without closing the previous one, leaving
    in-flight shares validating against a prefix the device no longer has. A
    refused re-open is already safe; this is about one that succeeds.
  - `SubmitSharesExtended.channel_id` is decoded and ignored. Harmless while a
    session serves one channel, but it stops being harmless combined with the
    item above.
- [ ] **Found blocks and best shares can be lost to a failed write.** From the
  2026-12-21 review. A `found_blocks` or best-share write that fails is never
  tried again, and the next successful write of anything clears "Stats not
  saving" (`stats.rs`). Write them again from memory on the periodic snapshot,
  and clear the alarm only after that succeeds.
- [ ] **A block accepted by the boot replay is never counted.**
  `replay_archived_blocks` (`engine.rs`) skips the stats credit on the grounds
  that most replays were counted before the restart, but every credited path
  moves the file out of the replay directory. Call `block_found`, which
  already ignores a known hash. The archive name lacks the worker.
- [ ] **The payout address falls back to `config.toml` when the stats database
  will not open.** An address saved in the dashboard lives only in that
  database, so the pool mines to the configured one until a restart, and
  "Stats not saving" says mining is unaffected. Say it in the log, the pill
  and the Settings page, and consider retrying the open.
- [ ] **A payout address change can be held or go out unclean.** A held
  template (enforce mode) or a failed `getblocktemplate` during
  `force_refresh` drops the clean-job request, so work paying the old address
  stays valid. Keep the request pending until a clean job goes out.
- [ ] **Turning enforce mode off can leave deltas on the node.**
  `clear_leftover_deltas` (`enforce.rs`) records the cleanup as done when a
  cancel call failed partway. Clear the marker only when every delta is gone.
- [ ] **SV2 devices that ask for the whole extranonce region share an empty
  prefix** and can search the same space (`sv2/mod.rs`). No firmware checked
  asks for that much: NerdQAxe++ and AxeForge ask for 6 bytes and ESP-Miner
  for 2, so the comment in `config.toml.example` that says 8 is wrong too.
- [ ] **Hashrate reads high for a miner that ignores `set_difficulty`**, by up
  to about 2x: its shares that clear the assigned difficulty already add up to
  its full work, and the credit for the rest comes on top (`credit_for`,
  `vardiff.rs`).
- [ ] `poll_interval_ms = 0` passes validation and polls the node without a
  pause. Clamp it with a warning, as `timeout_secs` does.
- [ ] Smaller ones: about 1 in 256 SV2 handshakes starts with `{`, is taken
  for SV1 and loses 10 s (the first-byte rule is in the stable-surface doc);
  the share that finds a block is missing from `pool_shares_accepted_total`
  and `pool_share_work_total`; a bad or busy `listen_addr` fails at boot
  without naming the key.

### Performance

- [ ] **Give `submitblock` its own RPC connection.** It shares one connection
  lock with `getblocktemplate` and the polls, and waits for whatever is in
  flight: 100 to 140 ms behind a template fetch, about 0.4% of the time (see
  Latency in `docs/design/template-policy.md`). The enforcer already has its
  own client.
- [ ] **Move remaining blocking I/O off the async runtime.** `submit_block` is
  done (PR #6); the ZMQ tip poll and the network-stats RPCs are done (v0.6.4).
  Still direct: `getblocktemplate` in `TemplateEngine::refresh`
  (`engine.rs:465`), in enforce mode the template classification right after it
  (`engine.rs:472`), SQLite best-share writes on the share-accept path (behind a
  sync mutex, and one of them holds a DashMap write guard across the fsync:
  funnel through a dedicated writer thread, enable WAL + `synchronous=NORMAL`),
  and the dashboard `/history` + `/chart` SQLite scans (contend with the share
  path on the same connection mutex; wrap in `spawn_blocking`).
- [ ] **Take the hex work off the found-block path.** Measured 2026-10-16 on a
  1.75 MB mainnet template with the release profile: about 9 ms passes between
  a share meeting the network target and `submitblock` leaving the pool.
  `assemble_block_hex` (`validator.rs:373`) hex-encodes the whole block (4.3
  ms), and `submit_block` (`rpc.rs:256`) copies that string into a JSON value
  and escape-scans it (4.8 ms). GBT already delivers every transaction as hex,
  and `parse_gbt_transaction` (`rpc.rs:421`) decodes it only for it to be
  encoded again here. Keep the GBT hex per job (it is in memory already, so the
  new-job path pays nothing) and write the `submitblock` body directly, since
  hex needs no JSON escaping. The template policy classifier reads the decoded
  bytes, so they stay when it is on. A prototype of the assembly took 67 µs.
  The gain is about 0.0015% orphan risk per found block, so this is principle
  rather than revenue: it is the largest delay the pool controls on the one
  path where time decides the race. Share validation itself (1.9 µs a share,
  80% of it the merkle root, SHA-NI in use) needs nothing.
- [ ] Hot-path cleanups: recompute hashrate windows only on accepted shares
  (today: 4 full deque scans per inbound message); move per-share hex/format
  allocations inside `debug!` so they're skipped when disabled; reuse a scratch
  buffer instead of cloning `coinbase_template` per share.
- [ ] Consider whether `JOB_HISTORY_DEPTH` (8, about four minutes at the ntime
  cadence) should grow. Deliberately left alone in v0.6.4: each entry pins a
  whole `StratumJob` including the raw transaction data, so on mainnet this is
  megabytes per entry and tripling it would cost 50-100 MB on single-board
  hardware. The disconnects that motivated it came from the accounting, which is
  fixed, so this is now a rejected-share-rate question rather than a correctness
  one. Refetches in enforce mode add jobs, so the window can be shorter there.

### Upkeep

- [ ] **Add Core 32.x to the E2E node matrix.** The production pool has run on
  Core 32.1 since 2026-11-29, but `e2e.yml` tests Knots 29.3 (still labelled
  deployed) and Core 31.1. The refused deltas fixed in 1.1.1 came from Core
  32.1. All four tests pass on it when run by hand (2026-12-21). Relabel Knots
  29.3, which stays for the policy differential test.
- [ ] Resubmit to the official Umbrel store when submissions reopen
  (getumbrel/umbrel-apps#6064 was closed unmerged on 2026-12-08). The
  community store is the Umbrel channel until then.
- [ ] Drop the RUSTSEC-2026-0459 ignore once the linked SQLite is 3.54.0 or
  later, and RUSTSEC-2026-0543 once `serde_with` stops listing `chrono`. The
  reasons are in `.cargo/audit.toml`.
- [ ] Lift the Dependabot holds when upstream allows: `secp256k1` and `rand`
  with SRI, `parking_lot` with tokio (`.github/dependabot.yml`, whose comment
  still names SRI v1.12.0).
- [ ] Update the status text in `docs/design/template-policy.md`, which still
  calls observe and enforce modes unreleased.

### Dashboard

Defects, from the 2026-12-21 review:

- [ ] The whole page stops working when the ECharts script does not load (no
  internet, a blocker): `echarts.init` runs unguarded at the top of the only
  script block. Skip the chart instead.
- [ ] The "Mining paused" pill is set only at page load, when Settings opens
  and by a save in the same tab. Drive it from each `/stats` refresh.
- [ ] The Vardiff column keeps the old value after `mining.suggest_difficulty`,
  and the Degraded rule reads it.
- [ ] The "Chain tip" card shows the height being mined, one above the tip.
- [ ] Worker names show only their second dot-separated part, so `bitaxe.1`
  and `nano.1` both read `1`.

Ideas, both from the AxeForge firmware (1.1.0) on one of my miners, seen
2026-10-24. Neither needs a new config key.

- [ ] **Live share hash card.** AxeForge shows the most recent hash it checked
  (`lastHash`, `lastHashDiff`, `hashesChecked` in its `/api/status`), with the
  leading zeros set apart so you can watch how close each share came. The pool
  sees every submitted share, so it can show the latest accepted share hash
  pool-wide, with its difficulty against the network target. Store the hash the
  validator already computed and format it only when `/stats` is read. Add no
  hashing or formatting to the share path, and no lock beyond the ones it
  already takes: keep the hash in the per-worker entry the share path already
  updates, or in one lock-free slot (a few `AtomicU64` words are enough, since
  a torn read only shows a mixed hash for one poll). The stored `[u8; 32]` is
  in internal byte order, so the zeros are at the end: format it with
  `hash_display_hex` (`validator.rs:297`), never a plain hex encode. A
  per-worker view needs a worker detail page, which the dashboard does not
  have yet, and a new `/stats` field, which adds to the stable surface
  (`docs/stable-surface.md` section 7).
- [ ] **Mempool-style block strip.** AxeForge shows recently mined blocks
  (height, tx count, size, median fee rate, total fees, mining pool) beside
  projected pending blocks (tx count, vsize, fee-rate range). It pulls these
  from a mempool.space-compatible API (its `main/net/mempool.h`). Ours comes
  from the operator's own node and what the pool already holds, never a
  third-party API. The next block is the current template: GBT already gives
  every transaction's fee and weight, so tx count, vsize and fee range cost
  nothing new. Mined blocks come from `getblockstats` on each new tip (the
  ZMQ/tip poll already says when). Run it off the async runtime and after the
  new template and clean job go out: it reads block and undo data, and a slow
  call must not delay the job. Blocks after the next one need a bucketed
  `getrawmempool true`; that is the only optional part. With a full mainnet
  mempool (up to the 300 MB `maxmempool` default, 100k+ transactions) the
  verbose call returns tens to hundreds of MB of JSON, too much to parse on
  every poll on small hardware. Poll it slowly and off the async runtime (see
  the blocking I/O item under Performance). Mark the pool's own found blocks.
  Naming other pools needs a coinbase-tag list such as mempool's
  `pools-v2.json`; leave that out unless it can be bundled without a network
  fetch.

### Planned

- [ ] **Template policy: finish it.** Observe mode (#190) and enforce mode
  (#199) shipped as experimental in 1.1.0, with a fix for held templates in
  1.1.1 (#201). A template that still holds a declined transaction is held for
  at most 30 s at one tip, then mined as it is. Design and rollout in
  [docs/design/template-policy.md](docs/design/template-policy.md). Left:
  - [ ] Promote it out of experimental. It has not been through a found block
    yet.
  - [ ] Template rewrite with a proposal check, for a node that ignores the
    deltas.
  - [ ] Publish `tx-datacarrier-policy` to crates.io.

### Features, deferred by decision

The stance on each is recorded here and, from 1.0, in the stable-surface doc.
Build only on request.

- [ ] **Multi-node Bitcoin RPC failover.** Today a single `bitcoin_rpc.url`; if
  that node restarts (see the patch-day needrestart sweep) or crashes, template
  refresh stalls until it returns, which the dashboard's node LED now shows.
  Accept a list of node endpoints and fail over on connect error / RPC error /
  stale tip, preferring the highest-tip healthy node. Stays within the
  single-binary, zero-ops thesis (no external HA layer). The config shape is
  settled in the stable-surface Stances; the feature is not planned.
- [ ] **SV1-over-TLS (`stratum+ssl://`).** Decision (2026-06-15): not building
  it. The target audience is the self-hosted solo crowd on a trusted LAN, where
  the value is marginal: solo mining has no account password to leak, and TLS
  would only hide the payout address and hashrate from a passive on-path
  observer. SV2 (Noise) already encrypts the modern firmware path, so this is
  purely for legacy SV1 devices over an untrusted network (a shrinking niche),
  and client support for `stratum+ssl` is spotty (cgminer/Avalon yes;
  AxeOS/ESP-Miner version-dependent). Revisit only if a real user asks for it.

  Design notes for when/if that happens, so it doesn't become a support burden:
  - **rustls / `tokio-rustls`, not OpenSSL**: keeps the pure-Rust single-binary
    and arm64/musl cross-compile story intact.
  - **Separate `tls_port`** (e.g. 3334), not the auto-detect port. The detector
    is binary (`first[0] == b'{'` → SV1, else → SV2, `server.rs`); a TLS
    ClientHello (`0x16`) lands in the "else → SV2" bucket and collides with the
    Noise handshake's arbitrary first byte, so TLS cannot share that socket.
  - The TLS listener wraps TCP, does the handshake, then feeds the decrypted
    stream into the same auto-detect + session path, so SV1 and SV2 both work
    over TLS for free. Only refactor needed: make `session::run` generic over
    `impl AsyncRead + AsyncWrite + Unpin + Send` (`tokio::io::split` instead of
    `TcpStream::into_split`).
  - **Cert UX is the real problem, not the crypto.** Default to a pool-generated
    self-signed cert (`rcgen`) written to the data dir on first boot, so the
    user manages nothing. Stratum-over-TLS clients generally don't verify the
    cert anyway (opportunistic encryption), which still defeats passive
    eavesdropping. Optional `cert_path`/`key_path` override (+ SIGHUP reload) for
    anyone wanting a CA-signed cert. Skip ACME/Let's Encrypt (needs a public
    domain + inbound reachability, impractical behind home NAT). Ship opt-in,
    off by default; document as "encryption for SV1 miners over untrusted
    networks, not needed on a trusted LAN."

## 1.0 release gates (closed)

All closed with the 1.0.0 release on 2026-11-25. Kept for the record.

- [x] **Cut 0.6.7** with the dashboard work merged 2026-09-06 (round effort,
  persisted found blocks, node health, chart downtime gap, BIP110 card removal)
  and move the community-store pin to it.
- [x] **Write the stable-surface doc.** Drafted as `docs/stable-surface.md`:
  config keys and their meaning, Stratum V1/V2 behaviour on the wire, the
  HTTP JSON, metric names and labels, files on disk, the packaging contract
  Umbrel depends on, and the deferred stances (TLS, fees/multi-coin/cloud
  non-goals, RPC failover). Ships as the headline of the rc once its open
  items close (next gate).
- [x] **Close the stable-surface "Before this is final" list.** Each item was
  a place where the code and the draft disagreed; all were settled in the code
  or the doc for 0.6.11. The list stays in the doc for anything that drifts
  before the rc.
- [x] **Submit the official Umbrel app-store PR.** Opened 2026-09-06 as
  getumbrel/umbrel-apps#6064 with 0.6.8 pinned, after a test install in an
  umbrelOS guest. Umbrel closed it unmerged on 2026-12-08 while submissions are
  paused; resubmitting is under Upkeep.
- [x] **Decide the RPC failover config shape, without building it.** Decided in
  the stable-surface Stances: a future list key sits beside `url`, and the
  single-URL form is never removed in 1.x.
- [x] **Fail loudly when the stats store will not open.** Done for 0.6.11 as
  an alarm rather than a boot error, so a stats problem never stops mining:
  an open failure or a failed write logs at error level and shows as a red
  "Stats not saving" pill, `/stats` `stats_store_error`, and
  `pool_stats_store_ok 0`, until a later write succeeds.
- [x] **Prod soak.** Two months of continuous mainnet mining with no
  correctness bug on the share or block path. It first started 2026-09-05 on
  0.6.6; the SRI v1.12 port and the vardiff crediting change touched the share
  path after that, so it counts from the 0.6.11-dev.4 deploy on 2026-09-25.
  Patch-day restarts do not reset it; a change to share validation or block
  submission does. Ended quietly on 2026-11-25.
- [x] **Remove the four deprecated summary metrics in the rc.** Done in
  1.0.0-rc.1.
  `pool_share_difficulty`, `pool_share_validation_duration_ms`,
  `pool_connection_duration_secs` and `pool_vardiff_change_ratio`, together,
  with the deprecation table in `docs/stable-surface.md`. Their replacements
  (`pool_share_work_total` and three histograms) shipped alongside them first.
- [x] **Tag v1.0.0-rc.1** once the doc ships (rc PR 2026-11-14); **1.0.0**
  after a quiet end to the soak. rc.1 tagged 2026-11-14 and deployed
  2026-11-15; 1.0.0 released 2026-11-25. Official Umbrel store acceptance was
  not a gate: Umbrel users run the pool from the community store.

Explicitly not a gate: feature completeness. Fees, multi-coin and cloud are out
of scope by decision, and 1.0 puts that in writing.

## Findings disproved by testing

Two findings from the August 2026 audit were disproved and should not be
re-raised. On Linux `Instant` holds a signed timespec, so `Instant - Duration`
does not panic on underflow (verified by subtracting `u64::MAX/2` seconds); the
guards in `security/mod.rs` and `vardiff.rs` are portability hygiene for
platforms where `Instant` is an unsigned counter, not fixes for a live bug. And
dashmap 5.5.3 did not park readers behind queued writers, so a read during
iteration of the same map does not deadlock (verified with a probe that pinned a
shard guard, confirmed a writer was blocked on it, then completed the read). The
pool now uses dashmap 6.2.1; repeat the probe before relying on that part.

## Shipped

Kept for the record; the changelog has the detail.

- [x] **Pool-wide metrics no longer expire** (0.6.11): a 30 s tick touches
  every series without a `worker` label, so the 24 h idle timeout only bounds
  worker series; `pool_worker_online` and
  `pool_worker_last_share_timestamp_seconds` added for offline alerting.
- [x] **Descriptive wrong-extranonce2 reply on SV1** (0.6.11): code 20 with
  "Wrong extranonce2 size: got N bytes, expected M".
- [x] **Absolute pre-auth deadline** (v0.6.6): measured from connect, so blank
  keepalive lines cannot hold a connection slot without authorizing.
- [x] **Dependency refresh**: the metrics trio must move together; Dependabot
  groups it.
- [x] **Empty `log_dir` logs to stdout** (PR #90): an empty or whitespace-only
  value counts as unset, and `[logging] log_max_files` (default 14) bounds
  file retention. The systemd unit ships with `LogsDirectory=` enabled.
- [x] **Cap attacker-controlled worker-name growth**: per-session cap on
  distinct authorized identities (`max_authorizations_per_session`, default 8),
  token bucket on all inbound messages, 24 h TTL eviction of offline workers,
  `PrometheusBuilder::idle_timeout` (24 h), `worker_best_shares` bounded to the
  top 512 rows.
- [x] **Dedicated handshake timeout for protocol auto-detect**: 10 s pre-auth
  deadline covering the first-byte peek, the SV2 Noise handshake, and both
  session loops until a worker authorizes / a channel opens.
- [x] **Harden the duplicate-share set** (v0.6.0): shares recorded for dedup
  only after validation; per-session set clears on every clean-job broadcast.
- [x] **Credit background-retrier block acceptance to dashboard stats**
  (v0.6.0): retry success mirrors the inline-success stats update.
- [x] Monotonic guard on pool best-share/best-hashrate SQLite `UPDATE`s
  (v0.6.0); best-hashrate in-memory update is a CAS.
- [x] Ghost-online accounting: same-name re-auth is a no-op, switching names
  releases the previous one.
- [x] **Vardiff floor credit** (PR #80): a share is credited at the threshold it
  cleared (current assignment, previous assignment, or the floor), never at
  the session difficulty and never at its hash difficulty. This closed the
  "how to credit shares accepted at the floor" design question.
- [x] **Deliberate deploys**: `packaging/install.sh` copies the binary to
  `/usr/local/lib/solo-pool-rs/<version>/` with an atomic symlink swap,
  `--rollback` and `--list`. The live host is cut over. The install directory
  is named from `Cargo.toml`, so a test build is installed under a temporary
  pre-release version (e.g. `0.6.11-dev.2`, never committed) to keep it from
  overwriting a release's directory. Pre-release directories sort above their
  release for `--rollback`, so delete them after the soak.
- [x] **v0.4.0: non-root Docker image**.
- [x] **SV2 identity pinning** (v0.6.0): persistent Noise authority key
  (`[sv2] authority_key_file`), pubkey logged at boot and shown in the Connect
  modal + `GET /api/info`; verified on a NerdQAxe++. The bitaxe/nerdqaxe
  firmware checks only the Schnorr signature, never the validity window;
  the upstream options to require authentication are merged
  (bitaxeorg/ESP-Miner#1796, shufps/ESP-Miner-NerdQAxePlus#656).
