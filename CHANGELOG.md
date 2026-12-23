# Changelog

All notable changes to this project are documented here.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).
From 1.0.0, an incompatible change to anything in
[`docs/stable-surface.md`](docs/stable-surface.md) bumps the **major** version,
a new capability bumps the **minor** version, and everything else bumps the
**patch** version. Before 1.0, breaking changes bumped the minor version.

## [Unreleased]

### Added
- Click a miner's name in the Workers table to open a panel with what the
  miner reports about itself: its own hashrate beside the one the pool works
  out from shares, temperatures, fan, power, efficiency, Wi-Fi signal and
  firmware. Works with AxeOS and firmware derived from it (Bitaxe, NerdAxe,
  NerdQAxe), and with Avalon miners through their cgminer API, without power
  and efficiency. The pool asks the miner only while its panel is open, stores
  nothing, and contacts only private network addresses. New route:
  `GET /api/worker-device?worker=<name>`.
- Efficiency card on the Overview: J/TH and power for the whole pool, from what
  the miners report. The Avalon Nano 3 and Nano 3S do not label their power, so
  theirs is estimated from the rated figures, and the card says how much of the
  hashrate that is. Miners the pool cannot read are counted on the card and left
  out of the figure. While a dashboard is open and in view, the pool asks its
  connected miners once a minute; with none open it asks nothing. New route:
  `GET /api/efficiency`.

### Fixed
- Each new block sent miners two clean jobs about 50 ms apart, because the
  ZMQ listener and the RPC tip poll both reported it and the engine treated
  every report as a new tip. Miners flushed their work twice (SV2 miners got
  two `SetNewPrevHash` messages), the pool called `getblocktemplate` twice,
  and a share for the first job that arrived after the second was rejected
  as stale before it was checked against the network target. In that short
  window a share that solved a block would have been thrown away. The
  detectors now publish the block hash and only a hash not seen before wakes
  the engine. A wake-up for a tip the current job already has goes out as a
  routine job (`clean_jobs = false`), which also removes a second clean job
  at boot.
- A `getblocktemplate` call that failed right after a new block left miners
  on the old tip until the next 30 s refresh. The pool now tries again after
  1 s, then 2 s, 4 s and so on, up to every 30 s. In earlier releases the
  second report of the same block usually hid this.
- A found block, best share or saved payout address whose database write
  failed was never written again, and the next successful write of anything
  cleared "Stats not saving". The record then disappeared at the next
  restart. The pool now writes all records again from memory every 10 s
  until that succeeds, and the warning stays up until then.
- A found block that the node only confirmed through the replay at startup
  was never counted: it was missing from the block count, the last-block
  card and `pool_blocks_found_total`. It is now credited with the time in its
  header, under the worker name `unknown`, since the archive does not record
  the worker. Its file stays in `found_block_dir` until the database has the
  block. A block that reached the node late, at startup or through the
  background retry, and lost its height to another block is not counted.
- When the stats database could not be opened at startup, a payout address
  saved from the dashboard was dropped without a word and the pool paid
  `coinbase_address` from `config.toml`. The pool now reads the saved address
  through a read-only connection in that case, which covers a read-only
  file, a full disk, a write lock and damage elsewhere in the file. If the
  address still cannot be read, mining continues on the `config.toml`
  address, the log has an error naming it, and the dashboard shows **Check
  payout address**. `/api/settings` gains `saved_address_error` (null when
  there is no problem).

### Changed
- ZMQ notifications now use the pure-Rust `zeromq` crate instead of libzmq
  (through `tmq` and `zmq-sys`). The binary no longer contains C++ code:
  release tarballs and the Docker image no longer need `libstdc++6`, and the
  libzmq alignment workaround in `.cargo/config.toml` is gone. "ZMQ listener
  connected" is now logged only after a real handshake with the node; before,
  it was logged even when nothing listened on the endpoint. When the endpoint
  refuses, the first failure is a warning and repeats are logged at debug
  until a connect succeeds. After a node restart the pool subscribes again
  within a few seconds of the node coming back, and a block missed in that
  gap no longer logs "ZMQ never delivered". When a connected subscription
  stays silent through a new block, the pool drops it and subscribes again.
- Minimum supported Rust version raised from 1.90 to 1.98.1. `charming`
  0.7.0, the dashboard chart library, requires it (#208). This only affects
  building from source; release binaries and the Docker image are unchanged.
- Dependency update: `serde`, `serde_core` and `serde_derive` 1.0.229 to
  1.0.230. Upstream yanked 1.0.229 because `serde_core` declared support for
  Rust 1.56 while depending on a `serde_derive` that needs Rust 1.71. The
  pool needs a newer Rust than that and was never affected, but a yanked
  crate in `Cargo.lock` fails the scheduled supply-chain check.
  Lockfile-only (#206).

### Security
- serde_json 1.0.154 to 1.0.157 for RUSTSEC-2026-0650 (a crafted JSON line
  gets past the parser's nesting limit and overflows the stack, which aborts
  the process), RUSTSEC-2026-0649 and RUSTSEC-2026-0659. The pool parses
  every Stratum V1 line with serde_json, so 0650 was reachable by a miner in
  principle, but the line has to be far longer than `max_message_bytes`
  allows: about 85 kB in a test on a 2 MiB stack, against the 4096 bytes in
  `config.toml.example`. Only a pool with `max_message_bytes` raised to tens
  of kilobytes was exposed. The other two advisories need code paths the
  pool does not have (#204).

### Removed
- The Powerball comparison on the Block odds card.

## [1.1.1] - 2026-12-03

Fixes enforce mode leaving miners without a new job until the next block
when Bitcoin Core refused a delta for a transaction with dust outputs. Only
pools running `[template_policy] mode = "enforce"` are affected.

### Fixed
- Template policy, enforce mode: miners could be left without a new job
  until the next block. Bitcoin Core refuses `prioritisetransaction` for a
  transaction with dust outputs; the pool took that refusal for an
  unreachable node, retried it about four times a second, and set no delta
  for the transactions queued behind it, so the template stayed dirty and
  every refresh at the same tip, the 30 s ntime update included, was held.
  Avalon Nano 3 and 3S firmware stopped hashing after a few minutes without
  a job update (up to 31 minutes on the production pool). A transaction the
  node refuses a delta for is now included and not asked about again, and
  the rest of the batch goes on. A template is held at one tip for at most
  30 s, after which it is mined as it is, so miners always get fresh work.
  New counter `pool_template_deltas_refused_total` and
  `template_policy.enforce.deltas_refused_total` in `/stats`; the dashboard
  tile shows refused deltas when there are any.
- The enforce-mode boot warning said a template holding a declined
  transaction is never mined; it now describes the hold limit and the
  new-tip behaviour.
- `docs/stable-surface.md` listed both template policy modes as
  unreleased; they shipped in 1.1.0.

## [1.1.0] - 2026-12-03

Adds template policy (experimental, off by default): observe mode reports
which transactions in a template Bitcoin Knots' data-carrier and token rules
would decline, and enforce mode keeps them out of the blocks the pool mines,
on any node. Enforce mode ran on the production pool from 2026-11-29 against
Bitcoin Core 32.1 before release. Nothing promised in
[`docs/stable-surface.md`](docs/stable-surface.md) changed; with the policy
off, the pool behaves as 1.0.0 did.

### Added
- Template policy, observe mode (experimental). A new optional
  `[template_policy]` section with `mode = "observe"` checks every block
  template against Bitcoin Knots' data-carrier and token rules and records
  what they would decline: `pool_template_declined_*` metrics per rule, a log
  line, a `template_policy` object in `/stats`, and a Template policy tile in
  the dashboard's Network section. Templates, jobs and found
  blocks are unchanged, and the check runs after the job has been sent to
  miners. Off by default; with it off, nothing in `/stats` or `/metrics`
  changes. See `docs/design/template-policy.md`.
- Template policy, enforce mode (experimental). `mode = "enforce"` keeps the
  transactions the rules decline out of the blocks the pool mines, on any
  node. The pool gives each declined transaction a large negative fee delta
  on the node (`prioritisetransaction`), so the node's own block builder
  leaves it out and fills the space with other transactions; the coinbase
  still pays the real fees. It finds declined transactions in templates, in
  a mempool sweep, and in the node's ZMQ `rawtx` feed when the new optional
  `[zmq] rawtx_endpoint` is set. When in doubt it includes: a transaction it
  cannot fetch or classify gets no delta, and a template that still holds a
  declined transaction keeps the current job at the same tip but is mined
  as it is at a new tip, so miners always have work with every payment in
  it, and the pool fetches again after the node's template cache expires.
  Raising a limit and restarting cancels the deltas on transactions the new
  rules accept. If the node ignores the deltas (Knots or Roots with
  `blockprioritysize` above 0), the pool stops enforcing, cancels its
  deltas and says so on the dashboard. Deltas are node-global: anything
  else building blocks from the same node gets the same filter. Turning the
  policy off cancels the deltas at the next start. Requires
  `[zmq] poll_fallback = true`. New metrics `pool_template_deltas_*`,
  `pool_template_delta_ignored_total`, `pool_template_held_total`,
  `pool_template_dirty_tip_jobs_total` and
  `pool_template_policy_refused`, and an `enforce` object inside
  `template_policy` in `/stats`. The dashboard's Template policy tile shows
  the mode and node with a status light, how many transactions are kept
  out and the rules they broke, whether the template being mined is clean,
  and how many templates were held and how many dirty ones were mined at a
  new tip.
- Dashboard top bar with the pool name and network badge, and a side menu
  with icons. On a desktop, the button above Overview collapses the menu to
  its icons, and the choice is remembered; on a phone the top-bar button
  opens the menu as before. The Mining paused, Node stale and Stats not
  saving warnings moved to the top bar, so they stay in view with the menu
  collapsed and, on a phone, without opening the menu (they were hidden
  there until it was opened). The network badge no longer overflows the
  side menu.
- FAQ: guidance for miners that reach the pool over the internet. Plain
  Stratum V1 can be hijacked on the way (attackers used forged internet
  routes against several large pools in November 2026), so remote miners
  should use Stratum V2 with the pool's key pinned, drop plain SV1 backup
  pools, or tunnel SV1 through a VPN. Miners on the same LAN are not
  affected.

### Changed
- Dashboard help links (Help in the menu, the Stats not saving pill, the
  Rejecting note and the Powerball comparison) open the documentation site
  at cbyam.github.io/solo-pool-rs instead of the Markdown files on GitHub.
- `SECURITY.md` now names 1.x as the supported line (it still listed 0.6.x)
  and states that redirection of unencrypted Stratum V1 traffic is a property
  of the protocol, not a pool vulnerability, with a pointer to the FAQ.
- Stratum V2 crates moved to the SRI v1.13.0 set together: `binary_sv2` 8,
  `framing_sv2` 9, `codec_sv2` 8.1, `common_messages_sv2` 10, `mining_sv2`
  13 and `noise_sv2` 2.1. Nothing changes on the wire: the byte-exact golden
  tests pass unchanged and SV1 and SV2 blocks are accepted end to end. The
  Noise decoder now decrypts each 64 KB chunk as it arrives instead of
  buffering a whole frame's ciphertext first, and the pool's
  `max_message_bytes` cap still refuses an oversize frame before reading it.
  Dependabot's grouped update (#182) left `codec_sv2` behind and did not
  build.
- Documentation brought in line with 1.0 and the current code: the README
  warns that Knots 29.4.2 and later left the main chain at block 973,554
  over a coinbase-maturity rule, describes the post-1.0 versioning rule and
  the workspace lint and test commands; the template policy design records
  what has been built.
- Dependency updates: `rusqlite` 0.43 (still linked against the system
  SQLite), `tokio` 1.54.1, `uuid` 1.29.3, `bytes` 1.12.2, `toml` 1.2.3 and
  `anyhow`, `pin-project-lite` 0.2.19 (0.2.17 was yanked), and the Rust and
  Debian base images in the Dockerfile moved to newer digests (#183, #186,
  #195, #196, #197, #198).

## [1.0.0] - 2026-11-25

The first stable release. [`docs/stable-surface.md`](docs/stable-surface.md)
is now the promise: config keys, Stratum V1 and V2 behaviour on the wire,
the HTTP JSON, metric names and labels, files on disk, and the packaging
contract do not change incompatibly within 1.x. 1.0.0-rc.1 ran on mainnet
from 2026-11-15 without a correctness problem, ending a two-month production
soak that began 2026-09-25. No pool behaviour changed since the rc.

### Added
- A documentation site on GitHub Pages: the README, mining guide, FAQ,
  stable surface, changelog and contributing docs in one place, with a
  sidebar and search. Built from the same Markdown files, so the
  repository's own docs are unchanged.

### Changed
- Removed the unused `chrono` dependency after RUSTSEC-2026-0543 marked the
  crate unmaintained. No pool code used it and it is no longer compiled.
  It remains in `Cargo.lock` as an optional, disabled dependency of
  `serde_with` (via the chart renderer), so `cargo audit` carries a
  documented ignore for that entry (#184).

## [1.0.0-rc.1] - 2026-11-14

The 1.0 release candidate. [`docs/stable-surface.md`](docs/stable-surface.md)
lists what 1.0 promises: config keys, Stratum V1 and V2 behaviour on the
wire, the HTTP JSON, metric names and labels, files on disk, and the
packaging contract. It becomes the promise when 1.0.0 is tagged, after the
production soak ends quietly.

### Removed
- The four Prometheus summaries deprecated in 0.6.12:
  `pool_share_difficulty`, `pool_share_validation_duration_ms`,
  `pool_connection_duration_secs` and `pool_vardiff_change_ratio`. Use
  `pool_share_work_total`, `pool_share_validation_duration_seconds`,
  `pool_connection_duration_seconds` and `pool_vardiff_retarget_ratio`
  instead. A dashboard panel or alert on an old name goes blank after the
  upgrade. No metric is exported as a summary any more.

### Changed
- Dependency update: hyper 1.8.1 to 1.12.0, which drops `pin-utils`
  (RUSTSEC-2026-0441, unmaintained). hyper only serves the dashboard and
  `/metrics`; Stratum and the node RPC client do not use it (#169).

### Fixed
- A pool built with AVX code generation could crash with a segfault at
  startup, on its first ZMQ connect. The bundled libzmq declares its internal
  queues 64-byte aligned but allocated them with plain `malloc`; the build now
  makes it use `posix_memalign`. GitHub's current ubuntu-26.04 x64 runners hit
  this, so release tarballs built there would not have started. The v0.6.13
  release binary and Docker image are not affected. The block-acceptance test
  now builds with AVX2 so the case stays covered.
- The Best share card read "no vs net", which looked like a placeholder. It
  now shows the all-time best share as a percentage of network difficulty
  (for example "0.54% of network difficulty").
- Very small percentages on the dashboard (a new install's best share
  against mainnet difficulty) no longer show in exponent form such as
  "6.7e-8%".
- The Powerball comparison on the Block odds card now says it compares
  odds per day against odds per draw.

## [0.6.13] - 2026-10-23

### Changed
- Dependency updates: tokio 1.53.2 to 1.53.3 and serde_json 1.0.151 to
  1.0.154 (#156).

### Fixed
- Two boot warnings no longer fire on a correctly set up Umbrel install. The
  pool warned "MINING IS PAUSED" about the placeholder address in
  `config.toml` before applying the address saved from the dashboard, and
  then mined normally. It now checks after that address is applied, and logs
  which saved address it uses. The warning that `config.toml` holds RPC
  credentials while readable by other users also counted the password Umbrel
  injects through `SOLO_POOL_BITCOIN_RPC__PASSWORD`, although the file's own
  password is empty; values set by environment overrides no longer count.

## [0.6.12] - 2026-10-18

### Added
- Histogram metrics, recorded alongside the summaries they replace:
  `pool_share_validation_duration_seconds`,
  `pool_connection_duration_seconds` (per `worker`) and
  `pool_vardiff_retarget_ratio`. A summary's quantiles cover only the last
  60 seconds and read 0 when that window is empty, which for retargets and
  disconnects is most scrapes. Histogram buckets are cumulative, so
  `histogram_quantile()` works over any range. The new names use base units
  (seconds) per Prometheus convention.
- `pool_share_work_total{worker}`: the credited difficulty of accepted
  shares, summed. `rate(pool_share_work_total[5m]) * 2^32` gives hashrate
  in H/s on the same basis as `pool_hashrate_estimated_hps`, and `sum()`
  totals it across workers.
- `docs/stable-surface.md` gains an "Experimental features" section: a
  listed feature is off by default, warns at boot while on, and may change or
  go away in a minor release until it is promoted. Nothing is listed yet;
  template policy is planned to ship there after 1.0.
- `pool_connections_closed_total{reason}` counts every ended session once:
  `no_auth` (never named a worker), `no_shares` (authorized, never
  submitted) or `shares`. Only `shares` sessions are timed in
  `pool_connection_duration_seconds`, so the sub-second side connections
  cgminer and Avalon firmware open no longer pull those durations toward
  zero.

### Changed
- The Prometheus exporter is built without its default features, which
  brought in a push-gateway client and an HTTP listener the pool never used
  (it serves `/metrics` from its own dashboard server). This removes 32
  crates from the build, among them rustls, aws-lc-rs and ring, so the binary
  carries no TLS code. Nothing it does changes.
- Release, Docker and CI builds run with `--locked`, so a build uses exactly
  the committed `Cargo.lock` and fails if it is out of date instead of
  resolving new versions.

### Deprecated
- `pool_share_difficulty`, `pool_share_validation_duration_ms`,
  `pool_connection_duration_secs` and `pool_vardiff_change_ratio`. They keep
  recording as before and are removed at 1.0. Move dashboards and alerts to
  the replacements above (`pool_share_work_total` for share difficulty).

### Fixed
- `pool_share_validation_duration_ms` and `pool_connection_duration_secs`
  now record fractional values. Both were truncated to whole units before
  recording. Share validation takes well under a millisecond, so nearly
  every sample was 0 (2 ms summed over about 75,000 shares on one pool),
  and sessions shorter than a second, such as the side connections Avalon
  firmware opens, all recorded 0 s. The "Miner session ended" log line's
  `uptime_secs` gains the same precision. Names, types and labels are
  unchanged.

## [0.6.11] - 2026-10-16

### Added
- `docs/faq.md`: what each dashboard warning means and what to check
  (degraded, rejecting, stats not saving, node stale, mining paused), plus
  the questions operators have asked: a Bitaxe falling back on SV2, small
  miners with little hashrate, pinning the pool's identity, block odds. The
  dashboard gains a Help link in the side rail, and the "Stats not saving"
  pill and the Rejects card's miner line link to their answers.
- A stats database that fails to open or stops taking writes now raises an
  alarm. The pool still mines without it, but the failure is logged at
  error level, shown as a red "Stats not saving" pill on the
  dashboard, returned in `/stats` as `stats_store_error`, and exported as
  `pool_stats_store_ok 0`. The next successful write clears it. Until now
  a locked or unwritable file left one warning in the log while found
  blocks, the round and best shares quietly stopped surviving restarts.
- `pool_worker_online{worker}` and
  `pool_worker_last_share_timestamp_seconds{worker}`, refreshed for as long
  as the pool knows the worker, so an alert rule can catch a miner that is
  down, including one that has been down for hours.
- Reject health on the dashboard. Each worker's rejects are judged over the
  last hour: stale shares as a rate (amber at 1%, red at 2%, once there are
  about 200 shares to judge), every other reject as a device fault that
  should never happen (amber at the first, red when repeated). The Rejects
  card turns amber or red and names the worst miner, the Workers card counts
  the miners that need a look, and each flagged worker row carries a tag
  saying why. A miner that recovers clears on its own as the hour rolls
  past, and its row shows "recovered" for a day. `/stats` gains the
  per-worker fields behind it: `last_hour_accepted`, `last_hour_stale`,
  `last_hour_other_rejects`, `last_other_reject_ts` and
  `last_other_reject_reason`.
- `solo-pool-rs --version` (`-V`) prints the version and `--help` (`-h`)
  prints usage; both exit without reading a config. Until now either flag
  was taken as a config path and boot failed.
- `pool_zmq_reconnects_total` counts ZMQ listener reconnects. It had been
  declared since the metrics were introduced but was never written.
- CI checks the build on the declared minimum Rust version (1.90), so a
  dependency that raises it fails a PR instead of a user's build.

### Changed
- The README's BIP110 section is now a short note for Knots users: stay on
  29.3.knots20260507 or earlier, or run Bitcoin Core. Readers on Core no
  longer have to read the August 2026 history to set up a node.
- Pool-wide Prometheus series no longer expire. The 24-hour idle timeout,
  meant to bound the `worker` label, also dropped `pool_blocks_found_total`
  a day after a block (a scraper then saw it restart at 0) and
  `pool_connected_miners` after a day without churn. They are now refreshed
  every 30 seconds, and the counters exist at 0 from boot.
- The example config's vardiff range is now 512 to 4,194,304 (was 4096 to
  65536), so the shipped defaults cover the whole solo range on one pool:
  down to about 10 GH/s before a device's share interval exceeds the idle
  timeout, and up to about 1.2 PH/s on one connection, where the old
  ceiling stopped at about 19 TH/s and left any current Antminer submitting
  shares far faster than the target. `initial_difficulty` stays 4096.
  Vardiff is per connection, so a wide range costs a small miner nothing,
  and shares are credited at the difficulty they cleared, so a lower floor
  does not distort hashrate. Existing config files are unaffected; copy the
  two values to adopt them.
- `[sv2] enabled` defaults to true. A `[sv2]` section without it, or any
  `SOLO_POOL_SV2__*` environment override against a file with no `[sv2]
  enabled`, used to fail at boot with "missing field".
- SV2 `SetupConnection` with a version range that does not include 2 gets
  `protocol-version-mismatch`. A range entirely below 2 used to be accepted
  and answered with a version the pool does not speak.
- An SV2 submit for an unknown or superseded job no longer counts toward
  `max_invalid_shares`, matching SV1. Stale work around a block change is
  expected, and counting it could disconnect a healthy device.
- A pre-release tag (e.g. `v1.0.0-rc.1`) publishes a GitHub pre-release and
  only its own image tag; `latest` and `X.Y` stay on the newest release.
- CI and release builds install the SQLite headers instead of libzmq, which
  none of them linked.
- Stratum V2 dependencies moved to the SRI v1.12.0 set: `binary_sv2` 7,
  `framing_sv2` 8, `codec_sv2` 7, `common_messages_sv2` 9, `mining_sv2` 12
  and `noise_sv2` 2. Upstream reworked the codec and the Noise transport,
  largely as hardening from an outside audit, and every changed crate took a
  new major. The wire format is unchanged: new tests check every message
  the pool sends and decodes against byte layouts written out from the
  spec, independent of the SRI crates, and they pass on both the old and
  the new crates. The authority key file and the public key derived from
  it are unchanged, so a miner that pins the key needs no change.
  `const_sv2` is no longer used; the message type constants come from the
  protocol crates.
- The regtest block-acceptance test in CI now also mines a block over
  Stratum V2 with Noise, pinning the authority key the pool generated, and
  requires the node to accept it. Until now the SV2 job and submit path
  were only covered by unit tests and checks on live hardware.
- The SV2 oversize-frame check counts the bytes a frame has taken rather
  than judging a single read. The new decoder asks for at most one 64 KB
  chunk at a time, so a check on the request alone would silently stop
  working if `max_message_bytes` were raised past 64 KB. The count refuses
  within one chunk of the cap at any setting, and on the header alone below
  one chunk, as before.
- Documentation brought in line with the code again, from a review of every
  doc against it. Build and install instructions drop the libzmq packages
  (libzmq has been compiled into the binary for some time) and name what is
  needed instead: SQLite headers and a C++ compiler to build, `libsqlite3-0`
  and `libstdc++6` to run a release binary, including in the release notes.
  The declared minimum Rust version is now 1.90, which the locked
  dependencies already required. The README describes systemd's restart
  limit, `--rollback` and the cookie path under the service user as they
  behave, and the Docker section notes that the container must be
  restarted after the node renews its cookie. The config example's vardiff,
  invalid-share, authorization-cap, cookie and extranonce comments describe
  the current code. `docs/stable-surface.md` is corrected where it had
  drifted (version-rolling grant, repeated difficulty suggestions, the ntime
  window, per-step handshake deadlines, V2 bans on decrypted size, retry
  and rejection handling, summary rather than histogram metrics, the
  24-hour share log, extra `/stats` fields) and its open-items list now
  holds only what is still open. The README's architecture map and release
  steps move to CONTRIBUTING.md.
- Dependency updates: tokio 1.53.1 to 1.53.2, tokio-util 0.7.19 to 0.7.20,
  toml 1.1.6 to 1.1.8, uuid 1.26.1 to 1.28.0 and thiserror 2.0.20 to 2.0.21
  (#142), and the Docker image's Debian trixie base moves to its current
  digest (#143).

### Fixed
- An SV1 share with the wrong extranonce2 length is answered with
  "Wrong extranonce2 size: got N bytes, expected M" instead of "Unknown
  problem", so mis-sized firmware says what is wrong in its own log. The
  error code stays 20.
- Environment overrides now show in the log (`Config override from
  environment: section.key`). The lines were emitted before logging was set
  up, so they never appeared.
- `packaging/install.sh --list` now marks the active version. A trailing slash
  in the path comparison had kept the marker from ever showing.

### Security
- rustls 0.23.45 to 0.23.46 for RUSTSEC-2026-0346 (client session `Debug`
  output exposes TLS secrets), RUSTSEC-2026-0347, RUSTSEC-2026-0348 and
  RUSTSEC-2026-0349. rustls is only a transitive dependency of the
  Prometheus exporter and the pool never opens a TLS connection through it,
  so there was no exposure (#144).

## [0.6.10] - 2026-09-24

### Added
- `pool_vardiff_retargets_total{worker,direction}` counts retargets up and
  down per worker. `pool_vardiff_change_ratio` is exported as a summary over
  a one-minute rolling window, and retargets are sparse enough that its
  quantiles usually read 0, so the retarget rate was not visible.

### Changed
- Vardiff judges a miner on the work its shares proved, the sum of their
  credited difficulties, instead of counting them. Counting assumed every
  share was mined at the session's current difficulty, which is false for
  in-flight work landing after a raise (the window looked fast and the
  difficulty was raised again, a ratchet) and for hardware that never
  follows `set_difficulty` (forty floor shares looked like forty shares at
  the assignment and drove the device to the ceiling). Both now settle at
  the rate the shares support.
- Each retarget judges the trailing 20 × `target_share_time_secs` of that
  work (five minutes at the default 15s target), not only the shares since
  the previous retarget. One 90s interval holds about six shares, and a rate
  read off six Poisson arrivals is off by about 40% one standard deviation
  of the time; twenty shares bring that to about 22%. Because a worker's
  share record carries across a reconnect, a returning miner's first
  retarget is judged on its real rate rather than on a few fresh shares.
- The 5% retarget deadband is replaced by a 1.5x hysteresis band, and a
  retarget outside it moves by the square root of the observed ratio (half
  the distance in log terms) unless the miner is more than 3x off, where it
  moves by the whole ratio as before. A full step on a noisy reading put the
  miner off target for real, and the next retarget usually reversed it, so
  a converged miner saw its difficulty swing roughly ×2 and back.
  `max_retarget_factor` still limits every step.
- Retargets run on a timer per session instead of after each inbound
  message. Once mining, a miner sends little but shares, so one whose
  difficulty was too high went unjudged until its next share arrived. A
  window with no shares is judged as if one share had landed at its end,
  the smallest drop the silence supports, limited by `max_retarget_factor`,
  instead of a fixed halving.
- rusqlite bumped from 0.29 to 0.40. Newer rusqlite refuses `u64` at the
  SQLite boundary (SQLite integers are `i64`), so the stats store now converts
  timestamps and difficulties explicitly at each read and write. Writes
  saturate at `i64::MAX`, which keeps the monotonic `?1 > column` guards
  correct where a wrapped negative would not have; a negative value read back
  is reported as a conversion error rather than clamped. The on-disk schema
  is unchanged.
- Minimum supported Rust version raised from 1.75 to 1.85, required by the
  hashlink and hashbrown versions rusqlite 0.40 pulls in. Every build path
  (CI, release, Docker) already tracks stable.
- The Docker image moves from Debian 12 (bookworm) to Debian 13 (trixie)
  for both the build and runtime stages. Bookworm's regular security
  support has ended; trixie is the current stable release. Both base images
  are pinned by digest, and Dependabot now tracks them, so a patched base
  image arrives as a PR and reaches `:edge` on merge instead of waiting for
  the next release.
- The runtime image no longer installs `libzmq5`. The binary never linked
  it: zmq-sys compiles libzmq from source and links it statically. It
  installs `libstdc++6` directly instead, which the static libzmq needs and
  which `libzmq5` had been pulling in. One fewer package in the image to
  collect advisories. The compose file, environment and volumes are
  unchanged.
- The dashboard's round-effort bar is gone, replaced by a one-line footnote
  under the hero row. The bar showed credited work over network difficulty as
  a fill from 0 to 100%, which does not survive contact with solo-scale
  hashrate: a round runs centuries in expectation, so the figure sits in the
  fourth decimal place and `toFixed(2)` rendered it as a flat `0.00%` that
  never visibly moved. It also duplicated the block-odds card directly above
  it, which covers the same ground forward-looking and correctly framed,
  while the bar's progress-toward-100% shape invited the gambler's fallacy
  that a long round is somehow "due".
- The footnote keeps what the bar's numerator was actually good for: total
  difficulty-work this round, and that work spread over the round's length.
  The latter is the longest-baseline hashrate figure on the page, so it
  cross-checks the rolling 10m/3h/24h windows and catches a worker that has
  been quietly dropping shares.
- Effort still appears for a round that closed, where it is a real luck
  figure. `fmtPct` now keeps two significant digits below 0.01% so a lucky
  solo round does not render as `0.00%`.
- README states that SV2 serves extended channels only and what a Bitaxe
  set to "standard" sees when it is refused (#113).
- Dependency updates: dashmap 5 to 6 (#106), toml and uuid patch
  releases (#112), and rand 0.8.6 to 0.8.8 (#128). The rand 0.8.7 fix
  concerns deserializing `UniformChar` behind the `serde1` feature, which
  the pool does not enable.

### Fixed
- A miner restart no longer resets its 3h and 24h hashrate columns. The
  share record every window is computed from lived in the connection, so a
  new session seconds after the old one closed started each window empty:
  the long windows dropped to the 60s figure and took hours to climb back,
  while the shares they should have covered had all been accepted and were
  merely forgotten. A closing session now parks its record with the stats
  collector under the worker name and the worker's next session adopts it
  on authorize, so each window again reports the shares actually inside it.
  The offline decay is unchanged: a worker that stays away sees each window
  empty out at its own width, and a reconnect after a long outage finds
  only the shares that really fall inside each window. The record is
  dropped with the worker's other maps after a day offline.
- The same windows now survive a pool restart. Accepted shares are queued
  in memory and written to a new `share_log` table in the stats database
  every ten seconds and once more at shutdown, off the share path, and a
  worker that returns with no record in memory rebuilds one from the log.
  Rows older than 24h are pruned on each flush, so the table holds about
  six thousand rows per miner per day at the default share target. The
  table is created on first boot with `CREATE TABLE IF NOT EXISTS`; older
  binaries ignore it. Pools running without a stats database are
  unaffected. An unclean stop loses at most the last ten seconds of shares.

### Security
- rustls 0.23.37 to 0.23.45 for RUSTSEC-2026-0285 (TLS 1.3 handshake
  messages accepted across encryption level boundaries). rustls is only a
  transitive dependency of the Prometheus exporter and the pool never opens
  a TLS connection with it, so there was no exposure; the daily
  supply-chain check is green again (#117).

## [0.6.9] - 2026-09-08

### Changed
- Stratum V2 dependencies moved up to the current SRI set: `binary_sv2` 6,
  `framing_sv2` 7, `codec_sv2` 6, `common_messages_sv2` 8 and `mining_sv2`
  11. These crates are released as a matched set and each new major needs
  the matching `binary_sv2`, so Dependabot's one-crate-at-a-time PRs could
  not build; they are now grouped as `sv2-stack`. `const_sv2` and
  `noise_sv2` are unchanged, so the Noise handshake is untouched. Verified
  against live hardware on both protocols, including a Noise-only
  NerdQAxe++, across a chain-tip change with no rejected or stale shares.

### Fixed
- The `ZMQ never delivered it` warning fired on roughly half of all blocks
  while the subscription was working perfectly. The poll learns of a block up
  to one interval after it connects, so a healthy ZMQ is routinely stamped
  *earlier* than the observation it belongs to, and with both stamps kept as
  whole seconds the verdict came down to whether a second boundary happened to
  fall in that sub-second gap. Measured on the live pool: ZMQ beat the poll by
  ~0.5 s on 5 of 6 blocks, and the node had delivered every one of the 43
  blocks out of 97 that the pool reported as silent. The verdict now allows a
  poll interval plus a second of slack, so it tracks `poll_interval_ms` rather
  than assuming the 1000 ms default. A genuinely silent subscription is still
  caught at any interval. Only the warning and `pool_rpc_fallback_used_total`
  were affected; the new-job signal never depended on this.
- `/metrics` served an empty body. Bumping `metrics` to 0.24 on its own left
  `metrics-exporter-prometheus` 0.15 and `metrics-util` 0.17 pulling `metrics`
  0.23, so the pool emitted into one global registry and the exporter read
  another. Nothing failed: the build was green, every test passed, and the
  endpoint returned 200 with nothing in it. The exporter moves to 0.18 and
  `metrics-util` to 0.20, which put the whole stack back on one `metrics`, and
  a test now renders through the exporter so a future split fails to compile
  instead of silently emptying the endpoint. `deny.toml` allows Zlib for
  `foldhash`, which arrives with `metrics-util` 0.20.

## [0.6.8] - 2026-09-06

### Fixed
- The dashboard's chain tip, coinbase value, transaction count and network
  difficulty no longer sit at zero until a miner connects. Sessions used to
  publish those values when they forwarded a job, so a pool with no miner,
  the state of every fresh install, showed a chain tip of 0, an empty
  reward, and a round-effort bar waiting for a difficulty the node had
  already supplied. The template engine, the single writer of template
  state, now publishes them on every job it builds, along with the
  Prometheus job-height gauge.

### Changed
- Documentation brought in line with the code, from the review that produced
  `docs/stable-surface.md`: SECURITY.md names 0.6.x as the supported line;
  the README's systemd section installs through `packaging/install.sh` and
  lists the three state paths the hardened unit needs; the Docker quick
  start mounts a data volume and says which paths to point at it; the
  feature table no longer claims `minimum-difficulty` or
  `subscribe-extranonce`; the route table gains the reset route and the
  full local-suffix list; the metrics table shows the `worker` label and
  the 24-hour series eviction; the image tag is documented without a `v`
  and the release notes now print the right `docker pull` line; the config
  example no longer says rate limits ban, and describes the coinbase-tag
  limit and the stats database accurately.

## [0.6.7] - 2026-09-06

### Added
- `[logging] log_max_files` (default 14): how many daily log files to keep
  when `log_dir` is set. The oldest is deleted when a new day's file opens,
  so a file-logging install has bounded disk use without logrotate. The
  systemd unit now ships with `LogsDirectory=solo-pool-rs` enabled, so file
  logging under the unit is just `log_dir = "/var/log/solo-pool-rs"`.
- `docs/stable-surface.md`, a draft of the 1.0 stability promise: the
  configuration keys, wire behaviour, HTTP routes and fields, metrics, files
  on disk, packaging contract and process behaviour it will cover, what it
  excludes, the deferred stances, how changes are classified after 1.0, and
  the list of places where the code or docs still disagree with the text.
- Round effort on the dashboard: a bar under the pool hashrate showing the
  credited share difficulty submitted since the last block this pool found,
  as a share of one average block's work at the current network difficulty.
  The footer names the round's opening date and, once a block has been
  found, the effort the previous round closed at. The blocks-found count and
  the round's work now persist in the stats database (`found_blocks` table,
  two new columns on `pool_stats`), so neither resets on restart.
- Node health on the dashboard: the rail and the Chain tip card show the age
  of the newest block template, with a "Node stale" pill when the pool has
  not built one from bitcoind in 90 seconds. The template engine refreshes
  on every block and every 30 s, so a frozen age means the RPC is not
  answering; previously the chain tip just stopped moving.
- Blocks the pool found are marked on the hashrate chart, and a "Blocks
  found" tile replaces the pool-uptime tile (uptime stays in the rail).

- Fuzz targets for the two parsers that face unauthenticated peers: the
  Stratum V1 line parser and dispatch, and the three Stratum V2 message
  decoders. A CI job runs each for 90 seconds on any change to the protocol
  code and for 15 minutes weekly. To support them the crate now also builds
  as a library; the binary is unchanged.

### Changed
- Dashboard empty states say what they mean: "None yet" with the expected
  wait ("About every N years", the hashrate it assumes in the tooltip)
  instead of three dashes, and "Expected wait: about N years" instead of
  "Yearly: 1 in N".
- `PoolStats::share_accepted` takes the credited difficulty alongside the
  hash difficulty, and `block_found` takes the height; both are internal.
- The dashboard's worker table is built with DOM calls and `textContent`
  instead of HTML strings. Worker names are miner-supplied; building nodes
  removes the escaping step rather than keeping it correct, and a test now
  refuses any `innerHTML` in the page.
- The regtest block-acceptance test grinds to the job's own network target
  instead of a difficulty-1 share. The pool checks the network target before
  the share target, so on regtest about one hash in two is a block and the
  test finishes in seconds. The difficulty-1 grind cost 2^32 hashes and timed
  out on slow CI runners, the source of the long-standing rerun-passes flake.
- Dependencies: tmq 0.5, toml 1.1, thiserror 2, and the grouped minor and
  patch bumps (tokio 1.53, bitcoin 0.32.102, and others); GitHub Actions
  checkout v7, upload-artifact v7, download-artifact v8, github-script v9.

### Removed
- The BIP110/RDTS card on the dashboard. It showed whether the node's
  templates set version bit 4 so an operator could see which side of the
  soft fork their node was on. The fork resolved in August 2026: enforcing
  nodes stalled on a minority chain, and every node on the live chain now
  reads "Not signaling" permanently. A stranded node is better spotted by
  its frozen chain tip, which the README describes. `template_version`
  stays in `/stats` as raw data.

### Fixed
- The "Tip changed but ZMQ has been silent" warning no longer fires on a
  healthy node. The RPC poll runs every second, and the node's hashblock
  notification leaves through its validation callback queue, which can lag
  the RPC-visible tip by a few seconds when busy. When the poll won that
  race the old check compared against the previous block's ZMQ message and
  declared the subscription dead. The poll now gives ZMQ ten seconds to
  deliver its own notification before warning, and the rpc-fallback metric
  counts only genuine silence. The new-block signal is unchanged and still
  goes out on the first sighting.
- `log_dir = ""` logs to stdout as the config comment promised. An empty or
  whitespace-only value was `Some("")`, not unset, so the pool created a
  rotating log file in its working directory.
- The hashrate chart shows downtime as a gap instead of a dip. The recorder
  wrote a sample at boot, before any miner had reconnected, and the chart
  joined it to the shutdown sample as a slope down to zero that never
  happened. The boot sample is gone, and the chart endpoint inserts a null
  wherever two samples are more than 25 minutes apart, which ECharts draws
  as a break in the line and the area. A recorded zero (pool up, miners
  gone) still draws as zero.
- The Docker image builds again. The dependency-caching stage stubbed only
  `src/main.rs`; with the crate now also a library, Cargo needs `src/lib.rs`
  to exist too, and the `:edge` build broke on the first push after that
  change. Tagged releases were not affected.
- The hashrate estimate credits each share with the difficulty threshold it
  is known to have been mined against instead of the session's assigned
  difficulty regardless. Shares are accepted at the pool floor because some
  hardware fixes its threshold at connect time and never follows
  `set_difficulty`; such a device was credited with the assigned difficulty
  anyway, overstating it by assigned divided by floor (up to 256× with the
  default range) and pushing that figure into the persisted all-time
  best-hashrate watermark. A hash that clears the assignment is credited
  with it, one that clears only the previous assignment (in-flight work
  across a retarget) with that, and anything else with the floor. Miners
  that follow `set_difficulty` see no change. An all-time best hashrate
  recorded under the old accounting is not recomputed; clear it with
  `POST /api/reset-best-hashrate` if it looks implausible.

## [0.6.6] - 2026-09-05

### Added
- Found blocks whose submission was never confirmed are replayed at the next
  start. The pool already archived every found block's hex before the first
  `submitblock`, but nothing read the archive back: a restart during the
  two-hour retry window left the block on disk until someone submitted it by
  hand. Now a confirmed block's file moves to `found-blocks/submitted/`, a
  block the node rejects outright moves to `rejected/`, and anything still at
  the top level on boot is resubmitted, off the boot path. The node answers
  "duplicate" for a block it already has, so the replay is safe to repeat.
- Graceful shutdown on SIGTERM and Ctrl-C. The listener stops accepting, a
  final hashrate snapshot is written (up to ten minutes of history used to be
  lost to the snapshot cadence), and any inline block submission gets five
  seconds to reach the node before the process exits.

### Changed
- Dependabot now opens weekly PRs for Cargo and GitHub Actions updates,
  grouping minor and patch bumps and keeping each major bump separate, so
  version drift is handled incrementally rather than at the next advisory.
- Rate-limit violations no longer ban. Exceeding the per-IP connection rate
  is refused and exceeding the per-session message rate disconnects, as
  before, but neither adds the address to the ban list. Both limits are
  self-enforcing, and what trips them is honest firmware reconnecting after
  a pool restart: the retry burst tripped the limit, the ban expired, the
  queued retries tripped it again, and a miner with one bad minute looked
  permanently banned. Only an oversize SV1 line or SV2 frame bans now, which
  no honest firmware sends, so `ban_duration_secs` is safe to set to a short
  value again; the example config uses 300. Blank keepalive lines no longer
  draw a message-rate token. New Prometheus counters `pool_bans_total{reason}`
  and `pool_connections_refused_total{reason}` make the next incident a
  dashboard query rather than a journal grep.

### Fixed
- Pool writes to the stats database wait up to five seconds for a lock held
  by another process (an operator in the `sqlite3` CLI) instead of failing
  at once.
- Share validation no longer throws away a consensus-valid block. Two
  ordering problems on the block-found path: the ntime floor was the
  template's `curtime` rather than the consensus floor (GBT `mintime`,
  median-time-past + 1), so a miner whose clock lagged the pool's by a few
  seconds had any block found in that gap rejected as "ntime out of range"
  before the hash was computed; and the pool's share target was checked
  before the network target, which on regtest and signet (where the network
  target can be the easier of the two) reported a block as "low difficulty".
  The floor is now `mintime`, the ceiling stays `curtime + 7200`, and the
  network target is checked first. The regtest block-acceptance test now
  mines with ntime one second below curtime so a real node proves the
  relaxed floor.
- Duplicate-share detection now keys on the 80-byte header hash instead of
  the submitted fields. The old key included the job id, but the 30 s ntime
  refresh mints a new job id over byte-identical template content and the
  ntime window spans every live job, so one proof-of-work could be resubmitted
  once per live job id (up to 8 credits) and inflate hashrate, vardiff, and
  the persisted all-time best-hashrate watermark. Renegotiating the
  version-rolling mask mid-session opened a smaller variant of the same gap.
  No funds were at risk; a solo pool pays only on found blocks. The check now
  runs after validation, when the hash is known, so replays cost the pool one
  validation before rejection and count toward the invalid-share disconnect.
- `[vardiff]` is validated at boot. An inverted `min_difficulty > max_difficulty`
  pair previously passed config loading and then panicked inside `u64::clamp`
  on every retarget and every `mining.suggest_difficulty`, dropping each miner
  shortly after it connected. A zero floor, a zero target share time or
  retarget interval, and a `max_retarget_factor` that is below 1.0 or not
  finite are now refused with a message naming the key.
- An SV2 `OpenExtendedMiningChannel` that is refused for asking more
  extranonce than the pool reserves now leaves the session untouched. It
  used to clear the worker identity and consume an authorization slot before
  checking the request, so a refused re-open on a live channel left the
  channel open with no worker: shares validated under "?", and the stats
  maps marked the real worker offline.
- The SV2 authority key file is written through an owner-only sibling
  scratch file that is fsynced and then linked into place, so the key path
  only ever holds a complete key or nothing. A crash between create and
  write used to leave an empty or partial file that parsed as a corrupt key
  and failed every later boot until deleted by hand. An existing key is never
  overwritten.

### Security
- The stats SQLite file is set to mode 0600 on open. SQLite created it under
  the process umask, typically world-readable, and it holds the payout
  address and per-worker history.
- The Bitcoin RPC URL is logged with any `user:password@` userinfo redacted,
  in the startup line and in the URL parse error.
- The pool warns at startup when the config file holds explicit RPC
  credentials (a `password` key or userinfo in the URL) and is readable by
  other local users, naming the file and the `chmod 600` to run.
- The pre-authorization deadline on both stratum protocols is now absolute,
  measured from connect (SV1) or from the end of the Noise handshake (SV2),
  instead of resetting on every inbound message. A peer could previously hold
  one of the bounded global connection slots forever by sending a blank line
  or an unknown SV2 message every few seconds without ever authorizing or
  opening a channel; a few dozen such peers exhausted `max_connections`.
- The SV2 Noise reader now compares a frame's declared length against the cap
  before growing its buffer. The check used to run after the decoder had
  already resized to the attacker-chosen 24-bit length, so one header could
  cost up to 16 MB per connection. An oversize frame now also bans the peer,
  the same as an oversize SV1 line; other decode failures still just
  disconnect.
- The per-IP connection rate limiter and the ban list each cap the number of
  addresses they track (65,536). Both key on the exact peer address, so a
  routed IPv6 prefix supplied unlimited fresh keys between five-minute prunes.
  Keys stay exact rather than moving to a /64, because on a LAN pool a prefix
  key would let one bad device throttle every IPv6 miner on the segment.
- The dashboard's ECharts script tag now carries a Subresource Integrity
  hash and the page is served with a Content-Security-Policy. Before this, a
  compromised CDN or an on-path rewrite of the cleartext script could run
  JavaScript with the dashboard origin's access to the mutating routes.
  Scripts are limited to this origin and jsDelivr (with the hash pinned),
  XHR to this origin and CoinGecko, and no site may frame the page.
- The mutating dashboard routes (`POST /api/settings`, which changes the
  payout address, and `POST /api/reset-best-hashrate`) now refuse requests
  whose `Host` header is a public DNS name, and requests whose `Origin` names
  a different site. Before this, a web page opened on the LAN could re-point
  its own domain at the pool's address after loading (DNS rebinding) and
  redirect all future block rewards with one same-origin fetch; a plain
  cross-site form POST could clear the best-hashrate watermark. IP literals,
  `localhost`, single-label names and reserved local suffixes (`.local`,
  `.lan`, `.home.arpa`, `.internal`, ...) are accepted without configuration.
  Any other name the dashboard is reached by, such as a Tailscale name, goes
  in the new `[metrics] allowed_hosts` list. Read-only routes are unchanged.
- h2 bumped from 0.4.13 to 0.4.16 for RUSTSEC-2026-0258, unbounded processing
  of empty DATA frames sent by a peer. Reached transitively through hyper,
  which serves the dashboard and metrics endpoints; axum's server accepts
  cleartext HTTP/2, so a LAN client could exercise the flaw against port 9090.
  The stratum ports do not use hyper and were never affected. Lockfile-only.

## [0.6.5] - 2026-08-11

### Changed
- The README documents node-build choice after the August 2026 BIP110/RDTS
  split: which builds follow the majority chain, why RDTS-mandatory Knots
  builds (20260508 and later) must not be deployed while the minority chain is
  stalled, and the distinction that matters for data filtering: policy shapes
  your own templates on any build, only consensus enforcement strands a node.
- The E2E matrix no longer tests the RDTS-mandatory Knots build. The entry
  existed to pre-clear a node upgrade that is now off, and the coinbase-only
  test block never exercised RDTS rules anyway. Deployed Knots and current
  Core remain.

### Security
- serde_with bumped from 3.18.0 to 3.21.0 for GHSA-7gcf-g7xr-8hxj, a panic in
  KeyValueMap serialization on empty entries. Reached transitively through
  charming; nothing in this codebase or in charming uses KeyValueMap, so there
  was no live exposure. Lockfile-only.
- anyhow bumped to 1.0.104, which ships the fix for RUSTSEC-2026-0190, and the
  ignore entries for that advisory are dropped from audit.toml and deny.toml.
  cargo audit now runs with an empty ignore list.

## [0.6.4] - 2026-08-05

### Fixed
- A chain tip that moved without a ZMQ notification no longer leaves miners
  working a dead prevhash. Two defects combined here. ZMQ's `connect` is lazy
  and returns success for an endpoint with nothing listening (wrong port, a
  node started without `-zmqpubhashblock`, a firewall), after which the
  subscription blocks forever without ever reporting an error, so the polling
  fallback could not engage in the one case it existed for. Separately, the
  periodic 30-second template refresh never compared prevhashes, so a tip
  change first noticed there went out as `clean_jobs = false`, telling miners
  they could keep their current work. Shares against the retired job kept
  validating, and a block found on it would have been rejected by the node.
  The tip comparison now lives in the refresh itself, so correct invalidation
  no longer depends on ZMQ being healthy.
- Stratum messages split across TCP segments are no longer corrupted. The line
  reader consumed bytes before the newline arrived but cleared its buffer on
  entry, and the session loop races that read against job broadcasts, so the
  read is routinely cancelled mid-line. A `mining.submit` arriving in two
  segments with a `mining.notify` in the gap lost its first fragment, failed to
  parse, and disconnected the miner. A block-winning share arriving that way
  was lost until the miner reconnected.
- SV1 now rejects a `mining.submit` whose extranonce2 is not the width the
  session was given. On a width mismatch the coinbase splice silently left the
  extranonce region zeroed, producing a coinbase the miner could predict, so
  one share mined at the difficulty floor could be replayed under unlimited
  distinct extranonce2 values: identical hash, passing target check, and a new
  duplicate-detection key every time. The SV2 path already guarded this.
  Mis-sized firmware now also gets a named error instead of a stream of
  "low difficulty" rejects ending in a disconnect.
- Share duplicate-detection keys are built from the fields validation actually
  uses. When version rolling was not negotiated the submitted version bits are
  discarded before validation, so replaying one share under version bits 1, 2,
  3 and so on produced the identical header each time and a distinct key each
  time.
- Found-block hashes are reported in the byte order `bitcoin-cli` and block
  explorers use. The found-block log, the archive filename, the submission
  logs and the dashboard all showed the reversed form, so nothing an operator
  saw during a block find would have matched the node. Submission itself was
  unaffected.
- `[bitcoin_rpc] timeout_secs` is applied. It was parsed and then never passed
  to the RPC client, so the transport default of roughly 15 seconds governed
  every call including the inline `submitblock` attempts, and tightening the
  value did nothing. Values below 5 seconds are raised to that floor with a
  warning rather than refused, so a pool that had been running on a low, inert
  value keeps starting; the floor exists because the timeout now covers block
  submission and full-block validation can take seconds.
- A panic inside a miner session no longer leaks its connection slot. The
  global connection budget was released by straight-line code after the session
  returned, so an unwinding task kept its slot forever and `max_connections`
  ratcheted downward until the pool refused every miner and only a restart
  recovered.
- A share against a job that aged out of the history window no longer counts
  toward the invalid-share disconnect counter. A job explicitly retired by a
  clean job was already exempt, and an aged-out job returns the same error to
  the miner, but only the latter counted: a miner legitimately continuing on a
  non-clean job was disconnected after `max_invalid_shares` submissions.
- The windowed hashrate estimate no longer divides by the gap between shares,
  which could make it arbitrarily large. It measured elapsed time from the
  oldest share inside the window, so a session that submitted a few shares
  close together and then went quiet collapsed the time base: two shares 155
  microseconds apart in the ten-minute window produce a reading of roughly
  2.3e17 H/s. Because the all-time best-hashrate watermark is a monotonic
  maximum written to SQLite, one such reading stood forever and no honest
  measurement could ever reach it again. On the developer's own pool the stored
  watermark was 814 times the highest rate observed across 17,614 recorded
  samples.

  The estimate now divides accumulated share work by the period actually
  observed: the whole window once the session is that old, and the session's
  age before then. A fixed observation period cannot collapse, so the figure is
  bounded by the work genuinely proven and can only read high if the shares were
  really submitted. Nothing is reported during the first 30 seconds of a
  session, when there is not yet a meaningful time base.

  Expect dashboard hashrate readings to change, most visibly on the short
  windows. The new figures are the correct ones.
- Added a `POST /api/reset-best-hashrate` endpoint to clear the all-time
  best-hashrate watermark, gated behind `[metrics] allow_runtime_settings` like
  the other mutating routes. Needed because the watermark only ever moves up, so
  a value recorded from the estimator fault above cannot otherwise be cleared.
  The reset is deliberately manual: silently rewriting an all-time record is not
  something an upgrade should do on the operator's behalf. Best-share records
  are untouched, being proof of work actually performed.
- Repeated `mining.suggest_difficulty` messages can no longer postpone
  retargeting indefinitely. Each one reset the retarget window, so a client
  suggesting more often than `retarget_interval_secs` could pin itself at the
  difficulty floor for the life of the session. The first suggestion still gets
  a fresh window and later ones still set the value.
- A malformed transaction id in a block template is reported as a recoverable
  error instead of aborting the template engine's task, which previously left
  the pool serving one frozen job for the rest of the process lifetime.
- Configurations that would make every found block invalid are rejected at
  boot. The coinbase scriptSig has a 100-byte consensus limit and nothing
  checked it, so an over-long `coinbase_tag` left the pool looking healthy,
  accepting shares, until a block was finally found and rejected with
  `bad-cb-length`. The total extranonce width is also bounded at 32 bytes,
  which SV2 channel setup requires, and `extranonce1_size` must be non-zero so
  sessions do not all search identical space. These three refuse only
  configurations that could never produce a valid block or a working SV2
  channel, so no working deployment is affected.

### Changed
- The RPC tip poll now runs continuously alongside ZMQ rather than only after a
  ZMQ failure, because a subscription cannot be proven live from the pool's
  side. It signals only when the tip hash actually changes, so with healthy ZMQ
  it costs one `getbestblockhash` per `poll_interval_ms` and nothing else.
- `pool_rpc_fallback_used_total` now counts tip changes observed while ZMQ was
  silent, rather than the listener returning an error, and a warning naming the
  relevant config key is logged alongside it. A silently dead subscription is
  visible instead of invisible. Alerting on this metric may begin firing on
  deployments where ZMQ was never delivering.

## [0.6.3] - 2026-08-05

### Added
- BIP110/RDTS card on the dashboard: shows whether the node's block templates
  set version bit 4, read live from the current template. The pool copies the
  block version from the node, so the card reflects the node's stance, not
  anything the pool decides. It exists so an operator can see which side of
  the RDTS deployment their node is on, and, once enforcement starts, whether
  they are still connected to a node that followed a minority split. Expected
  to be removed once the deployment settles.

### Removed
- The unused `[zmq] rawtx_endpoint` config field. The pool only consumes
  `hashblock` notifications; the raw-transaction stream was never read.
  Existing configs that still set the key keep working (unknown keys are
  ignored), and `zmqpubrawtx` is no longer suggested in the docs.

### Fixed
- The per-worker Prometheus hashrate gauge (`pool_hashrate_estimated_hps`) no
  longer freezes at its last value when a miner disconnects. A background task
  re-pushes the same decayed 10-minute estimate the dashboard shows, so the
  gauge reads zero within ten minutes of a worker going offline instead of
  holding its last live value until the exporter's 24-hour idle timeout.
  Grafana graphs built on the gauge now match the dashboard.
- SV2 setup rejections now answer with a spec-compliant `SetupConnection.Error`
  before disconnecting, covering all three spec error codes:
  `unsupported-protocol` for non-mining sub-protocols (such as a Job
  Declarator Client), `protocol-version-mismatch` for version ranges the pool
  cannot serve, and `unsupported-feature-flags` for devices that require
  standard jobs or work selection (the pool serves extended channels only and
  does no job declaration; such a device previously stalled at channel open).
  Previously the connection was closed without a reply, which a conformant
  client could not distinguish from a network fault. Malformed payloads still
  disconnect immediately.

## [0.6.2] - 2026-07-10

### Added
- Market card: 24-hour price change shown as a green/red percentage under the
  BTC price, and the price digits pulse green or red on each tick by
  direction (fetched from CoinGecko every 60 seconds, with the 24h-change
  field on the same request). A quote-currency selector (USD, EUR, GBP, CAD,
  AUD, CHF, JPY) persists in the browser like the theme choice.
- Mobile layout: below 880px the nav collapses into a hamburger drawer
  (brand left, menu button right; links, Connect/Settings, Raw metrics,
  Theme, and Uptime inside). The workers table now scrolls horizontally
  inside its panel instead of stretching the whole page, and on phones the
  Mode, Vardiff, 3h/24h hashrate, Best share, and Uptime columns are hidden
  so the essentials fit without scrolling.

### Fixed
- **Offline workers no longer freeze the pool hashrate.** Windowed hashrate
  estimates are only recomputed while a miner's session is delivering traffic,
  so a disconnected worker's last values stayed in the dashboard totals
  unchanged until eviction (up to 24 hours). Offline workers' estimates now
  decay linearly out of each window: the 60s figure reads zero after a minute
  offline, 10m after ten minutes, 3h after three hours, 24h after a day. The
  decayed values feed the dashboard totals, the per-worker rows, the hashrate
  history chart, and the best-hashrate watermark. Online workers and
  reconnects behave as before.
- **Dead miners are detected in about a minute instead of 15-20 minutes.**
  A powered-off miner sends no TCP FIN, and two intended defenses were not
  working: the accept path claimed to enable TCP keepalive but only set
  TCP_NODELAY, and the per-session idle timeout was reset by every job
  broadcast (the timeout future is recreated each `select!` iteration), so it
  never fired for a dead peer still being sent jobs. Detection was left to the
  kernel's retransmission budget on job writes (15-20 minutes with Linux
  defaults). Accepted sockets now get real TCP keepalive (probe after 60s
  idle, every 10s, 3 tries) plus `TCP_USER_TIMEOUT` (90s, Linux) bounding
  unacked job writes, and the idle timeout in both session loops (SV1 and SV2)
  anchors on the last inbound message, so `idle_timeout_secs` now works as
  documented. Note for very small hardware: the broken timeout also never
  disconnected legitimate miners whose share interval exceeds
  `idle_timeout_secs` (default 300). If your vardiff floor puts a miner's
  expected share pace above that, raise `idle_timeout_secs`.

## [0.6.1] - 2026-07-05

### Added
- **Per-reason reject breakdown on the dashboard.** Each worker's rejected
  shares are now counted by reason (stale, duplicate, low difficulty, unknown
  job, bad extranonce, invalid) in the in-memory stats and exposed via
  `/api/stats` (`worker_states[].reject_reasons`). The Rejects tile shows the
  pool-wide breakdown next to the stale rate, and hovering a worker's rejected
  count in the workers table shows that worker's breakdown. Counters reset on
  restart.
- Hide/Show toggle on the hashrate chart panel. The choice persists in the
  browser (localStorage, like the theme), and while hidden the dashboard skips
  the periodic chart fetch; expanding re-fetches immediately.

### Changed
- New-block indication on the Chain tip card: the height now pulses in the
  accent color (two beats), replacing the green background flash.

### Fixed
- Per-worker rejected counts previously missed `job_not_found` rejects (SV1
  and SV2) and `bad_extranonce` rejects (SV2); only the pool-level counter
  recorded them. All reject paths now increment the worker counter, matching
  the Prometheus `pool_shares_rejected_total` metric.

## [0.6.0] - 2026-07-02

### Added
- **SV2 pool identity (authority key pinning).** The Noise authority key now
  persists across restarts (`[sv2] authority_key_file`, created on first start
  with owner-only permissions, same pattern as bitcoind's `.cookie`), so the
  pool keeps a stable identity that miners can pin. The base58check public key
  (SRI `key-utils` format) is logged at startup and shown in the dashboard's
  Connect modal with a copy button, and returned by `GET /api/info` as
  `sv2_authority_pubkey`. Set it as the pool/authority public key on an SV2
  miner to cryptographically verify the pool; miners that do not pin connect
  exactly as before. `[sv2] persist_authority_key = false` opts out (fresh key
  per process, the previous behavior).
- `[sv2] cert_validity_secs` — validity window of the per-connection
  certificate (default one year). Short values are useful for testing how a
  verifying miner handles certificate expiry and clock skew.
- Tests: full Noise handshakes against a pinning SRI initiator (correct key
  accepted, wrong authority key rejected, expired certificate rejected, no-pin
  still connects) plus authority-key-file round-trip/permission checks.

### Changed
- **Upgrade note (breaking for read-only deployments):** with SV2 enabled the
  pool now creates `sv2-authority.key` (relative to its working directory) on
  first start and **fails at boot if it cannot**. Deployments with a read-only
  working directory, such as the shipped systemd unit with
  `ProtectSystem=strict`, must set `[sv2] authority_key_file` to a writable
  path (e.g. `/var/lib/solo-pool-rs/sv2-authority.key`) or set
  `persist_authority_key = false`. Docker users who want the pool identity to
  survive container re-creates should point it into the data volume
  (`authority_key_file = "data/sv2-authority.key"`).

### Fixed
- Dashboard: the Connect modal **Copy buttons now actually copy** when the
  dashboard is served over plain HTTP (the usual LAN case).
  `navigator.clipboard` only exists in secure contexts, so the old code
  selected the text and showed "Copied" without copying. Insecure contexts now
  fall back to `document.execCommand('copy')`, and if even that fails the
  button says "Copy manually" and leaves the text selected.
- **Duplicate-share tracking** no longer misreports or permits bounded replay:
  a share is recorded for dedup only after it validates (invalid submissions
  previously occupied slots, so a later identical valid submit was wrongly
  rejected as `duplicate`), and the per-session set is cleared on every
  clean-job broadcast, scoping replay protection to live jobs instead of FIFO
  eviction (evict-then-resubmit could inflate share/hashrate stats).
- Pool **best-share / best-hashrate writes are monotonic end to end**: the
  SQLite `UPDATE`s now carry a `?1 > ...` guard (matching the per-worker
  variant) and the in-memory best-hashrate update is a CAS loop, so racing
  writers can no longer regress a recorded best value.
- A block accepted by the **background submit retrier** (inline attempts
  failed, e.g. while bitcoind restarts) now updates the dashboard block count
  and last-block panel, not just the Prometheus counters.

## [0.5.1] - 2026-06-15

### Added
- Dashboard: **Connect** modal (rail nav) — shows the exact
  `stratum+tcp://<host>:<port>` to point a miner at (host derived from the
  browser, port from the pool config), with a copy button, a note that SV1/SV2
  are auto-detected on the one port, the read-only payout address (link to
  Settings), per-firmware quick-start hints, and build/network/license info.
  Backed by a new read-only `GET /api/info` endpoint. Removes the
  "where do I point my miner?" onboarding gap, especially for Umbrel installs.
- `mining.suggest_difficulty` is now honored as a **starting** difficulty,
  clamped to the configured vardiff floor/ceiling (vardiff takes over from
  there). Lets miners that send it (e.g. AxeOS's "pool difficulty" field) cold-
  start near their settled difficulty instead of bursting low-diff shares from
  the floor. A suggestion can never push a miner below the floor.

### Changed
- Dashboard: the per-worker **degraded (amber) status LED** is now evaluated
  *relative to each worker's own established cadence* rather than a flat
  no-share timeout. Low-hashrate, never-submitted, and just-connected miners
  (whose natural share interval is long or not yet established) are no longer
  falsely flagged; a worker is amber only after going silent well past its own
  expected share interval.

### Documentation
- README: added a "Difficulty and small / large miners" note explaining the
  `min_difficulty` floor, that share difficulty has no payout effect in solo,
  and how to tune for small or large hardware.

## [0.5.0] - 2026-06-14

### Added
- Dashboard: **Settings page** — the payout address can now be changed at
  runtime from the dashboard. The network is **detected from the connected
  node** (`getblockchaininfo`, including testnet4) and shown read-only; a change
  is validated (the address must parse and belong to the node's chain),
  persisted in the stats SQLite (overriding config.toml at next boot), and
  applied immediately via a forced clean-job broadcast so connected miners
  switch payout without waiting for the next block. New config keys:
  `pool.network` (optional assertion — boot fails fast if set and the node
  reports a different chain) and `metrics.allow_runtime_settings` (default true;
  set false on an untrusted LAN, or front the dashboard with an authenticating
  proxy).
- Dashboard: redesigned **console layout** — fixed left rail with scroll-spy
  navigation and status footer, hero hashrate zone with block odds, hairline
  KPI strip, and a non-mainnet network badge. Two color themes — carbon
  (near-black, amber accent; default) and Swiss light (porcelain, cobalt
  accent) — toggleable from the rail, seeded from the OS preference, and
  persisted per browser. The hashrate chart re-skins from the active theme's
  CSS variables without a server round trip. Settings opens in a centered modal.
- Dashboard: **theme-aware brand logo** — a pickaxe-and-Bitcoin-block SVG mark
  with dark and light variants that follow the active theme (replacing the
  earlier glyph).
- Dashboard: **per-worker status LEDs** — an online (green) / offline (grey)
  indicator replaces the Online/Offline text, with a third **degraded (amber)**
  state when a worker is connected but hasn't landed an accepted share in over
  two minutes (the same signal as the "degraded" KPI). The status column is
  centered and the worker columns are reordered to Worker · Status · Mode.
- Dashboard: **rail connectivity LED** — green while `/stats` refreshes are
  landing, grey when they stall, so a frozen dashboard is visible at a glance.

### Changed
- Dashboard: the Market card drops the redundant raw-difficulty readout (the
  same value is already shown on the Network card).

### Security
- Mining is **paused unless the payout address validates against the node's
  chain**. A wrong-network address (e.g. a `tb1…` testnet address while the
  node is on mainnet) still encodes a perfectly valid coinbase script, so the
  pool would previously have mined to a script the operator may not control;
  now no job is built until a valid address is saved (the pool still boots and
  the dashboard stays reachable to fix it — which also gives container
  platforms a clean first-run flow with a placeholder address).
- Stratum: the miner-disconnect metric's `reason` label is now a bounded value
  instead of the raw parser error, which embedded attacker-controlled bytes
  (including line/column). Malformed input could otherwise mint unbounded
  Prometheus time series — a metrics-bloat / amplification vector.

### Fixed
- Stratum: blank / whitespace-only lines (a common firmware keepalive) are now
  ignored instead of being parsed as empty JSON and dropping the connection.

## [0.4.2] - 2026-06-12

### Fixed
- **Critical: every found block was rejected by the node with
  `prev-blk-not-found`.** The coinbase/`mining.notify` prev-hash conversion
  applied a per-4-byte-word swap that `build_header` then undid, leaving the
  block header's `hashPrevBlock` in Bitcoin Core's *display* byte order instead
  of internal order. The header still produced valid proof-of-work, and share
  validation reconstructs the same header, so the bug was invisible at the
  share level — but no node would accept the assembled block, so a real
  block-find would have been archived to disk yet **rejected by the network and
  lost**. `stratum_prev_hash` now reverses the full 32 bytes (display →
  internal) before the per-word swap, yielding the canonical Stratum format;
  `build_header` recovers the correct internal bytes. Verified end to end on
  regtest: the pool now finds a block, submits it, and the node accepts it onto
  the chain (coinbase paying the configured address). The previous round-trip
  unit test only checked that the output changed; it now asserts the recovered
  header bytes equal the block's true internal prev-hash.
- BIP34 coinbase height encoding now matches Bitcoin Core's
  `CScript() << nHeight` for all heights: `OP_0` for 0 and `OP_1..OP_16` for
  heights 1–16, instead of always using the data-push form. The pool only ever
  emits these small-height encodings when mining the first 16 blocks of a fresh
  regtest / signet chain, where the old encoding was rejected with
  `bad-cb-height`; post-BIP34 mainnet heights are all >16 and were unaffected.
  Found while rehearsing the block-submission path on regtest.

## [0.4.1] - 2026-06-11

### Added
- Config: every value can now be overridden by an environment variable named
  `SOLO_POOL_<SECTION>__<KEY>` (double underscore between section and key),
  e.g. `SOLO_POOL_BITCOIN_RPC__URL`. Overrides are typed after the key in the
  config file (load fails loudly on a type mismatch); for keys absent from the
  file, booleans/numbers are inferred and surrounding double quotes force a
  string. Designed for container platforms (Umbrel, Start9, Compose) that
  configure apps through the environment.
- Packaging: the GHCR image is now multi-arch — `linux/amd64` + `linux/arm64`
  (each built on a native runner and merged into one manifest list), so the
  pool runs on Raspberry Pi–class hosts and arm64 servers. Release tarballs
  now include an `aarch64-unknown-linux-gnu` build alongside x86_64.

### Fixed
- Repeated `mining.authorize` calls on one connection no longer inflate the
  dashboard's per-worker `active_sessions` count (ghost-online accounting);
  re-authorizing the same name is now a no-op, and switching names releases
  the previous one.

### Security
- **Pre-auth DoS hardening** (the two High items from the June 2026 review):
  - A connection now has 10 seconds (was: the full 300 s idle timeout) to make
    protocol progress before authorizing a worker — covering the protocol
    auto-detect peek, the SV2 Noise handshake, and every pre-auth message — so
    silent connections can no longer pin the bounded global connection slots.
  - Worker-identity cardinality is now capped: one connection may authorize at
    most `security.max_authorizations_per_session` distinct names (default 8,
    0 disables; new config key). The per-session token bucket
    (`max_shares_per_sec`) now applies to **all** inbound messages, not just
    share submits, so authorize/configure floods are rate-limited too.
  - Offline workers idle > 24 h are evicted from the in-memory stats maps, and
    Prometheus series untouched for 24 h are dropped from the exporter, so
    attacker-minted worker names no longer leak memory or label series forever.
  - The persisted `worker_best_shares` table is bounded to the top 512 rows by
    difficulty (pruned at boot and periodically); an inflated table from an
    earlier run is trimmed before being loaded into RAM.

## [0.4.0] - 2026-06-11

### Changed
- **Packaging (Docker): the runtime image now runs as a non-root user
  (uid:gid `10001`, `solo-pool`) instead of root.** This is a breaking change
  for existing Docker / Compose deployers and needs two one-time migration
  steps:
  - Grant the container read access to bitcoind's cookie via the host node
    group — `docker run --group-add <gid>` or Compose `group_add` — and set
    `rpccookieperms=group` in `bitcoin.conf`.
  - `chown -R 10001:10001` any persisted `./data` volume so the SQLite stats DB
    and found-block archives stay writable.

  The default in-container cookie path also moves from `/root/.bitcoin/.cookie`
  to `/home/solo-pool/.bitcoin/.cookie`. The binary is byte-identical and needs
  no root (the stratum and dashboard ports are both >1024); only the image
  contract changes. The systemd unit already ran unprivileged and is unaffected.

### Fixed
- Packaging (Docker): the runtime image was missing `libsqlite3.so.0`, which
  `rusqlite` links — the binary failed at dynamic-link time before `main()`, so
  the published images never actually started. (Bare-metal/systemd installs were
  unaffected, linking the host's library.) The runtime stage now installs
  `libsqlite3-0` alongside `libzmq5`.
- Config: reject `extranonce1_size + extranonce2_size == 0` at startup. A zero
  total extranonce width underflowed the `usize` subtraction in SV2
  `OpenExtendedMiningChannel` channel setup; it now fails fast at load with a
  clear message instead of risking a runtime panic.

### Security
- Network: enforce `max_message_bytes` on the newline-terminated path of the
  SV1 line reader. A line whose terminating newline fell within a single read
  buffer (~8 KiB) was returned without the size check, so the configured limit
  could be exceeded; the cap is now applied on that path too.
- Metrics: bound the `pool_block_submissions_failed_total` `reason` label to a
  small fixed set of values instead of the `Debug`-formatted error. The error
  text carries node-influenced strings (RPC messages, rejection reasons) that
  would otherwise mint unbounded Prometheus label series.

## [0.3.2] - 2026-06-10

### Added
- Config: `pool.found_block_dir` (default `found-blocks`) — directory where the
  raw hex of every found block is archived before submission.

### Fixed
- Mining: a found block can no longer be silently lost when `submitblock`
  fails. The block hex is archived to disk before the first attempt, transient
  RPC failures are retried in-line and then by a background task (for up to two
  hours), and `duplicate`/`inconclusive` node responses are treated as success
  so retries are idempotent. Submission now also runs via `spawn_blocking`
  instead of blocking the session task on the synchronous RPC client.
- Network: a transient `accept()` error (e.g. `ECONNABORTED` from a peer reset
  mid-handshake, or `EMFILE` under fd exhaustion) no longer terminates the
  listener — and with it the whole pool. The accept loop now logs, backs off
  briefly, and continues.
- Security: the connection rate limiter no longer panics on `Instant`
  underflow when the pool starts within 60 seconds of host boot — previously
  this could kill the background pruner task (leaving the per-IP window map
  growing forever) or crash the accept loop on an incoming connection.

## [0.3.1] - 2026-06-09

### Added
- Config: `security.max_worker_name_len` (default 128) caps the accepted worker
  / SV2 user-identity name length.
- Dashboard: footer showing the running build version.

### Changed
- Packaging (systemd): the unit now waits for bitcoind's RPC to be ready before
  starting, via an `ExecStartPre` probe that loops `getblockchaininfo` until it
  succeeds (`After=`/`Wants=bitcoind.service`, `TimeoutStartSec` raised). This
  prevents the pool from exiting on a transient `getblocktemplate` failure when
  it starts against a node that is still warming up (RPC `-28`).
- Packaging (systemd): the readiness probe passes `-datadir` to `bitcoin-cli` so
  it does not read `~/.bitcoin`, which `ProtectHome` blocks (it would otherwise
  abort before reaching the RPC call).
- Packaging (systemd): moved `StartLimitIntervalSec`/`StartLimitBurst` from
  `[Service]` to `[Unit]`, where systemd actually honors them (they were
  silently ignored, producing a recurring journal warning).

### Fixed
- Logging: ANSI color escape sequences are no longer written to file logs
  (`log_dir`). `with_ansi(false)` was applied only to the stdout appenders, so
  on-disk logs at e.g. `/var/log/solo-pool-rs/` were cluttered with escape
  codes. Now disabled for both the JSON and plain file appenders.

### Security
- Network: bounded the SV1 line reader so an unauthenticated peer can no longer
  stream an endless newline-free line and exhaust memory before the size check —
  `max_message_bytes` is now enforced *during* the read.
- Network: validate worker / SV2 user-identity names (non-empty, length-capped,
  no control or whitespace characters) at `mining.authorize` /
  `OpenExtendedMiningChannel`. Bounds the per-worker stats maps and Prometheus
  label cardinality against untrusted input and blocks control-character
  injection into logs, metrics, and the dashboard.
- SV2: reject frames whose declared size exceeds the message limit before
  allocating and decrypting the body (previously up to ~16 MB per frame versus
  the 4 KB policy intent).
- Network: prune the per-IP connection-rate-limiter map so it cannot grow
  unbounded across spoofed / IPv6 source addresses.
- Network: bound the SV1 protocol-detect peek and the SV2 Noise handshake with
  the idle timeout, preventing slowloris connection-holding before the session
  loop's idle timeout engages.

## [0.3.0] - 2026-06-06

### Added
- Packaging: CI workflow, Docker image, and a systemd service unit.
- Dashboard: network hash rate and difficulty-change stats.
- Dashboard: embedded favicon, served at `/favicon.ico`.

### Fixed
- Jobs: seed the job-id high bits per process so jobs are not mislabeled as
  stale after a restart.

### Documentation
- Added a real security policy (supported versions, private reporting, scope).
- Clarified the crate description: Stratum V2 is implemented, not just planned.

## [0.2.0] - 2026-05-31

### Added
- Stratum V2 (Noise-encrypted) support via dual-stack SV1 + SV2 auto-detection
  on a single port.
- All-time and session-best hash rate tracking in stats and on the dashboard.
- Link from the dashboard to the raw `/metrics` endpoint.

### Changed
- Dashboard rework: worker rendering and stats mapping fixes; reject rate moved
  into the rejected card; best share keyed by vardiff difficulty.

[Unreleased]: https://github.com/cbyam/solo-pool-rs/compare/v1.1.1...HEAD
[1.1.1]: https://github.com/cbyam/solo-pool-rs/compare/v1.1.0...v1.1.1
[1.1.0]: https://github.com/cbyam/solo-pool-rs/compare/v1.0.0...v1.1.0
[1.0.0]: https://github.com/cbyam/solo-pool-rs/compare/v1.0.0-rc.1...v1.0.0
[1.0.0-rc.1]: https://github.com/cbyam/solo-pool-rs/compare/v0.6.13...v1.0.0-rc.1
[0.6.13]: https://github.com/cbyam/solo-pool-rs/compare/v0.6.12...v0.6.13
[0.6.12]: https://github.com/cbyam/solo-pool-rs/compare/v0.6.11...v0.6.12
[0.6.11]: https://github.com/cbyam/solo-pool-rs/compare/v0.6.10...v0.6.11
[0.6.10]: https://github.com/cbyam/solo-pool-rs/compare/v0.6.9...v0.6.10
[0.6.9]: https://github.com/cbyam/solo-pool-rs/compare/v0.6.8...v0.6.9
[0.6.8]: https://github.com/cbyam/solo-pool-rs/compare/v0.6.7...v0.6.8
[0.6.7]: https://github.com/cbyam/solo-pool-rs/compare/v0.6.6...v0.6.7
[0.6.6]: https://github.com/cbyam/solo-pool-rs/compare/v0.6.5...v0.6.6
[0.6.5]: https://github.com/cbyam/solo-pool-rs/compare/v0.6.4...v0.6.5
[0.6.4]: https://github.com/cbyam/solo-pool-rs/compare/v0.6.3...v0.6.4
[0.6.3]: https://github.com/cbyam/solo-pool-rs/compare/v0.6.2...v0.6.3
[0.6.2]: https://github.com/cbyam/solo-pool-rs/compare/v0.6.1...v0.6.2
[0.6.1]: https://github.com/cbyam/solo-pool-rs/compare/v0.6.0...v0.6.1
[0.6.0]: https://github.com/cbyam/solo-pool-rs/compare/v0.5.1...v0.6.0
[0.5.1]: https://github.com/cbyam/solo-pool-rs/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/cbyam/solo-pool-rs/compare/v0.4.2...v0.5.0
[0.4.2]: https://github.com/cbyam/solo-pool-rs/compare/v0.4.1...v0.4.2
[0.4.1]: https://github.com/cbyam/solo-pool-rs/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/cbyam/solo-pool-rs/compare/v0.3.2...v0.4.0
[0.3.2]: https://github.com/cbyam/solo-pool-rs/compare/v0.3.1...v0.3.2
[0.3.1]: https://github.com/cbyam/solo-pool-rs/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/cbyam/solo-pool-rs/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/cbyam/solo-pool-rs/releases/tag/v0.2.0
