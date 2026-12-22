# edge-client

[![codecov](https://codecov.io/gh/hoprnet/edge-client/branch/main/graph/badge.svg)](https://codecov.io/gh/hoprnet/edge-client)

An edge client implementing the HOPR protocol without heavy integration of an
RPC provider or blockchain data processing.

> [!NOTE]
> The `edgli` binary target is present but lacks a complete operator interface
> (identity generation, config scaffolding, runtime control). Until that is in
> place, `edge-client` is intended to be consumed as a **library** (the `edgli`
> crate) and embedded in a host application that supplies those concerns.

## Getting started

All tooling (Rust toolchain, linkers, formatters, `cargo-nextest`,
`cargo-llvm-cov`, …) is pinned through Nix — nothing else needs to be installed
locally.

```bash
# enter a dev shell with everything wired up
nix develop

# build the library
cargo build

# or let Nix build and cache it
nix build .#lib-edgli
```

Cross-compiled library artifacts are exposed as
`lib-edgli-{x86_64,aarch64}-{linux,darwin}`.

## Library usage

Embed the client by constructing an `Edgli` instance. Initialization is reported
through a visitor callback that receives `EdgliInitState` transitions.

```rust
use edgli::{BlokliEndpoint, Edgli, EdgliInitState, hopr_lib::{HoprKeys, config::HoprLibConfig}};

async fn run(cfg: HoprLibConfig, keys: HoprKeys) -> anyhow::Result<()> {
    let edgli = Edgli::new(
        cfg,
        keys,
        BlokliEndpoint::new("https://blokli.example.com".parse()?), // system DNS
        None,  // BlockchainConnectorConfig (optional)
        false, // probe_local_addresses: filter non-public peer addresses
        Some("tickets.redb".into()), // ticket store: keeps outgoing ticket indices across restarts
        None,  // NetworkEgress: routing table and system DNS decide
        |state: EdgliInitState| tracing::info!(?state, "init"),
    )
    .await?;

    // `Edgli` derefs to `Hopr`, so the hopr-lib API is available directly.
    let _ = edgli.me_onchain();
    Ok(())
}
```

To reach Blokli when system DNS is unavailable, pin the endpoint host to a fixed
address. The request URL is not rewritten, so the HTTP `Host` header, TLS SNI
and certificate validation still use the original hostname:

```rust
use edgli::{BlokliDnsOverride, BlokliEndpoint};

let endpoint = BlokliEndpoint::new("https://blokli.example.com".parse()?)
    .with_dns_override("10.1.2.1:3002".parse::<BlokliDnsOverride>()?);
```

An embedder that routes the host's traffic elsewhere, e.g. into a VPN tunnel,
can pin the node's internet-facing sockets (p2p, Blokli, PIX pool) to one
interface with `NetworkEgress`. Peer `/dns`, `/dns4` and `/dns6` addresses then
resolve through its nameservers, never through the system resolver;
`Edgli::set_egress_nameservers` swaps them after a link change. Calls that take
a `BlokliEndpoint` or `RefuelConfig` without a node bind through their own
`interface` field:

```rust
use edgli::NetworkEgress;

let egress = NetworkEgress {
    interface: "en0".into(), // Linux and macOS only
    nameservers: vec!["192.0.2.53".parse()?],
};
```

IPv6 addresses with a port use bracketed socket syntax, for example
`[::1]:3002`. An unbracketed value such as `::1:3002` is treated as an IPv6
address without a separate port.

The same `BlokliEndpoint` is accepted by `make_incentive_operations`, so the
on-boarding flow (balances, ticket pricing, Safe deployment, withdrawals)
honours the override too.

Exit-node discovery is split across startup deliberately: call
`list_exit_nodes(endpoint)` for the initial `gvpn:exit` destination list, then
pass that list to `Edgli::watch_exit_nodes` after the edge client is connected:

```rust
let registry = edgli.watch_exit_nodes(initial)?;
```

Keep `registry` alive: it owns the background task, and dropping it stops live
discovery. Live registrations, updates, and removals come from the connected
chain connector's domain event stream; periodic reads reconcile entries whose
node has lost its Safe binding. `watch_exit_nodes` needs the `runtime-tokio`
feature and must be called inside a Tokio runtime with timers enabled.

Probing and cover traffic can be steered while the node runs:

```rust
edgli.set_probing_dial(Some(Dial::LOW));          // HIGH by default; None stops probing
edgli.set_probing_focus(exits);                   // bias loopback probing towards these exits
edgli.clear_probing_focus();
edgli.set_cover_traffic(true);                    // off by default, independent of the dial
```

A focus is a bias, not a filter: other peers keep being probed at the base rate.

`BlokliEndpoint`, `BlokliDnsOverride` and `make_incentive_operations` are
blokli-specific: they are only available with the `blokli` feature enabled (it
is on by default).

See `src/client.rs` for `run_hopr_edge_node_with` (spawn helper) and
`Edgli::run_reactor_from_cfg` (edge strategy reactor: channel funding, Safe
allowance top-up, pending-close sweeping) when the `blokli` feature is enabled.

### PIX

PIX pays the Exit for the traffic it delivers. This node, as the Entry, deposits
wxHOPR to a per-Session stealth address; the Exit reconstructs that address's
key from the SSA shares its spent SURBs carried and sweeps the deposit into its
Safe. Only the Entry half is implemented here — an edge client never terminates
a Session, so it never reconstructs or sweeps anything.

Build with exactly one deposit pool, then opt a Session in _and_ run the deposit
strategy. Both halves are needed: with only the strategy nothing announces PIX
and no deposit is ever requested, and with only the opt-in the node announces
PIX it cannot pay for and the Exit closes the Session on its deposit deadline.

| feature     | deposit address    | status                                                    |
| ----------- | ------------------ | --------------------------------------------------------- |
| `pix-curvy` | Baby JubJub        | anonymous; settles through a Curvy deployment (see below) |
| `pix-test`  | Ethereum (visible) | works; **tests and demos only**, forfeits PIX's anonymity |

`pix-curvy` is a default feature, so any build of this crate settles anonymously
unless it opts out. `pix-test` needs `default-features = false`
(`--no-default-features`) plus the features you still want. The two are mutually
exclusive — enabling both is a compile error, because `hopr-lib` resolves the
conflict in favour of secp256k1 _silently_, so a build asking for the anonymous
pool would settle to visible addresses with nothing to say so. `pix` on its own
is the umbrella both turn on; enabling it alone selects no pool and is also a
compile error.

```rust,ignore
use edgli::{PixEntryConfig, PixEntryStrategy, quota_per_ssa};
use edgli::strategy::{EdgeStrategyKind, IncentiveConfiguration, default_strategy_cfg};
use edgli::hopr_lib::HoprSessionClientConfig;

// Pay: add the PIX strategy to the reactor. `strategy` is pricing and is the same whichever pool
// the build selected; `pool` is that pool's own knobs. Under `pix-curvy` its defaults are not
// enough to start: the default `Operator` submission needs the operator key in
// `HOPRD_CURVY_OPERATOR_PRIVATE_KEY`, or set `submission: PixCurvySubmission::Relayer(url)`.
// The `pix-curvy` section below lists the rest of what a Curvy deployment needs.
let mut strategies = default_strategy_cfg(&IncentiveConfiguration::default())?;
strategies.strategies.push(EdgeStrategyKind::Pix(Box::new(PixEntryConfig {
    // The network's original deposit pool. Push one stanza per pool to use several.
    pool_id: Default::default(),
    strategy: PixEntryStrategy {
        price_per_byte: "0.0001 wxHOPR".parse()?,
        max_ssa_allocation: "10 wxHOPR".parse()?,
        ..Default::default()
    },
    pool: Default::default(),
    state_dir: None,
    // Seals the pool's state: the same on every start, and losing it strands the float.
    state_password: "correct horse battery staple".to_owned().into(),
})));
let _reactor = edgli.run_reactor_from_cfg(strategies)?;

// Ask: opt a Session in. The quota is read from this node's own `protocol.pix`
// dimensions, so there is nothing to state and nothing to get out of step.
// `with_pix_in(pool, ..)` asks for a pool other than the original one.
let session_cfg = edgli.with_pix(HoprSessionClientConfig::default())?;

// What one SSA cycle buys, for sizing the float below.
let bytes_per_deposit = quota_per_ssa(&edgli.pix_ssa_quota()?);
```

The generator dimensions themselves live in `protocol.pix` of the
`HoprLibConfig` passed to `Edgli::new`, alongside the rest of the node
configuration. Leave `additional_shares` unset unless you have measured your
return-path loss: unset derives a surplus from the threshold, and the surplus is
billed — a cycle emits it whether or not a share is lost, so it is insurance
charged on purchase rather than on claim.

#### Deposits are paid by the Safe, alongside the channel stakes

Under `pix-test`. A deposit goes out through
`ChainWriteAccountOperations::withdraw`, and since hopr-types 4.0.0
`SafePayloadGenerator::transfer` wraps every transfer in the Safe module's
`execTransactionFromModule` — so the node key signs and pays the gas, and the
wxHOPR comes out of the Safe. (Until then that transfer was direct and the
deposit left the node's own account, which is what earlier revisions of this
section described.)

That is the account `deploy_safe` sweeps the node's balance into during
onboarding, so the float is already where it needs to be and there is nothing
extra to fund. The node account still needs xDai — it pays every transaction fee
— but no wxHOPR.

What the change does introduce is contention: the channel-lifecycle strategy
stakes and tops up channels from the same Safe. Two knobs bound it, and PIX
starves rather than errors when either binds:

- `PixEntryPool::min_safe_hopr_reserve` — wxHOPR the Safe must still hold after
  a deposit. Upstream defaults it to zero on the grounds that the Safe's balance
  _is_ the deposit float; set it to the channel budget you need kept.
- `PixEntryStrategy::max_spend_per_window` — aggregate wxHOPR committed to
  deposits per rolling window, sized as a runaway detector rather than a
  throttle. The ledger is in memory, so a restart forgives the window.

A Safe that runs dry, or a budget that is reached, stops depositing — and the
Exit closes the Session on its deposit deadline, with nothing logged as an error
at this end. `Edgli::describe_current_capacity_allocations` reports the
remaining float as its `safe` allocation, which is the figure to watch. Size the
float against `price_per_byte × quota_per_ssa × expected SSA cycles`, plus
whatever the channels need.

#### Under `pix-curvy`, the Safe funds a shielded float

The Curvy pool does not pay each deposit from the Safe. It shields wxHOPR from
the Safe into the Curvy vault — directly, through the node's transaction
sequencer — and then allocates every deposit out of that float as a private
note, proved and submitted per its `submission` mode — by the operator by
default, or through the relayer. The pool never funds itself: either
`PixEntryPool::funding` (`min_available`, `top_up`, `fund_at_startup`) tops the
float up ahead of a deposit flush whenever it can pay less than `min_available`,
or `PixFloatHandle::fund` does it on demand. Without either, deposits fail once
the float is spent. So the Entry needs a Curvy deployment to talk to: the node's
own Blokli (the one passed to `Edgli::new`) must index Curvy, since the pool
uses it rather than a URL of its own; a `submission` mode
(`PixCurvySubmission::Relayer(url)` for the Curvy relayer, or `Operator` with
the operator key in the environment; the default is `Operator`, because a
relayer URL is deliberately not defaulted); and the vault's `token` id for
wxHOPR, which is 2 on Gnosis rather than the default 3. Set
`PixEntryConfig::state_dir` so the pool's state (`curvy-pix.redb`) is found
again on every start; without it the file lands in the working directory. The
file is sealed under `PixEntryConfig::state_password`: use the same one on every
start, since the sealed identity owns the float. `ReactorHandle::pix_pools`
holds each pool's handles by pool id: `float` reads the float's balance and tops
it up from the Safe, `deposits` holds and releases the pool's relayer calls, and
`deposit_cancel` cancels a closed session's deposits. Its Safe module must also
have the Curvy aggregator scoped as a target, or the first shield reverts. The
pool reads its `HOPRD_CURVY_*` environment overrides on top of `PixEntryPool`
when the strategy is built.

A reactor may run several PIX stanzas, one per deposit pool
(`PixEntryConfig::pool_id`, an id from the network's pool registry; 0 is the
original pool). A pool other than the original one keeps its state in
`curvy-pix-pool-<id>.redb` and reads `HOPRD_CURVY_<NAME>_POOL_<id>` before the
shared `HOPRD_CURVY_<NAME>`. `Edgli::with_pix_in(pool, ..)` opens a Session in a
given pool; the Exit refuses a pool it does not serve. All pools draw on the one
Safe, so with funding policies on several pools the Safe keeps the sum of their
top-ups.

#### `pix-test` is not for production

`pix-test` works but settles fully visibly on-chain, forfeiting the anonymity
PIX exists to provide. `pix-curvy` is the anonymous pool, and the one `hoprd`
builds as its production PIX binary (`strategy-pix-curvy`); the two have to be
built from the same `hopr-strategy` release.

### Gasless xDAI refuel

A node that has run out of xDAI cannot pay for the transaction that would get it
more. `cowswap::refuel` sells a little of the Safe's wxHOPR for xDAI on CoW
Protocol without the node sending anything. The Safe owns the order and vouches
for it through ERC-1271. The solver executes, and pays for, a single pre-hook: a
Safe transaction signed by the node key that unwraps the wxHOPR and approves
CoW's vault relayer for the exact sell amount. The xDAI is paid to the node
address. Executed on its own, the signed hook moves nothing out of the Safe.

The rustdoc of `cowswap::refuel` carries a compiled example.

One call is one attempt, and it runs until the order is filled or expires
(`order_validity`, 30 minutes by default). It takes the Blokli endpoint and the
node key but no running node: hopr-lib will not start a node that holds no more
than `MIN_NATIVE_BALANCE`, so a refuel that needed the node would never get to
run. An attempt that finds the node at or above `empty_below` does nothing, and
neither does one that finds an order of its own filled within the last order
validity, as Blokli may not show the xDAI yet. One that finds its own order
still open waits for that order instead of placing a second.

When to attempt is left to the embedder, because only it knows whether the
orderbook can be reached, and whether reaching it would show an address its user
expects hidden. The bookkeeping is the embedder's too: one attempt at a time, a
cooldown after one that failed or expired, and no further attempts after an
error that `Error::is_permanent` reports. `RefuelConfig::new` takes the
`app_code` that names the embedder in its orders; an attempt resumes the open
order carrying it, so two embedders must not share one.

The refuel works on Gnosis Chain only. The contracts it touches are fixed
addresses, and Blokli's chain id and token addresses are checked against them
before anything is signed. So is the Safe: one the node key does not own, or one
that needs more than one signature, is refused for good.

### Buying wxHOPR with xDAI

`cowswap::buy_wxhopr` goes the other way: a node that was funded with xDAI alone
turns it into wxHOPR in its Safe. CoW's orderbook is never contacted. Everything
is a transaction the node signs and Blokli relays, three in all:

1. `createOrder` on CoW's ETH-flow contract, carrying the xDAI as its value. It
   is a market order for xHOPR paid to the node address. No quote is fetched, so
   no price limit is set, and it is CoW's solver competition that prices it.
2. `transferAndCall` of the xHOPR to the HOPR wrapper, which returns wxHOPR.
3. `transfer` of that wxHOPR to the Safe.

An attempt swaps only when the node holds at least `BuyConfig::swap_above` (1
xDAI by default), and sells everything above `BuyConfig::keep` and the gas of
the three transactions. `keep` defaults to `DEFAULT_GAS_TARGET`, the 0.01 xDAI a
refuel tops the node up to, so the two never work against each other; an
embedder that changes `RefuelConfig::target` sets `keep` to match.

One call runs until the wxHOPR is in the Safe or the order expires
(`order_validity`, 30 minutes by default). Blokli cannot read the order, so a
fill is seen as xHOPR arriving on the node. An order that expires unfilled has
its xDAI taken back with `invalidateOrder`, and the attempt ends in
`Error::Unfilled`.

An embedder that wants to act while the order fills takes the two steps apart:
`cowswap::place_wxhopr_order` returns once the order transaction is confirmed,
and `Pending::settle` on what it hands back does the wait, the wrap and the
transfer.

What an embedder has to know:

- The transactions use the node key's nonce, so run an attempt while the node is
  not sending its own. Like `refuel`, it needs no running node.
- Blokli only relays these calls from the release that allows CoW's ETH-flow
  contract and xHOPR `transferAndCall`; an older one refuses the first
  transaction, before anything is spent.
- An attempt interrupted after a fill is picked up by the next: xHOPR found on
  the node is wrapped and moved instead of placing a new order. wxHOPR left on
  the node between the wrap and the transfer is not, and shows in
  `NodeBalances::node_wxhopr`.
- An attempt interrupted while it waited leaves an order behind. CoW refunds
  most expired orders by itself, but not one its orderbook could not price. Each
  placed order is logged; `cowswap::reclaim` takes it and returns the xDAI.

### Feature flags

| flag            | default | effect                                                    |
| --------------- | :-----: | --------------------------------------------------------- |
| `runtime-tokio` |   yes   | Tokio runtime integration                                 |
| `blokli`        |   yes   | Blokli-backed trustful blockchain connector               |
| `pix`           |   yes   | Entry-side PIX; umbrella, selects no pool on its own      |
| `pix-test`      |   no    | PIX with the secp256k1 pool — tests and demos (see above) |
| `pix-curvy`     |   yes   | PIX with the Baby JubJub (Curvy) pool (see above)         |
| `cowswap`       |   no    | xDAI refuel and wxHOPR purchase through CoW (see above)   |
| `telemetry`     |   no    | OpenTelemetry OTLP export                                 |
| `testing`       |   no    | Test-only helpers from `hopr-lib`                         |
| `prof`          |   no    | `tokio-console` subscriber (needs `--cfg tokio_unstable`) |

The concrete `Edgli` client and the `edgli` binary require both `runtime-tokio`
and `blokli`. Other feature combinations still build the feature-independent
library modules.

## Testing

Unit tests (lib `#[cfg(test)]` modules + the `tests/` binaries):

```bash
nix develop -c cargo nextest run

# the refuel and the wxHOPR purchase are opt-in
nix develop -c cargo nextest run --features cowswap
nix develop -c cargo test --doc --features cowswap

# `pix-curvy` is a default feature; the `pix-test` pool needs the defaults off
nix develop -c cargo nextest run --no-default-features --features runtime-tokio,blokli,pix-test

# the refuel's live checks, skipped by default: they read a real Blokli and ask CoW's
# orderbook for a quote, and place no order
HOPR_EDGE_BLOKLI_URL=https://blokli.example.com nix develop -c cargo nextest run --features cowswap --run-ignored ignored-only cowswap

# the purchase's live check spends xDAI: it also wants a key (hex, no 0x) holding at least 0.02 xDAI and the Safe to pay
HOPR_EDGE_BLOKLI_URL=https://blokli.example.com HOPR_EDGE_BUY_KEY=... HOPR_EDGE_BUY_SAFE=0x... \
  nix develop -c cargo nextest run --features cowswap --run-ignored ignored-only a_live_purchase
```

Full check suite (clippy, rustdoc, licenses, tests) via Nix:

```bash
nix flake check
```

Dependency audit (live RustSec DB, honours `.cargo/audit.toml`):

```bash
nix run .#audit
```

Coverage (lcov at `coverage.lcov`):

```bash
nix run .#coverage-unit
```

### Integration & throughput tests

Full-stack integration lives in
**[`hoprnet/hopr-integration-tests`](https://github.com/hoprnet/hopr-integration-tests)**,
which consumes `edgli` as a library and runs it against a real network. That
repo owns:

- **Local-cluster session throughput** (0-hop / 1-hop over a
  `hoprd-localcluster`),
- **Rotsee public-testnet** sessions (funded Gnosis identity via
  `EDGLI_ROTSEE_*`), and
- **executor-yield profiling** (tokio-console + Perfetto traces).

This crate keeps only fast, self-contained unit tests (no network, no external
binaries): the inline `#[cfg(test)]` modules in `src/` and the binaries in
`tests/`.

## Architecture

```
               ┌──────────────────────┐
               │    host application  │
               │  (your binary/tool)  │
               └──────────┬───────────┘
                          │ embeds
                          ▼
┌──────────────────────────────────────────────┐
│                  edgli (lib)                 │
│   Edgli::new ← HoprLibConfig + HoprKeys      │
│   optional: MultiStrategy reactor            │
└───┬───────────────────────┬──────────────────┘
    │ hopr-lib              │ hopr-chain-connector
    ▼                       ▼
HOPR mixnet            Blokli (read-only
(QUIC transport,       chain events; no
 session client)       local RPC node)
```

Key inputs handed to `Edgli::new`:

- `HoprLibConfig` — host / transport / safe-module configuration.
- `HoprKeys` — packet key + chain key pair.
- `BlokliEndpoint` — blokli service URL plus an optional DNS override that
  bypasses system DNS for that host. There is no default URL; it must always be
  provided (`--blokli-url` / `HOPR_EDGE_BLOKLI_URL` on the CLI).
- `BlockchainConnectorConfig` — connector tuning (optional; defaults applied
  when omitted).
- `NetworkEgress` — optional interface and nameservers for the node's
  internet-facing sockets and peer DNS names.
- Ticket store path — a file that keeps the outgoing ticket indices across
  restarts (`--ticket-store-file-path` / `HOPR_EDGE_TICKET_STORE_FILE_PATH` on
  the CLI). Without it a temporary file is used, and a restarted node issues
  ticket indices again that its peers already accepted, so they reject its
  packets as replays. The indices are saved every few seconds and once more when
  the last `Edgli` handle is dropped; call `Edgli::save_outgoing_ticket_indices`
  before exiting without dropping it.

## Troubleshooting

- **Logging.** Controlled by `RUST_LOG` (see `tracing_subscriber`), `info` when
  unset. Set `HOPRD_LOG_FORMAT=json` for structured output. Keep field logs at
  `info`: every minute the node logs one `event="component_state"` line each for
  `chain` (Safe balance and allowance, channels, announced peers), `graph` (own
  edges with probe rates and latency, empty path searches), `transport`
  (connected and discovered peers) and `paths` (path resolves and SURBs per
  destination). `HOPR_STATE_DUMP_INTERVAL` sets the seconds (0 turns the lines
  off). DEBUG or TRACE can add gigabytes per hour, so use them only for a short
  run of one target, such as `RUST_LOG=info,hopr_strategy=debug`.
- **Loopback address rejected.** `Edgli::new` refuses to announce a loopback
  host unless `protocol.transport.prefer_local_addresses = true`.
- **Local peers not probed.** By default non-public (private, loopback,
  link-local) peer addresses from announcements are filtered before dialing.
  Pass `--probe-local-addresses` (or `HOPR_EDGE_PROBE_LOCAL_ADDRESSES=true`, or
  the `probe_local_addresses` argument to `Edgli::new`) to probe them (e.g. a
  same-host test cluster).
- **Profiling.** Build with `cargo build --profile tracer --features prof` and
  attach `tokio-console` (the `tracer` profile keeps TRACE-level task spans
  compiled in — see `[profile.tracer]`). (`.cargo/config.toml` already supplies
  `--cfg tokio_unstable`; do **not** export `RUSTFLAGS`, as it replaces the
  target rustflags and would drop the aarch64 AES intrinsics.)
- **Reporting issues.** <https://github.com/hoprnet/edge-client/issues>
