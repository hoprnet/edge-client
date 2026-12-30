use std::collections::HashSet;
#[cfg(feature = "pix")]
use std::time::Duration;

use bytesize::ByteSize;
use hopr_lib::api::node::PacketTransport;
use hopr_lib::api::types::internal::routing::RoutingOptions;
use hopr_lib::api::types::primitive::prelude::{
    Address, HoprBalance, UnitaryFloatOps as _, XDaiBalance,
};
pub use hopr_strategy::channel_lifecycle::{
    CapacitySizingMode, ChannelLifecycleConfig, EligibilityConfig, FundingConfig, PopulationConfig,
    ResolvedFunding, SelectorProfile,
};
// Re-exported so consumers can configure `EdgeStrategyKind::AutoApproval` without depending on `hopr_strategy`.
pub use hopr_strategy::auto_approval::AutoApprovalStrategyConfig;
// Re-exported so consumers can read strategy health without depending on `hopr_strategy`.
pub use hopr_strategy::strategy::{AtomicStrategyState, StrategyState};
// Re-exported so consumers can fill `PixEntryConfig::state_password`; it redacts itself in `Debug`.
#[cfg(feature = "pix")]
pub use hopr_lib::api::node::PixPoolId;
#[cfg(feature = "pix")]
pub use hopr_strategy::pix::strategy::PixRecoveryPassword;

use crate::errors::{EdgliError, Result};

/// Paid downstream relay hops a ticket's face value covers.
///
/// Fixed at the protocol's maximum path length rather than the single hop an edge node
/// typically routes over: the node issuing a ticket cannot know how long a path the packet
/// will take, so a face value assuming fewer hops cannot pay for a longer one.
///
/// `hopr-strategy` sizes stakes from this same constant. Reading it from the protocol here
/// rather than restating a number keeps [`compute_capacity`] from reporting more payable
/// tickets than a stake actually covers.
const ASSUMED_HOPS: u32 = RoutingOptions::MAX_INTERMEDIATE_HOPS as u32;

/// Confidence level the channel stake is sized for.
///
/// [`CapacitySizingMode::Deterministic`] sizes to the *mean* drain, leaving the lower
/// threshold near one ticket face value. Payouts are lumpy (winning tickets are
/// `Binomial(N, win_prob)`), so a channel resting there starves — it cannot issue the
/// next ticket, and relaying stalls until a top-up confirms. 99% adds `k·σ`
/// (`k = Φ⁻¹(0.99) ≈ 2.33`) above the mean.
const SIZING_SUCCESS_PROBABILITY: f64 = 0.99;

/// Range `hopr_strategy` accepts for a `Probabilistic` success probability, which it
/// silently clamps to. Restated here only so the assertion below can reject an
/// out-of-range [`SIZING_SUCCESS_PROBABILITY`] at build time.
const SIZING_PROBABILITY_BOUNDS: (f64, f64) = (0.5001, 0.99999);

// Out of range would otherwise be clamped at runtime, sizing channels for a confidence
// nobody asked for. Fail the build instead.
const _: () = assert!(
    SIZING_SUCCESS_PROBABILITY >= SIZING_PROBABILITY_BOUNDS.0
        && SIZING_SUCCESS_PROBABILITY <= SIZING_PROBABILITY_BOUNDS.1,
    "SIZING_SUCCESS_PROBABILITY must lie within the range hopr-strategy accepts"
);

/// Default mode every capacity in [`compute_funding_config`] resolves through when
/// [`IncentiveConfiguration::sizing_mode`] is left unset.
const SIZING_MODE: CapacitySizingMode = CapacitySizingMode::Probabilistic {
    success_probability: SIZING_SUCCESS_PROBABILITY,
};

#[cfg(any(feature = "blokli", feature = "runtime-tokio"))]
use hopr_lib::api::chain::{AccountSelector, ChainReadAccountOperations, ChainValues};

// Guards against silently resolving to secp256k1 when both pools are enabled -- the type system doesn't catch it.
#[cfg(all(feature = "pix-test", feature = "pix-curvy"))]
compile_error!(
    "the `pix-test` and `pix-curvy` features are mutually exclusive: they select conflicting \
     `hopr-lib/pix-*` features and `HoprPixSpec` has one deposit-address type. Enabling both \
     resolves to secp256k1 without an error, so a build asking for Baby JubJub would settle to \
     visible Ethereum addresses instead. `pix-curvy` is a default feature, so a build that wants \
     `pix-test` has to turn the defaults off (`default-features = false`)."
);
// Bare `pix` selects no pool, so the resulting unresolved-name errors wouldn't say why.
#[cfg(all(feature = "pix", not(any(feature = "pix-test", feature = "pix-curvy"))))]
compile_error!(
    "the `pix` feature selects no deposit pool on its own and is not meant to be enabled \
     directly. Enable `pix-curvy` (Baby JubJub, anonymous) or `pix-test` \
     (secp256k1, visible on-chain, for tests and demos), each of which turns on `pix` as well."
);

/// Subset of strategies relevant to an edge node.
///
/// `#[non_exhaustive]` because the `Pix` variant below is feature-gated: a downstream `match`
/// would otherwise be exhaustive under one feature set and not under another, which makes turning
/// `pix` on a breaking change for every consumer rather than an additive one.
///
/// Named rather than linked for that same reason — a link to it would itself resolve only under
/// `pix`, and so would break the doc build that the `docs-pix-*` checks exist to keep clean.
#[non_exhaustive]
pub enum EdgeStrategyKind {
    /// Boxed because [`ChannelLifecycleConfig`] is some 560 bytes, and every element of a
    /// `MultiStrategyConfig` would otherwise be sized for the largest. `hoprd` boxes the same
    /// variant of its own strategy enum for the same reason.
    ChannelLifecycle(Box<ChannelLifecycleConfig>),
    /// Keeps the wxHOPR allowance the node's Safe grants the Channels contract topped up, so
    /// channel opening and funding do not revert once the allowance is spent.
    AutoApproval(AutoApprovalStrategyConfig),
    /// Pays the Exit for the traffic it delivers. See [`PixEntryConfig`].
    ///
    /// Boxed for the same reason as `ChannelLifecycle`: under `pix-curvy` the pool half carries the
    /// Curvy deployment's endpoints and is some 520 bytes.
    #[cfg(feature = "pix")]
    Pix(Box<PixEntryConfig>),
}

/// Entry-side PIX settlement configuration.
///
/// Two halves rather than one flat set, mirroring the split upstream draws and for the same
/// reason: [`PixEntryStrategy`] is pricing, which every pool shares, and [`PixEntryPool`] is the
/// selected pool's own knobs, which the two pools share *nothing* of by design. Keeping them apart
/// is what lets this outer type stay the same whichever pool the build selected — and what stops a
/// value meant for one pool reaching the other.
#[cfg(feature = "pix")]
#[derive(Debug, Clone, PartialEq)]
pub struct PixEntryConfig {
    /// The deposit pool this stanza settles in, by its id in the network's pool registry; the
    /// default is the original pool. One stanza per pool: a Session names its pool when it opens.
    pub pool_id: PixPoolId,
    /// Pricing and the per-deposit ceiling. Pool-agnostic.
    pub strategy: PixEntryStrategy,
    /// The selected deposit pool's own knobs.
    pub pool: PixEntryPool,
    /// Directory the pool keeps its durable state in. Pool-agnostic, so a caller sets it without
    /// knowing which pool the build selected.
    ///
    /// Only the Curvy pool has such state (`curvy-pix.redb`, or `curvy-pix-pool-<id>.redb` for a
    /// pool other than the original one, which must be found again on every start); the secp256k1
    /// pool ignores it. `None` leaves the pool at its upstream default, the working directory.
    pub state_dir: Option<std::path::PathBuf>,
    /// Seals the Curvy pool's state; must be the same on every start, and losing it strands the float.
    pub state_password: PixRecoveryPassword,
}

/// Deposit-pool knobs a caller can set without knowing which pool the build selected; turn them
/// into the selected pool with [`PixEntryPool::from_knobs`].
///
/// Each field is `None` unless the caller's own configuration set it, so the selected pool keeps
/// its upstream default for everything else — and so a knob that pool has no use for can be told
/// apart from one nobody touched. `max_deposit_retries` and `min_safe_hopr_reserve` exist only on
/// the secp256k1 pool (`pix-test`); the Curvy pool logs a warning and ignores them, since it
/// allocates deposits out of a shielded float instead of transferring each one from the Safe.
#[cfg(feature = "pix")]
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PixEntryPoolKnobs {
    /// How long the pool waits for a deposit to land. Both pools.
    pub max_deposit_tracking_time: Option<Duration>,
    /// Attempts in addition to the first for a deposit transfer. `pix-test` only.
    pub max_deposit_retries: Option<usize>,
    /// wxHOPR the Safe must still hold after a deposit. `pix-test` only.
    pub min_safe_hopr_reserve: Option<HoprBalance>,
}

/// Pool-agnostic PIX settlement knobs: what a Session costs and how deposits are batched.
///
/// Only the fields an Entry reaches. The recovery store and the withdrawal batching window are
/// Exit-side and stay at their upstream defaults — which is safe rather than merely tidy.
/// `HoprTransport::run_inner` gives an Entry node a PIX toolbox with the share generator and a
/// *dummy* reconstructor, and never wires the Exit acknowledgement processing, so
/// `PixEvent::PrivateKeyRecovered` — the only event that consults either — cannot fire on this
/// node. There is nothing here for an operator to get wrong because there is nothing here that
/// runs.
///
/// Defaults are read from the upstream type rather than restated, so a change to what PIX charges
/// arrives here instead of being silently overridden by a stale copy.
// Code spans, not intra-doc links: `Edgli`/`blokli` need the `blokli` feature, which a `pix-test`-only doc build wouldn't have.
#[cfg(feature = "pix")]
#[derive(Debug, Clone, PartialEq)]
pub struct PixEntryStrategy {
    /// wxHOPR charged per byte of the agreed per-SSA quota. One deposit is
    /// `price_per_byte × quota_per_ssa`, where the quota is
    /// `polys_per_ssa × (shares_per_poly + surplus_shares) × PIX_QUOTA_BYTES_PER_SHARE`.
    ///
    /// # Where deposits are paid from
    ///
    /// The `pix-test` pool pays each deposit from the Safe (`ChainWriteAccountOperations::withdraw`,
    /// run through the Safe module), and `PixEntryPool::min_safe_hopr_reserve` keeps it off the
    /// channel budget. The Curvy pool pays from a shielded float its funding policy tops up from
    /// the Safe, and the reactor hides the next top-up's share of the Safe from the
    /// channel-lifecycle strategy (`SafeReserve`). (Code spans rather than links:
    /// `min_safe_hopr_reserve` exists only under `pix-test`, while this type is compiled for both
    /// pools.)
    ///
    /// A pool that runs dry stops depositing and the Exit closes the Session on its deposit
    /// deadline.
    ///
    /// Upstream default: 1 wxHOPR, which prices a default-dimensioned SSA far past any sane
    /// ceiling. Set this against your own dimensions.
    pub price_per_byte: HoprBalance,

    /// Ceiling on a single SSA deposit.
    ///
    /// A computed deposit above this is refused outright rather than trimmed, which starves the
    /// Session until the Exit's deposit deadline closes it. It is a guard against a
    /// mis-dimensioned quota, not a budget.
    ///
    /// Upstream default: 100 wxHOPR.
    pub max_ssa_allocation: HoprBalance,

    /// Aggregate wxHOPR the strategy will commit to deposits within any [`Self::spend_window`].
    /// Zero disables the limit.
    ///
    /// [`Self::max_ssa_allocation`] bounds one deposit; this bounds all of them together, which is
    /// the only one of the two that bounds *spend*. Distinct PIX ids to distinct addresses each
    /// pass the dedupe and the per-address ceiling, so without an aggregate a runaway or hostile
    /// event stream is funded until the Safe is empty.
    ///
    /// A deposit that would cross it is refused and the event dropped — not retried when the window
    /// rolls forward — so it behaves like running dry: the Session starves and the Exit closes it on
    /// its deposit deadline. Size it as a runaway detector rather than a throttle.
    ///
    /// The ledger behind it is in memory, so a restart forgives the window. It bounds a burst, not
    /// lifetime spend; `PixEntryPool::min_safe_hopr_reserve` is the balance floor that survives
    /// restarts.
    ///
    /// Upstream default: 10 000 wxHOPR — 100 deposits at the default `max_ssa_allocation`.
    pub max_spend_per_window: HoprBalance,

    /// Length of the rolling window for [`Self::max_spend_per_window`].
    ///
    /// Rolling rather than fixed: there is no reset instant for a burst to line up with. Upstream
    /// default: 1 hour.
    pub spend_window: Duration,

    /// Debounce window before a batch of pending deposits is flushed.
    ///
    /// Resets on each new event, so a burst is paid in one batched call. Upstream default: 500 ms.
    pub deposit_buffer_period: Duration,
}

#[cfg(feature = "pix")]
impl Default for PixEntryStrategy {
    fn default() -> Self {
        let upstream = hopr_strategy::pix::strategy::PixStrategyConfig::default();
        Self {
            price_per_byte: upstream.price_per_byte,
            max_ssa_allocation: upstream.max_ssa_allocation,
            max_spend_per_window: upstream.max_spend_per_window,
            spend_window: upstream.spend_window,
            deposit_buffer_period: upstream.deposit_buffer_period,
        }
    }
}

#[cfg(feature = "pix")]
impl PixEntryStrategy {
    /// The upstream form; an Entry has no recovered key to persist, so only the state password is carried.
    pub(crate) fn to_upstream(
        &self,
        state_password: &PixRecoveryPassword,
    ) -> hopr_strategy::pix::strategy::PixStrategyConfig {
        hopr_strategy::pix::strategy::PixStrategyConfig {
            pix_recovery_password: Some(state_password.clone()),
            price_per_byte: self.price_per_byte,
            max_ssa_allocation: self.max_ssa_allocation,
            max_spend_per_window: self.max_spend_per_window,
            spend_window: self.spend_window,
            deposit_buffer_period: self.deposit_buffer_period,
            ..Default::default()
        }
    }
}

/// Entry-side knobs of the **secp256k1** deposit pool (`pix-test`).
///
/// Defined per pool rather than shared, because upstream is emphatic that the two pools' configs
/// have nothing in common: a retry budget is a fact about resubmitting a transaction to a chain
/// that may drop it, and whether that is even meaningful for the Baby JubJub pool "is not yet
/// decided". A single type with the union of both would invite exactly the analogy upstream warns
/// against.
///
/// `gas_xdai_per_sweep`, `min_node_xdai_reserve` and `max_sweep_retries` are absent for the usual
/// reason: all three belong to the sweep, which an Entry never performs. `blokli_url` and
/// `tx_timeout_multiplier` are absent for the same reason once removed — they configure the
/// short-lived EOA connectors the pool builds, and the only two movements that use them are the
/// sweep and its gas top-up. A deposit goes through the node's own connector, so an Entry never
/// dials that endpoint and its placeholder default is never reached.
#[cfg(all(feature = "pix-test", not(feature = "pix-curvy")))]
#[derive(Debug, Clone, PartialEq)]
pub struct PixEntryPool {
    /// How long the pool keeps polling a stealth address for the deposit to land.
    ///
    /// Also sets the poll cadence, at a tenth of this. That has to stay comfortably below the peer
    /// Exit's `max_deposit_wait + max_ssa_delivery_time`, or only the single immediate balance
    /// check happens before the Exit gives up on the Session.
    ///
    /// Upstream default: 60 s.
    pub max_deposit_tracking_time: Duration,

    /// Attempts *in addition to* the first for a deposit transfer.
    ///
    /// Retrying is safe because every attempt re-reads the destination balance and sends nothing
    /// if it already holds the amount. Upstream default: 3.
    pub max_deposit_retries: usize,

    /// wxHOPR the Safe must still hold after a deposit; a deposit that would breach it is refused.
    ///
    /// Carried rather than left at its default — unusually for a floor, since upstream's is zero on
    /// the grounds that the Safe's wxHOPR *is* the deposit float and nothing else spends it. On an
    /// edge node that is not true: the channel-lifecycle strategy stakes and tops up channels from
    /// the same Safe, so without a floor a busy Session drains the balance those channels are
    /// funded from and the node stops relaying — having paid for quota it can no longer use.
    ///
    /// Set it to the channel budget the node must keep. Upstream default: 0, which lets PIX spend
    /// the Safe to nothing.
    pub min_safe_hopr_reserve: HoprBalance,
}

#[cfg(all(feature = "pix-test", not(feature = "pix-curvy")))]
impl Default for PixEntryPool {
    fn default() -> Self {
        let upstream = hopr_strategy::pix::pools::plain::PoolConfig::default();
        Self {
            max_deposit_tracking_time: upstream.max_deposit_tracking_time,
            max_deposit_retries: upstream.max_deposit_retries,
            min_safe_hopr_reserve: upstream.min_safe_hopr_reserve,
        }
    }
}

#[cfg(all(feature = "pix-test", not(feature = "pix-curvy")))]
impl PixEntryPool {
    /// The selected pool from pool-agnostic knobs; an unset knob keeps its upstream default.
    pub fn from_knobs(knobs: PixEntryPoolKnobs) -> Self {
        let PixEntryPoolKnobs {
            max_deposit_tracking_time,
            max_deposit_retries,
            min_safe_hopr_reserve,
        } = knobs;
        let default = Self::default();
        Self {
            max_deposit_tracking_time: max_deposit_tracking_time
                .unwrap_or(default.max_deposit_tracking_time),
            max_deposit_retries: max_deposit_retries.unwrap_or(default.max_deposit_retries),
            min_safe_hopr_reserve: min_safe_hopr_reserve.unwrap_or(default.min_safe_hopr_reserve),
        }
    }

    /// The upstream form for the pool `pool_id`, with the sweep's gas top-up and retry budget left
    /// at their defaults.
    pub(crate) fn to_upstream(
        &self,
        pool_id: PixPoolId,
    ) -> hopr_strategy::pix::pools::plain::PoolConfig {
        hopr_strategy::pix::pools::plain::PoolConfig {
            pool_id,
            max_deposit_tracking_time: self.max_deposit_tracking_time,
            max_deposit_retries: self.max_deposit_retries,
            min_safe_hopr_reserve: self.min_safe_hopr_reserve,
            ..Default::default()
        }
    }
}

/// Entry-side knobs of the **Baby JubJub** deposit pool (`pix-curvy`).
///
/// Mirrors upstream's `CurvyDepositPoolConfig` except for the two fields the node already knows:
/// `blokli_url` and `state_path`. The Entry shields its float into the Curvy vault, allocates each
/// deposit out of it and submits the proofs, so it reads every other knob — submission path, token
/// id, shielding — itself.
///
/// `blokli_url` is always the Blokli the node was constructed with (`Edgli::new`); a second copy
/// here could only drift from it. `state_path` is derived from [`PixEntryConfig::state_dir`], which
/// is pool-agnostic, so a caller need not know which pool the build selected.
///
/// Upstream keeps each mode and the URL it needs as two fields (`submission` + `relayer_url`,
/// `note_source` + `curvy_indexer_url`) and checks the pairing only when the pool is built. Here
/// the URL lives in the variant that needs it — [`PixCurvySubmission`], [`PixCurvyNoteSource`] —
/// so a relayed or indexer-backed configuration without its endpoint does not compile.
///
/// **The default submission mode differs from upstream:** it is [`PixCurvySubmission::Operator`]
/// here, where upstream defaults to `Relayer`. Upstream's `Relayer` default comes without a
/// relayer URL, and a `Relayer` variant that carries its URL has nothing to stand in for that. See
/// [`Self::submission`]. A production Entry sets `submission` explicitly either way.
///
/// Upstream still applies its `HOPRD_CURVY_*` environment overrides (shielding, submission, relayer
/// URL, note source, indexer URL, token) on top of this when the pool is built, and validates the
/// result there.
///
/// Not destructured exhaustively, since upstream's deprecated `initial_funding` would warn; mirror new upstream fields by hand.
#[cfg(all(feature = "pix-curvy", not(feature = "pix-test")))]
#[derive(Debug, Clone, PartialEq)]
pub struct PixEntryPool {
    /// How long the pool waits for an allocation to be committed and final before resolving to an
    /// error. The first allocation of a run also carries the shield, so size it for that.
    ///
    /// Upstream default: 60 s.
    pub max_deposit_tracking_time: Duration,

    /// Lag budget of one shield into the vault. Upstream default: 5 min.
    pub max_funding_time: Duration,

    /// Wait for an unconfirmed direct shield before resending it. Upstream default: 3 min.
    pub direct_shield_settle_grace: Duration,

    /// The Curvy vault's token id for wxHOPR. Upstream default: 3 (the local Curvy deployment);
    /// on Gnosis it is 2.
    pub token: Option<u64>,

    /// The pool never funds itself; without a policy only `PixFloatHandle::fund` refills the float. A `min_available` below two Session deposits is raised to them. Upstream default: unset.
    pub funding: Option<PixFundingPolicy>,

    /// Name of the environment variable holding the Curvy operator's private key; only read under
    /// [`PixCurvySubmission::Operator`] or [`CurvyShielding::Portal`].
    pub operator_key_env: String,

    /// How the float reaches the vault. Upstream default: [`CurvyShielding::Direct`], straight
    /// from the Safe.
    pub shielding: CurvyShielding,

    /// How proofs reach the chain.
    ///
    /// Default: [`PixCurvySubmission::Operator`], which differs from upstream's `Relayer`. Upstream
    /// deliberately has no default relayer URL, since a misconfigured node that falls back to the
    /// production relayer is worse than one that refuses to start. A variant that carries its URL
    /// cannot express "relayer, URL unset", so the default is the mode that needs no URL. It still
    /// refuses to start until the operator key is set, so a node that was never configured keeps
    /// failing at startup, as it does upstream.
    pub submission: PixCurvySubmission,

    /// Where notes are read from. Upstream default: [`PixCurvyNoteSource::Blokli`].
    pub note_source: PixCurvyNoteSource,

    /// Deprecated upstream and ignored: a direct shield is one wxHOPR call through the shield
    /// router. Kept so existing configurations still parse.
    pub safe_multisend_address: Address,

    /// Local address the relayer host resolves to (e.g. a HOPR session listener); requires [`PixCurvySubmission::Relayer`] with a domain and no explicit port.
    pub relayer_via: Option<std::net::SocketAddr>,

    /// Whether channels are closed once the pool holds less than a top-up and the Safe cannot pay
    /// the refill it will need. Default: on.
    pub reclaim_channels: bool,

    /// Scales the Activation Fee, the funds [`funds_kept_from_data`]. Default: 1.
    pub activation_fee_multiplier: f64,
}

#[cfg(all(feature = "pix-curvy", not(feature = "pix-test")))]
pub use hopr_strategy::pix::pools::curvy::CurvyShielding;

#[cfg(all(feature = "pix-curvy", not(feature = "pix-test")))]
pub use hopr_strategy::pix::strategy::PixFundingPolicy;

/// How the Curvy pool gets its proofs on chain: upstream's `CurvySubmission`, with the relayer's
/// URL held by the variant that needs it.
#[cfg(all(feature = "pix-curvy", not(feature = "pix-test")))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PixCurvySubmission {
    /// Hand each proof to the Curvy relayer at this base URL (`https://api.curvy.box` in
    /// production, `https://api.curvy.dev` for staging). The relayer submits and pays gas, and the
    /// node never appears as a transaction sender.
    Relayer(url::Url),
    /// Sign and submit every proof locally with the Curvy operator key named by
    /// [`PixEntryPool::operator_key_env`].
    Operator,
}

/// Where the Curvy pool reads notes from: upstream's `CurvyNoteSource`, with the indexer's URL
/// held by the variant that needs it.
#[cfg(all(feature = "pix-curvy", not(feature = "pix-test")))]
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PixCurvyNoteSource {
    /// Blokli's own Curvy index, read through the node's Blokli (the one passed to `Edgli::new`).
    #[default]
    Blokli,
    /// Curvy's shared indexer for the deployment, at this base URL (the same gateway host as the
    /// relayer). Only notes are read from it; Blokli still serves everything else.
    CurvyIndexer(url::Url),
}

#[cfg(all(feature = "pix-curvy", not(feature = "pix-test")))]
impl PixCurvySubmission {
    fn to_upstream(
        &self,
    ) -> (
        hopr_strategy::pix::pools::curvy::CurvySubmission,
        Option<url::Url>,
    ) {
        use hopr_strategy::pix::pools::curvy::CurvySubmission;
        match self {
            Self::Relayer(url) => (CurvySubmission::Relayer, Some(url.clone())),
            Self::Operator => (CurvySubmission::Operator, None),
        }
    }
}

#[cfg(all(feature = "pix-curvy", not(feature = "pix-test")))]
impl PixCurvyNoteSource {
    fn to_upstream(
        &self,
    ) -> (
        hopr_strategy::pix::pools::curvy::CurvyNoteSource,
        Option<url::Url>,
    ) {
        use hopr_strategy::pix::pools::curvy::CurvyNoteSource;
        match self {
            Self::Blokli => (CurvyNoteSource::Blokli, None),
            Self::CurvyIndexer(url) => (CurvyNoteSource::CurvyIndexer, Some(url.clone())),
        }
    }
}

#[cfg(all(feature = "pix-curvy", not(feature = "pix-test")))]
impl Default for PixEntryPool {
    /// Upstream's defaults, except `submission` (see the field).
    fn default() -> Self {
        let upstream = hopr_strategy::pix::pools::curvy::PoolConfig::default();
        Self {
            max_deposit_tracking_time: upstream.max_deposit_tracking_time,
            max_funding_time: upstream.max_funding_time,
            direct_shield_settle_grace: upstream.direct_shield_settle_grace,
            token: upstream.token,
            funding: hopr_strategy::pix::strategy::PixStrategyConfig::default().funding,
            operator_key_env: upstream.operator_key_env,
            shielding: upstream.shielding,
            submission: PixCurvySubmission::Operator,
            note_source: PixCurvyNoteSource::Blokli,
            safe_multisend_address: upstream.safe_multisend_address,
            relayer_via: None,
            reclaim_channels: true,
            activation_fee_multiplier: 1.0,
        }
    }
}

#[cfg(all(feature = "pix-curvy", not(feature = "pix-test")))]
impl PixEntryPool {
    /// File name of the original pool's durable state inside [`PixEntryConfig::state_dir`].
    pub const STATE_FILE: &str = "curvy-pix.redb";

    /// File name of the durable state of the pool `pool_id` inside [`PixEntryConfig::state_dir`]:
    /// [`Self::STATE_FILE`] for the original pool, and a name of its own for any other.
    pub fn state_file(pool_id: PixPoolId) -> String {
        if pool_id == PixPoolId::ORIGINAL {
            Self::STATE_FILE.to_owned()
        } else {
            format!("curvy-pix-pool-{pool_id}.redb")
        }
    }

    /// The selected pool from pool-agnostic knobs; an unset knob keeps its upstream default.
    ///
    /// `max_deposit_retries` and `min_safe_hopr_reserve` have no Curvy equivalent: setting either
    /// logs a warning, since a caller who set it expects it to do something, and is otherwise
    /// ignored.
    pub fn from_knobs(knobs: PixEntryPoolKnobs) -> Self {
        let PixEntryPoolKnobs {
            max_deposit_tracking_time,
            max_deposit_retries,
            min_safe_hopr_reserve,
        } = knobs;
        if max_deposit_retries.is_some() || min_safe_hopr_reserve.is_some() {
            tracing::warn!(
                ?max_deposit_retries,
                ?min_safe_hopr_reserve,
                "PIX pool knobs set but ignored: the Curvy pool has no deposit retries or Safe reserve"
            );
        }
        let default = Self::default();
        Self {
            max_deposit_tracking_time: max_deposit_tracking_time
                .unwrap_or(default.max_deposit_tracking_time),
            ..default
        }
    }

    /// The upstream form for the pool `pool_id`. Every field is carried, since none of them is
    /// Exit-side; `blokli` is the node's own and `state_dir` the caller's [`PixEntryConfig::state_dir`].
    pub(crate) fn to_upstream(
        &self,
        pool_id: PixPoolId,
        blokli: &crate::endpoint::BlokliEndpoint,
        state_dir: Option<&std::path::Path>,
    ) -> hopr_strategy::pix::pools::curvy::PoolConfig {
        let Self {
            max_deposit_tracking_time,
            max_funding_time,
            direct_shield_settle_grace,
            token,
            // Carried to the strategy config instead, at build time.
            funding: _,
            operator_key_env,
            shielding,
            submission,
            note_source,
            safe_multisend_address,
            // Applied to the pool's HTTP client instead, at build time.
            relayer_via: _,
            // Read by the reactor's Safe policy.
            reclaim_channels: _,
            activation_fee_multiplier: _,
        } = self.clone();
        let (submission, relayer_url) = submission.to_upstream();
        let (note_source, curvy_indexer_url) = note_source.to_upstream();
        let upstream_default = hopr_strategy::pix::pools::curvy::PoolConfig::default();
        hopr_strategy::pix::pools::curvy::PoolConfig {
            pool_id,
            blokli_url: blokli.url.clone(),
            // The embedder holds system DNS behind its tunnel while a deposit is due; port 0 = the URL's port.
            blokli_dns_override: blokli
                .dns_override
                .map(|o| std::net::SocketAddr::new(o.ip, o.port.unwrap_or(0))),
            max_deposit_tracking_time,
            max_funding_time,
            direct_shield_settle_grace,
            token,
            state_path: state_dir
                .map(|dir| dir.join(Self::state_file(pool_id)))
                .or(upstream_default.state_path),
            operator_key_env,
            shielding,
            submission,
            relayer_url,
            note_source,
            curvy_indexer_url,
            safe_multisend_address,
            ..upstream_default
        }
    }
}

/// This node's own PIX dimensions, as the [`PixParams`](hopr_lib::PixParams) a Session announces.
///
/// Read from the node's installed generator configuration (`protocol.pix`) and nothing else, which
/// is the only source that can be right. The Exit is told these dimensions at Session start, and
/// the node checks the announcement against the generator that will actually produce the shares —
/// a Session whose two disagree is refused, so a quota a *caller* states is a quota that can go
/// stale. There is nothing to state here.
///
/// Mirrors what `hopr-transport` does when it builds that generator, step for step, because the two
/// have to agree:
///
/// - the configuration is validated first, so one the node would reject at startup is rejected here
///   too rather than becoming a plausible-looking quota;
/// - the three dimensions are narrowed with a checked conversion rather than an `as` cast, so a
///   future widening of an upstream range surfaces as an error instead of a silently truncated but
///   valid-looking dimension;
/// - the surplus is read through `PixGlobalConfig::surplus_shares`, never off the `additional_shares`
///   field. That field is `Option` because serde cannot default to a function of a sibling, so
///   reading it directly is how an unset surplus silently becomes zero — no loss tolerance at all,
///   and a quota the Exit will not recognise;
/// - the suite comes from `HoprPixSpec`, so what is announced and what produces the shares are the
///   same build-time choice.
#[cfg(feature = "pix")]
pub fn pix_ssa_quota(cfg: &hopr_lib::config::HoprLibConfig) -> Result<hopr_lib::PixParams> {
    use hopr_lib::exports::transport::HoprPixSpec;

    let pix = &cfg.protocol.pix;
    validator::Validate::validate(pix).map_err(|error| EdgliError::InvalidSetting {
        setting: "PIX configuration",
        source: Box::new(error),
    })?;

    fn narrow<T: TryFrom<usize>>(value: usize, field: &str) -> Result<T> {
        T::try_from(value)
            .map_err(|_| EdgliError::ConfigError(format!("PIX {field} out of range: {value}")))
    }

    hopr_lib::PixParams::try_new_for::<HoprPixSpec>(
        narrow(pix.num_ssa_parts, "num_ssa_parts")?,
        narrow(pix.ssa_part_size, "ssa_part_size")?,
        narrow(pix.surplus_shares(), "additional_shares")?,
    )
    .map_err(|error| EdgliError::InvalidSetting {
        setting: "PIX dimensions",
        source: Box::new(error),
    })
}

/// Bytes of Exit → Entry traffic a single SSA deposit buys.
///
/// `polys_per_ssa × emitted_shares_per_poly × PIX_QUOTA_BYTES_PER_SHARE` (the Session MTU),
/// matching what the Exit computes when it decides whether the offered quota is one it accepts.
/// Multiply by [`PixEntryStrategy::price_per_byte`] for the wxHOPR a single deposit costs, and by
/// the number of SSA cycles a Session is expected to run for the float that Session needs.
///
/// Counts `emitted_shares_per_poly` — threshold *plus* surplus — rather than the threshold alone,
/// and reads it off [`PixParams`](hopr_lib::PixParams) rather than re-deriving it. A polynomial
/// leaves the generator's queue having emitted the surplus whether or not any share was lost, so
/// it is service the Exit performs in every case and is charged for on purchase rather than on
/// claim. Sizing against the threshold alone underpays by the surplus factor — at the shipped
/// 1.25×, a fifth of all Exit → Entry traffic.
#[cfg(feature = "pix")]
pub fn quota_per_ssa(params: &hopr_lib::PixParams) -> u64 {
    u64::from(params.polys_per_ssa())
        * u64::from(params.emitted_shares_per_poly())
        * hopr_lib::exports::transport::session::PIX_QUOTA_BYTES_PER_SHARE
}

/// Bytes of Exit → Entry traffic `funds` buy at a PIX `price_per_byte`
/// ([`PixEntryStrategy::price_per_byte`]): none at a zero price, saturating at `u64::MAX`.
#[cfg(feature = "pix")]
pub fn bytes_at_pix_price(funds: HoprBalance, price_per_byte: HoprBalance) -> u64 {
    if price_per_byte == HoprBalance::zero() {
        return 0;
    }
    let quotient = funds.amount() / price_per_byte.amount();
    quotient.min(u64::MAX.into()).low_u64()
}

/// Strategy configuration for an edge node reactor.
pub struct MultiStrategyConfig {
    /// Ordered list of strategies to run concurrently.
    pub strategies: Vec<EdgeStrategyKind>,
}

impl EdgeStrategyKind {
    fn name(&self) -> &'static str {
        match self {
            Self::ChannelLifecycle(_) => "channel-lifecycle",
            Self::AutoApproval(_) => "auto-approval",
            #[cfg(feature = "pix")]
            Self::Pix(_) => "PIX",
        }
    }
}

impl EdgeStrategyKind {
    /// The deposit pool of a PIX strategy; `None` for any other kind.
    fn pix_pool(&self) -> Option<u8> {
        match self {
            #[cfg(feature = "pix")]
            Self::Pix(cfg) => Some(cfg.pool_id.get()),
            _ => None,
        }
    }
}

impl MultiStrategyConfig {
    /// Rejects more than one strategy of a kind: two channel-lifecycle strategies would fight over
    /// the same channels, and two auto-approvals would race their approvals on the same Safe. PIX
    /// is one strategy per deposit pool, so two PIX strategies have to name different pools: two on
    /// one pool would both pay each of its deposits.
    pub fn validate(&self) -> Result<()> {
        let mut seen = HashSet::new();
        match self
            .strategies
            .iter()
            .find(|s| !seen.insert((s.name(), s.pix_pool())))
        {
            Some(dup) => Err(EdgliError::ConfigError(match dup.pix_pool() {
                Some(pool) => format!(
                    "reactor supports a single PIX strategy per deposit pool, and two name pool {pool}"
                ),
                None => format!("reactor supports a single {} strategy", dup.name()),
            })),
            None => Ok(()),
        }
    }
}

/// Top-level incentive parameters for the channel lifecycle strategy reactor.
///
/// Covers channel funding sizing, population topology, and optional address targeting.
/// Set `channel_allowlist` when using explicit-path routing to restrict channel opening
/// to the required relayer addresses; leave it `None` for quality-score-based peer selection.
#[derive(Debug, Clone, smart_default::SmartDefault)]
pub struct IncentiveConfiguration {
    /// Minimum number of open outgoing channels to maintain. Default: 5.
    #[default = 5]
    pub min_open_channels: usize,

    /// Target number of open outgoing channels to open towards. Default: 8.
    #[default = 8]
    pub target_open_channels: usize,

    /// When `Some`, channels are opened exclusively to these addresses; all other peers
    /// are skipped regardless of quality score. Use this for explicit-path routing to
    /// ensure channels exist to the required relayers. Default: `None` (open to any peer).
    #[default(None)]
    pub channel_allowlist: Option<HashSet<Address>>,

    /// Data volume a single channel should carry before it needs a top-up, used verbatim
    /// as the strategy's initial capacity. Raising it raises what the Safe must hold; a
    /// Safe that falls short tops up partially and goes degraded rather than stopping.
    /// Read the figure to fund off [`minimum_balance_recommendation`].
    ///
    /// Default: `None` — the strategy's own initial capacity.
    #[default(None)]
    pub channel_capacity: Option<ByteSize>,

    /// Data volume added to a channel's stake on top-up. Default: `None` — the strategy's own.
    #[default(None)]
    pub topup_capacity: Option<ByteSize>,

    /// Channel balance (as data capacity) below which a top-up fires. Default: `None` — the strategy's own.
    #[default(None)]
    pub lower_capacity_threshold: Option<ByteSize>,

    /// How each capacity field above converts to a wxHOPR stake. Feeds both the reactor and
    /// the balance recommendation via [`compute_funding_config`], so they can't disagree.
    /// Default: `None` — [`SIZING_MODE`].
    #[default(None)]
    pub sizing_mode: Option<CapacitySizingMode>,
}

impl IncentiveConfiguration {
    pub fn validate(&self) -> Result<()> {
        if self.target_open_channels < self.min_open_channels {
            return Err(EdgliError::ConfigError(format!(
                "target_open_channels ({}) must be >= min_open_channels ({})",
                self.target_open_channels, self.min_open_channels
            )));
        }
        Ok(())
    }
}

/// Packet payload size the strategy divides a data capacity by. Same value as
/// `PacketTransport::packet_payload_size()`, reachable from this ungated module.
fn packet_payload_size() -> u64 {
    hopr_lib::exports::transport::PACKET_PAYLOAD_SIZE as u64
}

/// Supplies the packet payload size to the strategy's funding resolution.
///
/// [`FundingConfig::resolve`] is generic over the transport purely to read this value;
/// forwarding [`packet_payload_size`] keeps capacities and balances on one number.
struct EdgePacketTransport;

impl PacketTransport for EdgePacketTransport {
    fn packet_payload_size() -> usize {
        self::packet_payload_size() as usize
    }
}

/// The wxHOPR the strategy resolves `funding` to at the current ticket economics.
///
/// Delegates to [`FundingConfig::resolve`] rather than reproducing the conversion: a local
/// copy would keep compiling once the upstream formula changes, then quote figures the
/// strategy disagrees with.
fn resolve_funding(
    funding: &FundingConfig,
    ticket_price: HoprBalance,
    win_prob: f64,
) -> ResolvedFunding {
    funding.resolve::<EdgePacketTransport>(ticket_price, win_prob)
}

/// [`FundingConfig`] for the sizing fields on `cfg`: each passed through verbatim, `None`
/// keeping the strategy's default.
pub fn compute_funding_config(cfg: &IncentiveConfiguration) -> Result<FundingConfig> {
    let defaults = FundingConfig::default();

    Ok(FundingConfig {
        initial_capacity: cfg.channel_capacity.unwrap_or(defaults.initial_capacity),
        topup_capacity: cfg.topup_capacity.unwrap_or(defaults.topup_capacity),
        lower_capacity_threshold: cfg
            .lower_capacity_threshold
            .unwrap_or(defaults.lower_capacity_threshold),
        sizing_mode: cfg.sizing_mode.clone().unwrap_or(SIZING_MODE),
    })
}

/// wxHOPR to open `missing_channels` channels plus one top-up for half the target population.
fn channel_stakes(
    ticket_price: HoprBalance,
    win_prob: f64,
    sizing: &IncentiveConfiguration,
    missing_channels: usize,
) -> Result<HoprBalance> {
    let funding = compute_funding_config(sizing)?;
    let resolved = resolve_funding(&funding, ticket_price, win_prob);
    // Half a round: the opens carry the expected spend, a full round mostly idles in the Safe.
    Ok(resolved.required_safe_balance(sizing.target_open_channels.div_ceil(2), missing_channels))
}

/// `policy` with a refill floor of at least two Session `deposit`s.
///
/// A relayed payment also carries the relayer's fee note, quoted per payment, so a pool above a
/// lower floor could neither pay the next Session nor refill. The second deposit is for that note.
#[cfg(feature = "pix-curvy")]
pub(crate) fn refill_before_short(
    policy: PixFundingPolicy,
    deposit: HoprBalance,
) -> PixFundingPolicy {
    let floor = deposit * 2u64;
    if policy.min_available >= floor {
        return policy;
    }
    if floor >= policy.top_up {
        tracing::warn!(
            %deposit, top_up = %policy.top_up,
            "a PIX pool top-up may not pay a Session deposit and the relayer's fee; raise `top_up`"
        );
        return policy;
    }
    tracing::info!(
        configured = %policy.min_available, %floor,
        "raising the PIX pool's refill floor to two Session deposits"
    );
    PixFundingPolicy {
        min_available: floor,
        ..policy
    }
}

/// The Activation Fee, wxHOPR that buys no data: one PIX pool top-up and the opening stake of
/// every channel the strategy needs, times `multiplier`.
pub fn funds_kept_from_data(
    funding: &FundingConfig,
    min_open_channels: usize,
    ticket_price: HoprBalance,
    win_prob: f64,
    pix_top_up: HoprBalance,
    multiplier: f64,
) -> HoprBalance {
    let opening_stake = resolve_funding(funding, ticket_price, win_prob).initial_balance;
    let unscaled = pix_top_up + opening_stake * min_open_channels as u64;
    // In parts per million: a balance has no float arithmetic. Negative and NaN scale to nothing.
    let ppm = (multiplier.max(0.0) * 1e6).round() as u64;
    HoprBalance::from(unscaled.amount() * ppm / 1_000_000u64)
}

/// Floor of the fund pass's refill: proactive top-ups need per-channel history not available here.
fn topup_headroom(
    ticket_price: HoprBalance,
    win_prob: f64,
    sizing: &IncentiveConfiguration,
    open_channel_balances: &[HoprBalance],
) -> Result<HoprBalance> {
    let funding = compute_funding_config(sizing)?;
    let resolved = resolve_funding(&funding, ticket_price, win_prob);
    let drained = open_channel_balances
        .iter()
        .filter(|balance| **balance <= resolved.lower_balance_threshold)
        .count();
    Ok(resolved.topup_balance * drained as u64)
}

/// One channel top-up's stake, as the strategy resolves it at the current ticket economics.
fn channel_top_up(
    ticket_price: HoprBalance,
    win_prob: f64,
    sizing: &IncentiveConfiguration,
) -> Result<HoprBalance> {
    let funding = compute_funding_config(sizing)?;
    Ok(resolve_funding(&funding, ticket_price, win_prob).topup_balance)
}

/// One-time costs still owed before this node can be fully up and running,
/// verified against on-chain state.
#[derive(Clone, Copy, Debug)]
pub struct StartupCosts {
    /// One-time fee still owed before the node can start (today the
    /// key-binding fee); zero once the key is bound on-chain.
    pub fee_to_start: HoprBalance,
    /// Number of on-chain transactions still needed before channel-funding
    /// transactions can begin: Safe + module deployment (when no Safe exists
    /// yet), then Safe registration and the key-binding announcement (when the
    /// key is not bound yet). Zero for a fully set-up node.
    pub txs_to_start: u64,
}

/// Recommended total xDai amount to fund the node with for gas: 0.005 xDai.
///
/// A hardcoded funding target covering all setup transactions plus headroom for
/// the larger Safe + module deployment, distinct from
/// [`BalanceRecommendation::xdai_fee_per_tx`] (the per-transaction fee, which
/// depends on the chain's current gas price). The figure halves upstream's
/// `hopr_lib::SUGGESTED_NATIVE_BALANCE` (0.01 xDai), which suggests roughly
/// double what setup transactions need on Gnosis Chain.
pub fn suggested_xdai_fund_amount() -> XDaiBalance {
    XDaiBalance::from(5_000_000_000_000_000_u64) // 0.005 xDai in wei
}

/// Maximum xDai one transaction can cost at the given chain `max_fee_per_gas`
/// (wei per gas).
///
/// The gas limit is the one `hopr-chain-connector` signs every transaction with
/// (`GasEstimation::default().gas_limit`), so this is the EIP-1559 ceiling the
/// sender authorises — *not* expected spend, which is `gas_used × effective
/// price` and on Gnosis Chain is orders of magnitude lower. Saturates rather
/// than overflowing on an absurd reported gas price. Obtain `max_fee_per_gas`
/// from the chain via `crate::blokli::query_max_fee_per_gas`.
pub fn xdai_fee_per_tx(max_fee_per_gas: u128) -> XDaiBalance {
    let gas_limit = hopr_lib::api::types::chain::payload::GasEstimation::default().gas_limit;
    XDaiBalance::from(max_fee_per_gas.saturating_mul(gas_limit as u128))
}

/// Everything still needed for this node to get going.
#[derive(Clone, Copy, Debug)]
pub struct BalanceRecommendation {
    /// wxHOPR to stake the missing channels plus top-ups for half the target population.
    pub channel_stakes: HoprBalance,
    /// wxHOPR the PIX pool's first top-up shields from the Safe; zero without one.
    pub pix_float: HoprBalance,
    /// Refill for drained open channels; kept out of [`total_wxhopr`](Self::total_wxhopr), which stays from-scratch.
    pub topup_headroom: HoprBalance,
    /// One channel top-up's stake, to count how many top-ups a balance still covers; kept out of
    /// [`total_wxhopr`](Self::total_wxhopr).
    pub channel_top_up: HoprBalance,
    /// One-time fee still owed before the node can start (today the
    /// key-binding fee); zero once the key is bound on-chain.
    pub fee_to_start: HoprBalance,
    /// Number of on-chain transactions still needed before channel-funding
    /// transactions can begin; see [`StartupCosts::txs_to_start`].
    pub txs_to_start: u64,
    /// Maximum xDAI fee per transaction (gas): the gas limit the connector signs
    /// transactions with, times the chain's current `max_fee_per_gas`, so this
    /// tracks the chain and its congestion.
    ///
    /// A ceiling on what one transaction may cost, not expected spend — see
    /// [`xdai_fee_per_tx`]. Use [`xdai_fund_amount`](Self::xdai_fund_amount) for
    /// what to actually fund the node with.
    pub xdai_fee_per_tx: XDaiBalance,
    /// Total xDAI to fund the node with for gas
    /// (fixed at [`suggested_xdai_fund_amount`]).
    pub xdai_fund_amount: XDaiBalance,
}

impl BalanceRecommendation {
    /// Total wxHOPR to fund: channel stakes, the PIX float and the fee to start.
    pub fn total_wxhopr(&self) -> HoprBalance {
        self.channel_stakes + self.pix_float + self.fee_to_start
    }
}

/// Data-throughput capacities of every wxHOPR stake the node can draw on,
/// returned by [`crate::client::Edgli::describe_current_capacity_allocations`].
#[derive(Clone, Debug)]
pub struct CapacityAllocations {
    /// Open outgoing payment channels, keyed by destination peer.
    pub peer_allocations: std::collections::HashMap<Address, Capacity>,
    /// wxHOPR on the node EOA, not yet swept into the Safe.
    pub node: Capacity,
    /// The unallocated wxHOPR balance held in the user's Safe contract.
    pub safe: Capacity,
}

/// Data-throughput capacity for a wxHOPR stake at the current ticket price.
#[derive(Clone, Copy, Debug)]
pub struct Capacity {
    /// wxHOPR stake — locked balance for channels, unallocated balance for the Safe.
    pub stake: HoprBalance,
    /// Expected long-run session-frame count: `floor(stake / (ticket_price × ASSUMED_HOPS))`.
    ///
    /// `ticket_price × ASSUMED_HOPS` is the *expected* per-message drain
    /// (= `face_value × win_prob`), so this figure is win_prob-independent — it reflects
    /// average lifetime throughput.
    pub expected_messages: u64,
    /// Worst-case floor: `floor(stake / face_value)`, where
    /// `face_value = ticket_price × ASSUMED_HOPS / win_prob`.
    ///
    /// Reflects the maximum number of tickets the channel can hold simultaneously
    /// before balance drops below one face value and ticket issuance halts.
    /// Lower win_prob → smaller face value → fewer guaranteed concurrent tickets.
    ///
    /// Independent of [`CapacitySizingMode`] — a protocol constraint, not sizing.
    pub min_guaranteed_messages: u64,
    /// Raw byte capacity: `expected_messages × SESSION_MTU`.
    ///
    /// Session payload bytes, unlike [`FundingConfig`]'s capacities, which the
    /// strategy divides by the larger packet payload.
    pub byte_capacity: u64,
}

/// Compute the recommended wxHOPR and xDAI balances for `missing_channels` new channels,
/// without the PIX float, which only onboarding adds (see [`minimum_balance_recommendation`]).
///
/// `costs` are the one-time startup costs (fee and remaining transactions)
/// reported as their own fields next to the channel stakes; callers obtain
/// them from [`compute_costs_to_start`], which returns zeros for a fully
/// set-up node. On networks with a dust ticket price (e.g. rotsee: 100 wei
/// tickets, 0.01 wxHOPR fee) the fee dominates the recommendation, so omitting
/// it underfunds the node.
///
/// `max_fee_per_gas` is the chain's current EIP-1559 gas price in wei per gas,
/// from which the per-transaction xDai fee is derived; see [`xdai_fee_per_tx`].
///
/// `open_channel_balances` feed [`BalanceRecommendation::topup_headroom`]; empty when onboarding.
pub(crate) fn compute_balance_recommendation(
    ticket_price: HoprBalance,
    win_prob: f64,
    missing_channels: usize,
    costs: StartupCosts,
    sizing: &IncentiveConfiguration,
    open_channel_balances: &[HoprBalance],
    max_fee_per_gas: u128,
) -> Result<BalanceRecommendation> {
    let stake = if missing_channels == 0 {
        HoprBalance::zero()
    } else {
        channel_stakes(ticket_price, win_prob, sizing, missing_channels)?
    };
    Ok(BalanceRecommendation {
        channel_stakes: stake,
        pix_float: HoprBalance::zero(),
        topup_headroom: topup_headroom(ticket_price, win_prob, sizing, open_channel_balances)?,
        channel_top_up: channel_top_up(ticket_price, win_prob, sizing)?,
        fee_to_start: costs.fee_to_start,
        txs_to_start: costs.txs_to_start,
        xdai_fee_per_tx: xdai_fee_per_tx(max_fee_per_gas),
        xdai_fund_amount: suggested_xdai_fund_amount(),
    })
}

/// Compute the data-throughput capacity for a given wxHOPR stake at the current ticket price.
///
/// `win_prob` must be in `(0, 1]`; the same validation guard as [`compute_funding_config`] applies.
pub(crate) fn compute_capacity(
    stake: HoprBalance,
    ticket_price: HoprBalance,
    win_prob: f64,
) -> Result<Capacity> {
    let is_probability = win_prob.is_finite() && win_prob > 0.0 && win_prob <= 1.0;
    if !is_probability {
        return Err(EdgliError::ValidationError(format!(
            "win_prob must be in (0, 1]; got {win_prob}"
        )));
    }
    // Both counts are per *message*, and a message pays `ASSUMED_HOPS` relays: it issues one
    // aggregated ticket of face value `ticket_price × ASSUMED_HOPS / win_prob`, whose expected
    // cost is `ticket_price × ASSUMED_HOPS`. Measuring either against the bare ticket price
    // would report `ASSUMED_HOPS`× more messages than the stake can actually pay for — and the
    // strategy funds and gates on the same hop count, so the two must agree.
    let per_message_drain = ticket_price * ASSUMED_HOPS as u64;
    let expected_messages = if per_message_drain == HoprBalance::zero() {
        0u64
    } else {
        // Clamp to u64::MAX before converting so astronomically large quotients
        // saturate rather than truncate via low_u64().
        let quotient = stake.amount() / per_message_drain.amount();
        quotient.min(u64::MAX.into()).low_u64()
    };
    // face_value = ticket_price × ASSUMED_HOPS / win_prob — balance locked per outstanding ticket.
    let face_value = per_message_drain.div_f64(win_prob)?;
    let min_guaranteed_messages = if face_value == HoprBalance::zero() {
        0u64
    } else {
        let quotient = stake.amount() / face_value.amount();
        quotient.min(u64::MAX.into()).low_u64()
    };
    Ok(Capacity {
        stake,
        expected_messages,
        min_guaranteed_messages,
        byte_capacity: expected_messages.saturating_mul(hopr_lib::SESSION_MTU as u64),
    })
}

/// Returns what this user still owes before being fully up and running,
/// verified against on-chain state: the one-time key-binding (announcement)
/// fee — the full fee when no account exists for `node_address` yet, zero once
/// the key is bound (the fee is never charged twice) — and the number of
/// on-chain transactions left before channel funding can begin (Safe + module
/// deployment, Safe registration, key-binding announcement).
///
/// `node_address` is `None` when the user has no address yet — nothing can be
/// bound, so everything is still owed. `safe_deployed` tells whether a Safe
/// already exists for this user; a running node always has one.
#[cfg(any(feature = "blokli", feature = "runtime-tokio"))]
pub(crate) async fn compute_costs_to_start<T>(
    chain: &T,
    node_address: Option<Address>,
    safe_deployed: bool,
) -> Result<StartupCosts>
where
    T: ChainReadAccountOperations + ChainValues + Sync,
    EdgliError: From<<T as ChainReadAccountOperations>::Error> + From<<T as ChainValues>::Error>,
{
    let bound = match node_address {
        Some(addr) => {
            chain
                .count_accounts(AccountSelector::default().with_chain_key(addr))
                .await?
                > 0
        }
        None => false,
    };
    compute_costs_given_binding(chain, bound, safe_deployed).await
}

/// Same as [`compute_costs_to_start`], for callers that already know whether
/// the key is bound on-chain (for example from a direct Blokli account query).
#[cfg(any(feature = "blokli", feature = "runtime-tokio"))]
pub(crate) async fn compute_costs_given_binding<T>(
    chain: &T,
    bound: bool,
    safe_deployed: bool,
) -> Result<StartupCosts>
where
    T: ChainValues + Sync,
    EdgliError: From<<T as ChainValues>::Error>,
{
    let fee_to_start = if bound {
        HoprBalance::zero()
    } else {
        chain.key_binding_fee().await?
    };
    // Startup submits: Safe + module deployment (unless one exists), then Safe
    // registration and the key-binding announcement (skipped once the key is
    // bound — a bound key implies a completed registration).
    let txs_to_start = u64::from(!safe_deployed) + if bound { 0 } else { 2 };
    Ok(StartupCosts {
        fee_to_start,
        txs_to_start,
    })
}

/// Returns the minimum recommended wxHOPR and xDAI for this node to open
/// `cfg.target_open_channels` channels from scratch and shield `pix_float` into its PIX pool.
///
/// `pix_float` is the PIX pool's initial funding, drawn from the same Safe; zero without a pool.
///
/// Queries ticket pricing from the safeless chain interactor so this can be
/// called before the full node is started (e.g. during onboarding). The
/// one-time key-binding (announcement) fee is included on top of the channel
/// stakes only when the node's key is not yet bound on-chain.
#[cfg(feature = "blokli")]
pub async fn minimum_balance_recommendation(
    incentive_ops: &dyn crate::blokli::IncentiveOperations,
    cfg: &IncentiveConfiguration,
    pix_float: HoprBalance,
) -> Result<BalanceRecommendation> {
    let stats = incentive_ops.ticket_stats().await?;
    let win_prob = stats.winning_probability.as_f64();
    let costs = incentive_ops.compute_costs_to_start().await?;
    let max_fee_per_gas = incentive_ops.max_fee_per_gas().await?;
    let rec = compute_balance_recommendation(
        stats.ticket_price,
        win_prob,
        cfg.target_open_channels,
        costs,
        cfg,
        // Onboarding: no open channels yet, so nothing to top up.
        &[],
        max_fee_per_gas,
    )?;
    Ok(BalanceRecommendation { pix_float, ..rec })
}

/// Returns the default [`MultiStrategyConfig`] for an edge client reactor.
///
/// Takes no chain reading: the capacities are the requested volume and the strategy's own
/// defaults, and the winning probability only enters when the strategy resolves them to
/// balances each tick — so this tracks a changing win prob rather than pinning it.
pub fn default_strategy_cfg(sizing: &IncentiveConfiguration) -> Result<MultiStrategyConfig> {
    sizing.validate()?;
    let funding = compute_funding_config(sizing)?;
    tracing::info!(
        requested_capacity = ?sizing.channel_capacity,
        initial_capacity = %funding.initial_capacity,
        topup_capacity = %funding.topup_capacity,
        // The threshold that decides when a top-up fires, and so the first value
        // to reach for when investigating a channel that stalled mid-relay.
        lower_capacity_threshold = %funding.lower_capacity_threshold,
        sizing_mode = ?funding.sizing_mode,
        "channel-lifecycle funding configured"
    );
    let cfg = ChannelLifecycleConfig {
        funding,
        population: PopulationConfig {
            min_open_channels: sizing.min_open_channels,
            target_open_channels: sizing.target_open_channels,
            ..Default::default()
        },
        eligibility: EligibilityConfig {
            allowlist: sizing.channel_allowlist.clone(),
            ..Default::default()
        },
        ..Default::default()
    };
    // ChannelLifecycle stays first: callers adjust it as `strategies[0]`.
    Ok(MultiStrategyConfig {
        strategies: vec![
            EdgeStrategyKind::ChannelLifecycle(Box::new(cfg)),
            EdgeStrategyKind::AutoApproval(AutoApprovalStrategyConfig::default()),
        ],
    })
}

#[cfg(test)]
mod tests {
    use hopr_lib::api::types::primitive::prelude::HoprBalance;

    use super::*;
    #[cfg(all(feature = "pix-curvy", not(feature = "pix-test")))]
    use crate::endpoint::{BlokliDnsOverride, BlokliEndpoint};

    /// Fully set-up node: no fee owed, no startup transactions left.
    fn no_startup_costs() -> StartupCosts {
        StartupCosts {
            fee_to_start: HoprBalance::zero(),
            txs_to_start: 0,
        }
    }

    /// Gnosis-typical gas price in wei per gas (2 Gwei).
    const TEST_MAX_FEE_PER_GAS: u128 = 2_000_000_000;

    /// Winning probabilities spanning the range the network may run at.
    const WIN_PROBS: [f64; 6] = [1.0, 0.5, 0.1, 0.01, 0.001, 0.0001];

    #[test]
    fn funding_config_uses_the_requested_capacity_verbatim() {
        // The requested volume is the only field taken from the caller, and it is passed
        // through as-is: no rounding, no floor, no conversion.
        let requested = ByteSize::mb(100);
        let cfg = compute_funding_config(&IncentiveConfiguration {
            channel_capacity: Some(requested),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(cfg.initial_capacity, requested);
    }

    #[test]
    fn funding_config_falls_back_to_the_strategy_default_capacity() {
        let cfg = compute_funding_config(&IncentiveConfiguration::default()).unwrap();
        assert_eq!(
            cfg.initial_capacity,
            FundingConfig::default().initial_capacity
        );
    }

    #[test]
    fn funding_config_defers_topup_and_lower_threshold_to_the_strategy_when_unset() {
        // Unset case only — see funding_config_honours_explicit_topup_and_lower_threshold_overrides for the override.
        let defaults = FundingConfig::default();
        for requested in [None, Some(ByteSize::mb(50)), Some(ByteSize::gib(4))] {
            let cfg = compute_funding_config(&IncentiveConfiguration {
                channel_capacity: requested,
                ..Default::default()
            })
            .unwrap();
            assert_eq!(cfg.topup_capacity, defaults.topup_capacity, "{requested:?}");
            assert_eq!(
                cfg.lower_capacity_threshold, defaults.lower_capacity_threshold,
                "{requested:?}"
            );
        }
    }

    #[test]
    fn funding_config_honours_explicit_topup_and_lower_threshold_overrides() {
        let topup = ByteSize::mib(384);
        let lower = ByteSize::mib(128);
        let cfg = compute_funding_config(&IncentiveConfiguration {
            topup_capacity: Some(topup),
            lower_capacity_threshold: Some(lower),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(cfg.topup_capacity, topup);
        assert_eq!(cfg.lower_capacity_threshold, lower);
    }

    #[test]
    fn funding_config_honours_an_explicit_sizing_mode() {
        // The default (None) case is pinned by funding_config_uses_probabilistic_sizing.
        let cfg = compute_funding_config(&IncentiveConfiguration {
            sizing_mode: Some(CapacitySizingMode::Deterministic),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(cfg.sizing_mode, CapacitySizingMode::Deterministic);
    }

    #[test]
    fn funding_config_explicit_deterministic_mode_drops_the_variance_buffer() {
        // Proves the override reaches resolve_funding, not just FundingConfig's stored enum.
        let price = HoprBalance::new_base(10);
        let probabilistic = compute_funding_config(&IncentiveConfiguration::default()).unwrap();
        let deterministic = compute_funding_config(&IncentiveConfiguration {
            sizing_mode: Some(CapacitySizingMode::Deterministic),
            ..Default::default()
        })
        .unwrap();
        for p in [0.5, 0.1, 0.01, 0.001] {
            let probabilistic_stake = resolve_funding(&probabilistic, price, p).initial_balance;
            let deterministic_stake = resolve_funding(&deterministic, price, p).initial_balance;
            assert!(
                deterministic_stake < probabilistic_stake,
                "p={p}: deterministic {deterministic_stake} should be strictly below \
                 probabilistic {probabilistic_stake}"
            );
        }
    }

    #[test]
    fn funding_config_passes_an_extreme_capacity_through_verbatim() {
        // Nothing sits between the request and the strategy, so no capacity is rejected.
        let cfg = compute_funding_config(&IncentiveConfiguration {
            channel_capacity: Some(ByteSize::b(u64::MAX)),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(cfg.initial_capacity, ByteSize::b(u64::MAX));
    }

    #[test]
    fn funding_config_uses_probabilistic_sizing() {
        // `resolve_funding` asks the strategy to resolve whichever mode is set here, so
        // this pins the mode itself rather than any restatement of its arithmetic.
        let cfg = compute_funding_config(&IncentiveConfiguration::default()).unwrap();
        assert!(
            matches!(
                cfg.sizing_mode,
                CapacitySizingMode::Probabilistic { success_probability }
                    if success_probability == SIZING_SUCCESS_PROBABILITY
            ),
            "expected Probabilistic({SIZING_SUCCESS_PROBABILITY}), got {:?}",
            cfg.sizing_mode
        );
    }

    #[test]
    fn resolved_stake_carries_the_variance_buffer() {
        // Guards against the mode silently collapsing to the mean drain: below
        // win_prob = 1 the Probabilistic term must add k, sigma on top of N x hops x price.
        let price = HoprBalance::new_base(10);
        let cfg = compute_funding_config(&IncentiveConfiguration::default()).unwrap();
        let packets = cfg
            .initial_capacity
            .as_u64()
            .div_ceil(packet_payload_size());
        let mean_drain = price * packets * ASSUMED_HOPS as u64;
        for p in [0.5, 0.1, 0.01, 0.001] {
            let stake = resolve_funding(&cfg, price, p).initial_balance;
            assert!(
                stake > mean_drain,
                "p={p}: stake {stake} should exceed mean drain {mean_drain}"
            );
        }
    }

    #[test]
    fn resolved_stake_at_win_prob_one_equals_mean_drain() {
        // At win_prob = 1 the variance vanishes, so Probabilistic collapses onto
        // Deterministic and the stake is exactly the mean drain.
        // A small capacity keeps the packet count well inside f64's exact-integer range;
        // at the default 1 GiB it is ~1M packets and the strategy's f64 pipeline lands a
        // few wei off, which says nothing about the mode collapsing.
        let price = HoprBalance::new_base(10);
        let cfg = compute_funding_config(&IncentiveConfiguration {
            channel_capacity: Some(ByteSize::kb(10)),
            ..Default::default()
        })
        .unwrap();
        let packets = cfg
            .initial_capacity
            .as_u64()
            .div_ceil(packet_payload_size());
        assert_eq!(
            resolve_funding(&cfg, price, 1.0).initial_balance,
            price * packets * ASSUMED_HOPS as u64
        );
    }

    #[test]
    fn balance_recommendation_matches_strategy_initial_stake() {
        // One opening stake per missing channel plus the half top-up round.
        for price in [HoprBalance::new_base(10), HoprBalance::from(100u32)] {
            for p in [1.0, 0.01, 0.001] {
                let sizing = IncentiveConfiguration::default();
                let cfg = compute_funding_config(&sizing).unwrap();
                let resolved = resolve_funding(&cfg, price, p);
                let half_round =
                    resolved.topup_balance * sizing.target_open_channels.div_ceil(2) as u64;

                for missing in [1usize, 64] {
                    let rec = compute_balance_recommendation(
                        price,
                        p,
                        missing,
                        no_startup_costs(),
                        &sizing,
                        &[],
                        TEST_MAX_FEE_PER_GAS,
                    )
                    .unwrap();
                    assert_eq!(
                        rec.channel_stakes,
                        resolved.initial_balance * missing as u64 + half_round,
                        "price={price}, p={p}, missing={missing}"
                    );
                }
            }
        }
    }

    #[test]
    fn balance_recommendation_tops_up_half_the_target_population() {
        // 8 target channels → 4 top-ups of headroom.
        let price = HoprBalance::new_base(10);
        let sizing = IncentiveConfiguration::default();
        for p in WIN_PROBS {
            let cfg = compute_funding_config(&sizing).unwrap();
            let resolved = resolve_funding(&cfg, price, p);
            let rec = compute_balance_recommendation(
                price,
                p,
                1,
                no_startup_costs(),
                &sizing,
                &[],
                TEST_MAX_FEE_PER_GAS,
            )
            .unwrap();
            assert_eq!(
                rec.channel_stakes - resolved.initial_balance,
                resolved.topup_balance * 4u64,
                "p={p}"
            );
        }
    }

    #[test]
    fn balance_recommendation_tracks_requested_capacity() {
        // Regression: the recommendation is derived from the same funding config the
        // reactor runs on. If it ignored `channel_capacity` a node funded to the reported
        // figure could never open a channel at the requested volume.
        let price = HoprBalance::new_base(10);
        let requested_cfg = IncentiveConfiguration {
            channel_capacity: Some(ByteSize::gib(4)),
            ..Default::default()
        };
        for p in [1.0, 0.01, 0.001] {
            let cfg = compute_funding_config(&requested_cfg).unwrap();
            let expected = resolve_funding(&cfg, price, p)
                .required_safe_balance(requested_cfg.target_open_channels.div_ceil(2), 1);
            let rec = compute_balance_recommendation(
                price,
                p,
                1,
                no_startup_costs(),
                &requested_cfg,
                &[],
                TEST_MAX_FEE_PER_GAS,
            )
            .unwrap();
            assert_eq!(rec.channel_stakes, expected, "p={p}");

            let default = compute_balance_recommendation(
                price,
                p,
                1,
                no_startup_costs(),
                &IncentiveConfiguration::default(),
                &[],
                TEST_MAX_FEE_PER_GAS,
            )
            .unwrap();
            assert!(
                rec.channel_stakes > default.channel_stakes,
                "p={p}: a 4 GiB request must cost more than the default capacity"
            );
        }
    }

    #[test]
    fn incentive_configuration_default_channel_capacity_is_none() {
        assert!(IncentiveConfiguration::default().channel_capacity.is_none());
    }

    #[test]
    fn incentive_configuration_default_sizing_overrides_are_none() {
        let cfg = IncentiveConfiguration::default();
        assert!(cfg.topup_capacity.is_none());
        assert!(cfg.lower_capacity_threshold.is_none());
        assert!(cfg.sizing_mode.is_none());
    }

    #[test]
    fn compute_funding_config_default_sizing_has_one_strategy_shape() {
        // Smoke-test: can build a MultiStrategyConfig from compute_funding_config output
        let funding = compute_funding_config(&IncentiveConfiguration::default()).unwrap();
        let lifecycle_cfg = ChannelLifecycleConfig {
            funding,
            ..Default::default()
        };
        let cfg = MultiStrategyConfig {
            strategies: vec![EdgeStrategyKind::ChannelLifecycle(Box::new(lifecycle_cfg))],
        };
        assert_eq!(cfg.strategies.len(), 1);
        assert!(matches!(
            cfg.strategies[0],
            EdgeStrategyKind::ChannelLifecycle(_)
        ));
    }

    #[test]
    fn validate_rejects_a_second_strategy_of_a_kind() {
        let mut cfg = default_strategy_cfg(&IncentiveConfiguration::default()).unwrap();
        assert!(cfg.validate().is_ok());

        cfg.strategies.push(EdgeStrategyKind::AutoApproval(
            AutoApprovalStrategyConfig::default(),
        ));
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("single auto-approval strategy"), "{err}");
    }

    /// PIX is one strategy per deposit pool: stanzas for different pools run side by side, and a
    /// second one for the same pool is refused.
    #[cfg(feature = "pix")]
    #[test]
    fn validate_allows_one_pix_strategy_per_pool() {
        let pix = |pool: u8| {
            EdgeStrategyKind::Pix(Box::new(PixEntryConfig {
                pool_id: PixPoolId::new(pool),
                strategy: PixEntryStrategy::default(),
                pool: PixEntryPool::default(),
                state_dir: None,
                state_password: test_password(),
            }))
        };
        let mut cfg = default_strategy_cfg(&IncentiveConfiguration::default()).unwrap();
        cfg.strategies.extend([pix(0), pix(7)]);
        assert!(cfg.validate().is_ok(), "two pools, two strategies");

        cfg.strategies.push(pix(7));
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("two name pool 7"), "{err}");
    }

    #[test]
    fn default_strategy_cfg_keeps_the_safe_allowance_topped_up() {
        let cfg = default_strategy_cfg(&IncentiveConfiguration::default()).unwrap();
        assert!(matches!(
            cfg.strategies[0],
            EdgeStrategyKind::ChannelLifecycle(_)
        ));
        assert!(
            cfg.strategies.iter().any(|s| matches!(
                s,
                EdgeStrategyKind::AutoApproval(c) if *c == AutoApprovalStrategyConfig::default()
            )),
            "the default strategies must include AutoApproval"
        );
    }

    #[test]
    fn default_strategy_cfg_carries_every_sizing_override_through_to_the_reactor() {
        // default_strategy_cfg is what reactor callers use — prove it wires overrides through too.
        let sizing = IncentiveConfiguration {
            channel_capacity: Some(ByteSize::mib(640)),
            topup_capacity: Some(ByteSize::mib(384)),
            lower_capacity_threshold: Some(ByteSize::mib(128)),
            sizing_mode: Some(CapacitySizingMode::Deterministic),
            ..Default::default()
        };
        let cfg = default_strategy_cfg(&sizing).unwrap();
        let EdgeStrategyKind::ChannelLifecycle(lifecycle_cfg) = &cfg.strategies[0] else {
            panic!("default_strategy_cfg must yield a ChannelLifecycle strategy first");
        };
        let funding = &lifecycle_cfg.funding;
        assert_eq!(funding.initial_capacity, ByteSize::mib(640));
        assert_eq!(funding.topup_capacity, ByteSize::mib(384));
        assert_eq!(funding.lower_capacity_threshold, ByteSize::mib(128));
        assert_eq!(funding.sizing_mode, CapacitySizingMode::Deterministic);
    }

    #[test]
    fn channel_sizing_defaults_match_population_config_defaults() {
        let sizing = IncentiveConfiguration::default();
        let population = PopulationConfig::default();
        assert_eq!(sizing.min_open_channels, population.min_open_channels);
        assert_eq!(sizing.target_open_channels, population.target_open_channels);
    }

    #[test]
    fn suggested_xdai_fund_amount_is_0_005_xdai() {
        assert_eq!(suggested_xdai_fund_amount(), "0.005 xdai".parse().unwrap());
    }

    #[test]
    fn xdai_fee_per_tx_scales_with_gas_price() {
        let base = xdai_fee_per_tx(TEST_MAX_FEE_PER_GAS);
        assert_eq!(xdai_fee_per_tx(TEST_MAX_FEE_PER_GAS * 2), base * 2u64);
        assert_eq!(xdai_fee_per_tx(0), XDaiBalance::zero());
    }

    #[test]
    fn xdai_fee_per_tx_is_the_signed_gas_limit_times_price() {
        // Read the limit off GasEstimation rather than restating 10_000_000, so an
        // upstream change to what the connector signs with fails this loudly
        // instead of being masked by a hardcoded copy.
        let gas_limit = hopr_lib::api::types::chain::payload::GasEstimation::default().gas_limit;
        let expected = XDaiBalance::from(TEST_MAX_FEE_PER_GAS * gas_limit as u128);
        assert_eq!(xdai_fee_per_tx(TEST_MAX_FEE_PER_GAS), expected);
        // 10M gas at 2 Gwei, today's upstream default.
        assert_eq!(
            xdai_fee_per_tx(TEST_MAX_FEE_PER_GAS),
            "0.02 xdai".parse().unwrap()
        );
    }

    #[test]
    fn xdai_fee_per_tx_is_a_ceiling_not_expected_spend() {
        // Deliberately above the fund amount, and not the defect this field used
        // to have: it is the EIP-1559 maximum the sender authorises (the signed
        // gas limit x max_fee_per_gas), while xdai_fund_amount is what a node
        // actually needs. Actual spend is gas_used x effective price, far lower.
        // Previously the field held hopr_lib::SUGGESTED_NATIVE_BALANCE — a *total*
        // funding suggestion misapplied per transaction, arbitrary in either role.
        assert!(xdai_fee_per_tx(TEST_MAX_FEE_PER_GAS) > suggested_xdai_fund_amount());
    }

    #[test]
    fn xdai_fee_per_tx_saturates_on_absurd_gas_price() {
        // An absurd reported gas price must clamp, not overflow.
        let _ = xdai_fee_per_tx(u128::MAX);
    }

    #[test]
    fn channel_top_up_is_the_resolved_top_up_outside_the_total() {
        let price = HoprBalance::new_base(10);
        let sizing = IncentiveConfiguration::default();
        let resolved = resolve_funding(&compute_funding_config(&sizing).unwrap(), price, 1.0);
        let rec = compute_balance_recommendation(
            price,
            1.0,
            0,
            no_startup_costs(),
            &sizing,
            &[],
            TEST_MAX_FEE_PER_GAS,
        )
        .unwrap();
        assert_eq!(rec.channel_top_up, resolved.topup_balance);
        assert_eq!(rec.total_wxhopr(), HoprBalance::zero());
    }

    #[test]
    fn channel_top_up_at_piz_palu_prices() {
        // 2.16e-6 wxHOPR tickets at a win probability of 8.64e-7: two winning tickets, as piz-palu-prod channels hold.
        let rec = compute_balance_recommendation(
            HoprBalance::from(2_160_000_000_000_u64),
            8.64e-7,
            0,
            no_startup_costs(),
            &IncentiveConfiguration::default(),
            &[],
            TEST_MAX_FEE_PER_GAS,
        )
        .unwrap();
        assert_eq!(
            rec.channel_top_up,
            HoprBalance::from(15_000_000_000_185_455_596_u64)
        );
    }

    #[cfg(feature = "pix")]
    #[test]
    fn the_activation_fee_scales_with_its_multiplier() {
        let funding = FundingConfig::default();
        let price = HoprBalance::new_base(1);
        let top_up = HoprBalance::new_base(35);
        let fee = |channels, multiplier| {
            funds_kept_from_data(&funding, channels, price, 1.0, top_up, multiplier)
        };
        let stake = resolve_funding(&funding, price, 1.0).initial_balance;
        assert_eq!(fee(5, 1.0), top_up + stake * 5);
        assert_eq!(fee(0, 0.5).amount(), top_up.amount() / 2);
        assert_eq!(fee(5, 0.0), HoprBalance::zero());
        assert_eq!(fee(5, -1.0), HoprBalance::zero());
        assert_eq!(fee(5, f64::NAN), HoprBalance::zero());
    }

    #[test]
    fn bytes_at_pix_price_floors_partial_bytes() {
        let price = HoprBalance::from(9_000_000_000_u64);
        assert_eq!(
            bytes_at_pix_price(HoprBalance::from(90_000_000_000_u64), price),
            10
        );
        assert_eq!(
            bytes_at_pix_price(HoprBalance::from(89_999_999_999_u64), price),
            9
        );
    }

    #[cfg(feature = "pix")]
    #[test]
    fn bytes_at_pix_price_is_zero_without_a_price_and_saturates() {
        assert_eq!(
            bytes_at_pix_price(HoprBalance::new_base(1), HoprBalance::zero()),
            0
        );
        let one_wei = HoprBalance::from(1_u64);
        assert_eq!(
            bytes_at_pix_price(HoprBalance::new_base(1_000_000_000), one_wei),
            u64::MAX
        );
    }

    #[test]
    fn compute_balance_recommendation_zero_missing_returns_zero_wxhopr() {
        let rec = compute_balance_recommendation(
            HoprBalance::new_base(10),
            1.0,
            0,
            no_startup_costs(),
            &IncentiveConfiguration::default(),
            &[],
            TEST_MAX_FEE_PER_GAS,
        )
        .unwrap();
        assert_eq!(rec.total_wxhopr(), HoprBalance::zero());
        assert_eq!(rec.topup_headroom, HoprBalance::zero());
        assert_eq!(rec.xdai_fee_per_tx, xdai_fee_per_tx(TEST_MAX_FEE_PER_GAS));
        assert_eq!(rec.xdai_fund_amount, suggested_xdai_fund_amount());
    }

    #[test]
    fn topup_headroom_counts_only_drained_channels_when_nothing_missing() {
        // The starved-channel case: complete population, so stakes are zero, yet one channel needs a refill.
        let price = HoprBalance::new_base(10);
        let sizing = IncentiveConfiguration::default();
        let resolved = resolve_funding(&compute_funding_config(&sizing).unwrap(), price, 1.0);
        let balances = [resolved.lower_balance_threshold, resolved.initial_balance];
        let rec = compute_balance_recommendation(
            price,
            1.0,
            0,
            no_startup_costs(),
            &sizing,
            &balances,
            TEST_MAX_FEE_PER_GAS,
        )
        .unwrap();
        assert_eq!(rec.channel_stakes, HoprBalance::zero());
        assert_eq!(rec.topup_headroom, resolved.topup_balance);
        assert_eq!(rec.total_wxhopr(), HoprBalance::zero());
    }

    #[test]
    fn topup_headroom_zero_when_all_channels_above_threshold() {
        let price = HoprBalance::new_base(10);
        let sizing = IncentiveConfiguration::default();
        let resolved = resolve_funding(&compute_funding_config(&sizing).unwrap(), price, 1.0);
        let full = resolved.initial_balance;
        assert!(full > resolved.lower_balance_threshold, "test premise");
        let rec = compute_balance_recommendation(
            price,
            1.0,
            0,
            no_startup_costs(),
            &sizing,
            &[full, full, full],
            TEST_MAX_FEE_PER_GAS,
        )
        .unwrap();
        assert_eq!(rec.channel_stakes, HoprBalance::zero());
        assert_eq!(rec.topup_headroom, HoprBalance::zero());
    }

    #[test]
    fn compute_balance_recommendation_includes_startup_costs() {
        // rotsee-like: the fee dwarfs the channel stakes and must be reported
        // both as its own field and in the total
        let fee = HoprBalance::new_base(3);
        let rec = compute_balance_recommendation(
            HoprBalance::new_base(10),
            1.0,
            8,
            StartupCosts {
                fee_to_start: fee,
                txs_to_start: 3,
            },
            &IncentiveConfiguration::default(),
            &[],
            TEST_MAX_FEE_PER_GAS,
        )
        .unwrap();
        let stakes = resolve_funding(
            &compute_funding_config(&IncentiveConfiguration::default()).unwrap(),
            HoprBalance::new_base(10),
            1.0,
        )
        .required_safe_balance(
            IncentiveConfiguration::default()
                .target_open_channels
                .div_ceil(2),
            8,
        );
        assert_eq!(rec.channel_stakes, stakes);
        assert_eq!(rec.fee_to_start, fee);
        assert_eq!(rec.txs_to_start, 3);
        assert_eq!(rec.total_wxhopr(), stakes + fee);
    }

    #[test]
    fn total_wxhopr_includes_pix_float() {
        let fee = HoprBalance::new_base(10);
        let rec = compute_balance_recommendation(
            HoprBalance::new_base(10),
            1.0,
            8,
            StartupCosts {
                fee_to_start: fee,
                txs_to_start: 3,
            },
            &IncentiveConfiguration::default(),
            &[],
            TEST_MAX_FEE_PER_GAS,
        )
        .unwrap();
        assert_eq!(rec.pix_float, HoprBalance::zero());
        let float = HoprBalance::new_base(35);
        let onboarding = BalanceRecommendation {
            pix_float: float,
            ..rec
        };
        assert_eq!(onboarding.total_wxhopr(), rec.channel_stakes + float + fee);
    }

    #[test]
    fn compute_balance_recommendation_zero_missing_still_includes_fee() {
        // No channels to fund, key not yet bound: recommendation is exactly the
        // fee — and a zero ticket price must not error on this path.
        let fee = HoprBalance::new_base(1);
        let rec = compute_balance_recommendation(
            HoprBalance::zero(),
            1.0,
            0,
            StartupCosts {
                fee_to_start: fee,
                txs_to_start: 2,
            },
            &IncentiveConfiguration::default(),
            &[],
            TEST_MAX_FEE_PER_GAS,
        )
        .unwrap();
        assert_eq!(rec.channel_stakes, HoprBalance::zero());
        assert_eq!(rec.fee_to_start, fee);
        assert_eq!(rec.txs_to_start, 2);
        assert_eq!(rec.total_wxhopr(), fee);
    }

    #[test]
    fn compute_balance_recommendation_scales_by_missing_channels() {
        // Only the opening stakes scale with the missing count; the half round is fixed.
        let price = HoprBalance::new_base(10);
        let sizing = IncentiveConfiguration::default();
        let resolved = resolve_funding(&compute_funding_config(&sizing).unwrap(), price, 1.0);
        let half_round = resolved.topup_balance * sizing.target_open_channels.div_ceil(2) as u64;
        let rec = compute_balance_recommendation(
            price,
            1.0,
            8,
            no_startup_costs(),
            &sizing,
            &[],
            TEST_MAX_FEE_PER_GAS,
        )
        .unwrap();
        let eight = resolved.initial_balance * 8u64 + half_round;
        assert_eq!(rec.channel_stakes, eight);
        let one = compute_balance_recommendation(
            price,
            1.0,
            1,
            no_startup_costs(),
            &sizing,
            &[],
            TEST_MAX_FEE_PER_GAS,
        )
        .unwrap();
        assert_eq!(
            eight - one.channel_stakes,
            resolved.initial_balance * 7u64,
            "seven extra opens must cost seven opening stakes and nothing else"
        );
        assert_eq!(rec.fee_to_start, HoprBalance::zero());
        assert_eq!(rec.txs_to_start, 0);
        assert_eq!(rec.total_wxhopr(), eight);
        assert_eq!(rec.xdai_fee_per_tx, xdai_fee_per_tx(TEST_MAX_FEE_PER_GAS));
        assert_eq!(rec.xdai_fund_amount, suggested_xdai_fund_amount());
    }

    #[test]
    fn compute_balance_recommendation_rises_as_win_prob_falls() {
        // The capacity is fixed now, so the mean drain does not move with win_prob. What
        // still grows is the variance buffer (σ ∝ 1/√p) and the one-winning-ticket floor
        // (∝ 1/p), so a lower win_prob must cost strictly more.
        let full = compute_balance_recommendation(
            HoprBalance::new_base(10),
            1.0,
            1,
            no_startup_costs(),
            &IncentiveConfiguration::default(),
            &[],
            TEST_MAX_FEE_PER_GAS,
        )
        .unwrap();
        let half = compute_balance_recommendation(
            HoprBalance::new_base(10),
            0.5,
            1,
            no_startup_costs(),
            &IncentiveConfiguration::default(),
            &[],
            TEST_MAX_FEE_PER_GAS,
        )
        .unwrap();
        assert!(
            half.channel_stakes > full.channel_stakes,
            "expected a strictly larger stake at the lower win_prob, got {} vs {}",
            half.channel_stakes,
            full.channel_stakes
        );
    }

    #[test]
    fn compute_balance_recommendation_zero_target_yields_zero() {
        let rec = compute_balance_recommendation(
            HoprBalance::new_base(10),
            1.0,
            0,
            no_startup_costs(),
            &IncentiveConfiguration::default(),
            &[],
            TEST_MAX_FEE_PER_GAS,
        )
        .unwrap();
        assert_eq!(rec.total_wxhopr(), HoprBalance::zero());
    }

    #[test]
    fn compute_capacity_basic_arithmetic() {
        // A message pays ASSUMED_HOPS (3) relays, so it drains 10 × 3 = 30 per message:
        // expected = 900 / 30 = 30, and at win_prob = 1 the face value is the same 30.
        let cap =
            compute_capacity(HoprBalance::new_base(900), HoprBalance::new_base(10), 1.0).unwrap();
        assert_eq!(cap.expected_messages, 30);
        assert_eq!(cap.min_guaranteed_messages, 30);
        assert_eq!(cap.byte_capacity, 30 * hopr_lib::SESSION_MTU as u64);
        assert_eq!(cap.stake, HoprBalance::new_base(900));
    }

    /// The hop factor must be the one the strategy funds with, or a stake reports more
    /// payable messages than it can cover and the funding-issue checks under-report.
    #[test]
    fn compute_capacity_counts_every_paid_hop() {
        let price = HoprBalance::new_base(10);
        let stake = price * 30u64;
        let cap = compute_capacity(stake, price, 1.0).unwrap();
        assert_eq!(
            cap.expected_messages,
            30 / ASSUMED_HOPS as u64,
            "a message must be charged for all {ASSUMED_HOPS} paid hops"
        );
    }

    #[test]
    fn compute_capacity_balance_below_one_message_drain() {
        // 5 is below the 10 × 3 a single message costs, so nothing is payable.
        let cap =
            compute_capacity(HoprBalance::new_base(5), HoprBalance::new_base(10), 1.0).unwrap();
        assert_eq!(cap.expected_messages, 0);
        assert_eq!(cap.min_guaranteed_messages, 0);
        assert_eq!(cap.byte_capacity, 0);
    }

    #[test]
    fn compute_capacity_zero_ticket_price() {
        let cap = compute_capacity(HoprBalance::new_base(100), HoprBalance::zero(), 1.0).unwrap();
        assert_eq!(cap.expected_messages, 0);
        assert_eq!(cap.min_guaranteed_messages, 0);
        assert_eq!(cap.byte_capacity, 0);
    }

    #[test]
    fn compute_capacity_win_prob_half_halves_guaranteed() {
        // stake=600, ticket_price=10, 3 hops, win_prob=0.5
        // expected   = 600 / (10 × 3) = 20
        // face_value = 30 / 0.5 = 60 → min_guaranteed = 600 / 60 = 10
        let cap =
            compute_capacity(HoprBalance::new_base(600), HoprBalance::new_base(10), 0.5).unwrap();
        assert_eq!(cap.expected_messages, 20);
        assert_eq!(cap.min_guaranteed_messages, 10);
    }

    #[test]
    fn compute_capacity_win_prob_small_floors_guaranteed_to_zero() {
        // stake=40, ticket_price=10, 3 hops, win_prob=0.5
        // face_value = 30 / 0.5 = 60 > stake → min_guaranteed = 0; expected = 40 / 30 = 1
        let cap =
            compute_capacity(HoprBalance::new_base(40), HoprBalance::new_base(10), 0.5).unwrap();
        assert_eq!(cap.expected_messages, 1);
        assert_eq!(cap.min_guaranteed_messages, 0);
    }

    #[test]
    fn compute_capacity_rejects_invalid_win_prob() {
        let stake = HoprBalance::new_base(100);
        let price = HoprBalance::new_base(10);
        assert!(compute_capacity(stake, price, 0.0).is_err());
        assert!(compute_capacity(stake, price, 1.1).is_err());
        assert!(compute_capacity(stake, price, f64::NAN).is_err());
        assert!(compute_capacity(stake, price, f64::INFINITY).is_err());
    }

    #[test]
    fn incentive_configuration_default_allowlist_is_none() {
        assert!(
            IncentiveConfiguration::default()
                .channel_allowlist
                .is_none()
        );
    }

    #[test]
    fn eligibility_config_uses_channel_allowlist() {
        use std::collections::HashSet;
        let addr = Address::default();
        let allowlist = HashSet::from([addr]);
        let sizing = IncentiveConfiguration {
            channel_allowlist: Some(allowlist.clone()),
            ..Default::default()
        };
        let eligibility = EligibilityConfig {
            allowlist: sizing.channel_allowlist.clone(),
            ..Default::default()
        };
        assert_eq!(eligibility.allowlist, Some(allowlist));
    }

    /// Every default is taken from upstream rather than restated, so this asserts the wiring
    /// rather than a handful of literals: a change to what PIX charges has to arrive here, and a
    /// hand-copied constant that stopped tracking it would show up as a failure.
    ///
    /// Pool-agnostic half only — the pool half is asserted per pool below, since the two pools
    /// share no fields.
    #[cfg(feature = "pix")]
    #[test]
    fn pix_entry_strategy_defaults_track_the_upstream_ones() {
        let upstream = hopr_strategy::pix::strategy::PixStrategyConfig::default();
        let cfg = PixEntryStrategy::default();

        assert_eq!(cfg.price_per_byte, upstream.price_per_byte);
        assert_eq!(cfg.max_ssa_allocation, upstream.max_ssa_allocation);
        assert_eq!(cfg.deposit_buffer_period, upstream.deposit_buffer_period);
    }

    /// `max_deposit_tracking_time` is the one field both pools carry, because the `DepositPool`
    /// contract forces it — and both default it to the same 60 s.
    ///
    /// Deliberately a copied literal rather than a read from upstream, which is the opposite of
    /// what the two per-pool tests below do, and narrower than they are. Those already assert the
    /// wiring for the selected pool; reading upstream here would only repeat them. What the
    /// literal pins instead is *cross-pool agreement*: this test is `cfg(feature = "pix")`, so
    /// between the two feature stages CI runs it once per pool against the same number. Should the
    /// pools ever diverge on the field the contract forces both to carry, one stage fails.
    ///
    /// So a change upstream surfaces here as a failure to update this constant, not as a tracking
    /// error. That is the intended reading: the number is shipped behaviour, asserted twice.
    #[cfg(feature = "pix")]
    #[test]
    fn pix_entry_pool_tracking_time_agrees_across_pools() {
        assert_eq!(
            PixEntryPool::default().max_deposit_tracking_time,
            std::time::Duration::from_secs(60),
            "both pools must default this to the same 60s; if upstream moved it, move it here \
             too — and check the other pool moved with it"
        );
    }

    /// secp256k1 carries a retry budget the Baby JubJub pool does not, which is why the pool half
    /// is a separate type per pool rather than one union.
    #[cfg(all(feature = "pix-test", not(feature = "pix-curvy")))]
    #[test]
    fn pix_entry_pool_defaults_track_the_secp_pool() {
        let upstream = hopr_strategy::pix::pools::plain::PoolConfig::default();
        let cfg = PixEntryPool::default();
        assert_eq!(
            cfg.max_deposit_tracking_time,
            upstream.max_deposit_tracking_time
        );
        assert_eq!(cfg.max_deposit_retries, upstream.max_deposit_retries);
        assert_eq!(cfg.min_safe_hopr_reserve, upstream.min_safe_hopr_reserve);

        // ...and an override reaches upstream rather than being dropped on the way.
        let overridden = PixEntryPool {
            max_deposit_tracking_time: Duration::from_secs(30),
            max_deposit_retries: 7,
            min_safe_hopr_reserve: "200 wxHOPR".parse().unwrap(),
        }
        .to_upstream(PixPoolId::ORIGINAL);
        assert_eq!(
            overridden.max_deposit_tracking_time,
            Duration::from_secs(30)
        );
        assert_eq!(overridden.max_deposit_retries, 7);
        assert_eq!(
            overridden.min_safe_hopr_reserve,
            "200 wxHOPR".parse().unwrap()
        );
    }

    /// Upstream defaults this floor to zero on the grounds that the Safe's wxHOPR *is* the deposit
    /// float. On an edge node it is also the channel budget, so the default being carried through
    /// rather than quietly raised is the thing to know: an operator who wants channels protected
    /// has to say so.
    #[cfg(all(feature = "pix-test", not(feature = "pix-curvy")))]
    #[test]
    fn pix_entry_pool_does_not_reserve_safe_hopr_by_default() {
        assert!(
            PixEntryPool::default().min_safe_hopr_reserve.is_zero(),
            "the default must stay upstream's zero; raising it here would silently refuse deposits \
             on a node whose Safe is funded for exactly the float it was given"
        );
    }

    /// Unset knobs leave the pool at its defaults, whichever pool the build selected.
    #[cfg(feature = "pix")]
    #[test]
    fn pix_entry_pool_from_unset_knobs_is_the_default() {
        assert_eq!(
            PixEntryPool::from_knobs(PixEntryPoolKnobs::default()),
            PixEntryPool::default()
        );
    }

    /// The secp256k1 pool takes every knob.
    #[cfg(all(feature = "pix-test", not(feature = "pix-curvy")))]
    #[test]
    fn pix_test_pool_from_knobs_takes_every_knob() {
        let pool = PixEntryPool::from_knobs(PixEntryPoolKnobs {
            max_deposit_tracking_time: Some(Duration::from_secs(30)),
            max_deposit_retries: Some(7),
            min_safe_hopr_reserve: Some("200 wxHOPR".parse().unwrap()),
        });
        assert_eq!(
            pool,
            PixEntryPool {
                max_deposit_tracking_time: Duration::from_secs(30),
                max_deposit_retries: 7,
                min_safe_hopr_reserve: "200 wxHOPR".parse().unwrap(),
            }
        );
    }

    /// The Curvy pool takes the tracking time and ignores the two `pix-test`-only knobs.
    #[cfg(all(feature = "pix-curvy", not(feature = "pix-test")))]
    #[test]
    fn pix_curvy_pool_from_knobs_ignores_the_pix_test_knobs() {
        let pool = PixEntryPool::from_knobs(PixEntryPoolKnobs {
            max_deposit_tracking_time: Some(Duration::from_secs(30)),
            max_deposit_retries: Some(7),
            min_safe_hopr_reserve: Some("200 wxHOPR".parse().unwrap()),
        });
        assert_eq!(
            pool,
            PixEntryPool {
                max_deposit_tracking_time: Duration::from_secs(30),
                ..Default::default()
            }
        );
    }

    /// The Baby JubJub pool carries every upstream field but the node's own two (`blokli_url`,
    /// `state_path`), so given upstream's Blokli URL and no state dir the defaults must round-trip
    /// exactly, except for `submission`. Upstream's `Relayer` needs a URL it deliberately does not
    /// default, so a variant that carries its URL has no equivalent, and the default is `Operator`
    /// instead.
    #[cfg(all(feature = "pix-curvy", not(feature = "pix-test")))]
    #[test]
    fn pix_entry_pool_defaults_track_the_curvy_pool() {
        use hopr_strategy::pix::pools::curvy::{CurvySubmission, PoolConfig};

        let upstream = PoolConfig::default();
        assert_eq!(upstream.submission, CurvySubmission::Relayer);
        assert_eq!(upstream.relayer_url, None);

        assert_eq!(
            PixEntryPool::default().to_upstream(
                PixPoolId::ORIGINAL,
                &BlokliEndpoint::new(upstream.blokli_url.clone()),
                None
            ),
            PoolConfig {
                submission: CurvySubmission::Operator,
                ..upstream
            }
        );
        assert!(PixEntryPool::default().reclaim_channels);
        assert_eq!(PixEntryPool::default().activation_fee_multiplier, 1.0);
    }

    /// Two Curvy pools given one state directory must not share a file, and the original pool
    /// keeps the name it had.
    #[cfg(all(feature = "pix-curvy", not(feature = "pix-test")))]
    #[test]
    fn each_curvy_pool_keeps_its_state_in_a_file_of_its_own() {
        let blokli = BlokliEndpoint::new("http://localhost:8080/".parse().unwrap());
        let dir = std::path::Path::new("/var/lib/edge");
        let upstream = |pool: u8| {
            PixEntryPool::default().to_upstream(PixPoolId::new(pool), &blokli, Some(dir))
        };

        assert_eq!(
            upstream(0).state_path,
            Some(dir.join(PixEntryPool::STATE_FILE))
        );
        assert_eq!(
            upstream(7).state_path,
            Some(dir.join("curvy-pix-pool-7.redb"))
        );
        assert_eq!(
            upstream(7).pool_id,
            PixPoolId::new(7),
            "the upstream pool runs under the stanza's id"
        );
    }

    /// Each URL reaches upstream alongside the mode that needs it, and the mode that does not
    /// need one sends none.
    #[cfg(all(feature = "pix-curvy", not(feature = "pix-test")))]
    #[test]
    fn pix_curvy_modes_carry_their_urls_to_upstream() {
        use hopr_strategy::pix::pools::curvy::{CurvyNoteSource, CurvySubmission};

        let relayer: url::Url = "https://api.curvy.dev/".parse().unwrap();
        let indexer: url::Url = "https://indexer.curvy.dev/".parse().unwrap();
        let blokli: url::Url = "http://blokli.example:8080/".parse().unwrap();

        let upstream = PixEntryPool {
            submission: PixCurvySubmission::Relayer(relayer.clone()),
            note_source: PixCurvyNoteSource::CurvyIndexer(indexer.clone()),
            ..Default::default()
        }
        .to_upstream(
            PixPoolId::ORIGINAL,
            &BlokliEndpoint::new(blokli.clone()),
            None,
        );
        assert_eq!(upstream.submission, CurvySubmission::Relayer);
        assert_eq!(upstream.relayer_url, Some(relayer));
        assert_eq!(upstream.note_source, CurvyNoteSource::CurvyIndexer);
        assert_eq!(upstream.curvy_indexer_url, Some(indexer));

        let upstream = PixEntryPool {
            submission: PixCurvySubmission::Operator,
            note_source: PixCurvyNoteSource::Blokli,
            ..Default::default()
        }
        .to_upstream(PixPoolId::ORIGINAL, &BlokliEndpoint::new(blokli), None);
        assert_eq!(upstream.submission, CurvySubmission::Operator);
        assert_eq!(upstream.relayer_url, None);
        assert_eq!(upstream.note_source, CurvyNoteSource::Blokli);
        assert_eq!(upstream.curvy_indexer_url, None);
    }

    /// An override reaches upstream rather than being dropped on the way — one per kind of field
    /// the Entry has to set for a real deployment.
    #[cfg(all(feature = "pix-curvy", not(feature = "pix-test")))]
    #[test]
    fn pix_entry_pool_curvy_overrides_reach_upstream() {
        let blokli: url::Url = "http://blokli.example:8080/".parse().unwrap();
        let relayer: url::Url = "https://api.curvy.dev/".parse().unwrap();
        let upstream = PixEntryPool {
            max_deposit_tracking_time: Duration::from_secs(300),
            max_funding_time: Duration::from_secs(600),
            token: Some(2),
            submission: PixCurvySubmission::Relayer(relayer.clone()),
            ..Default::default()
        }
        .to_upstream(
            PixPoolId::ORIGINAL,
            &BlokliEndpoint::new(blokli.clone()),
            Some(std::path::Path::new("/var/lib/node")),
        );

        assert_eq!(upstream.blokli_url, blokli);
        assert_eq!(upstream.max_deposit_tracking_time, Duration::from_secs(300));
        assert_eq!(upstream.max_funding_time, Duration::from_secs(600));
        assert_eq!(upstream.token, Some(2));
        assert_eq!(
            upstream.state_path.as_deref(),
            Some(std::path::Path::new("/var/lib/node/curvy-pix.redb"))
        );
        assert_eq!(
            upstream.submission,
            hopr_strategy::pix::pools::curvy::CurvySubmission::Relayer
        );
        assert_eq!(upstream.relayer_url, Some(relayer));
    }

    /// The node's Blokli DNS override reaches the pool's own Blokli clients (CORE-1450).
    #[cfg(all(feature = "pix-curvy", not(feature = "pix-test")))]
    #[test]
    fn pix_entry_pool_carries_the_blokli_dns_override() {
        let blokli: url::Url = "https://blokli.example/".parse().unwrap();
        let ip = std::net::IpAddr::from([10, 1, 2, 1]);

        let pinned_port = BlokliEndpoint::new(blokli.clone())
            .with_dns_override(BlokliDnsOverride::new(ip, Some(3002)));
        let upstream = PixEntryPool::default().to_upstream(PixPoolId::ORIGINAL, &pinned_port, None);
        assert_eq!(
            upstream.blokli_dns_override,
            Some(std::net::SocketAddr::new(ip, 3002))
        );

        let url_port =
            BlokliEndpoint::new(blokli.clone()).with_dns_override(BlokliDnsOverride::new(ip, None));
        let upstream = PixEntryPool::default().to_upstream(PixPoolId::ORIGINAL, &url_port, None);
        assert_eq!(
            upstream.blokli_dns_override,
            Some(std::net::SocketAddr::new(ip, 0))
        );

        let upstream = PixEntryPool::default().to_upstream(
            PixPoolId::ORIGINAL,
            &BlokliEndpoint::new(blokli),
            None,
        );
        assert_eq!(upstream.blokli_dns_override, None);
    }

    /// The debounce windows are the ones to watch: a bare `serde(default)` on them upstream once
    /// produced `Duration::default()` — 0 ns — rather than the 500 ms the type documents, which
    /// disables batching silently.
    #[cfg(feature = "pix")]
    #[test]
    fn pix_entry_strategy_overrides_reach_upstream() {
        let strategy = PixEntryStrategy {
            price_per_byte: "0.0001 wxHOPR".parse().unwrap(),
            max_ssa_allocation: "10 wxHOPR".parse().unwrap(),
            max_spend_per_window: "50 wxHOPR".parse().unwrap(),
            spend_window: Duration::from_secs(900),
            deposit_buffer_period: Duration::from_millis(250),
        }
        .to_upstream(&test_password());

        assert_eq!(strategy.price_per_byte, "0.0001 wxHOPR".parse().unwrap());
        assert_eq!(strategy.max_ssa_allocation, "10 wxHOPR".parse().unwrap());
        assert_eq!(strategy.max_spend_per_window, "50 wxHOPR".parse().unwrap());
        assert_eq!(strategy.spend_window, Duration::from_secs(900));
        assert_eq!(strategy.deposit_buffer_period, Duration::from_millis(250));
    }

    /// The aggregate budget is the one field here whose default is load-bearing in a way the others'
    /// are not: zero would disable the ceiling entirely, so a run-away event stream would be funded
    /// until the Safe is empty. Upstream's default is a figure, and it has to arrive intact.
    #[cfg(feature = "pix")]
    #[test]
    fn pix_entry_strategy_carries_a_non_zero_spend_budget_by_default() {
        let upstream = hopr_strategy::pix::strategy::PixStrategyConfig::default();
        let cfg = PixEntryStrategy::default();
        assert_eq!(cfg.max_spend_per_window, upstream.max_spend_per_window);
        assert_eq!(cfg.spend_window, upstream.spend_window);
        assert!(
            !cfg.max_spend_per_window.is_zero(),
            "zero disables the aggregate ceiling; the default must remain a real budget"
        );
        assert!(
            !cfg.spend_window.is_zero(),
            "a zero window would make every deposit its own budget"
        );
    }

    #[cfg(feature = "pix")]
    fn test_password() -> PixRecoveryPassword {
        "test password".to_owned().into()
    }

    /// The two halves are independent: overriding one must not disturb the other's defaults.
    #[cfg(feature = "pix")]
    #[test]
    fn pix_entry_halves_do_not_disturb_each_other() {
        let cfg = PixEntryConfig {
            pool_id: PixPoolId::ORIGINAL,
            strategy: PixEntryStrategy {
                price_per_byte: "0.0001 wxHOPR".parse().unwrap(),
                ..Default::default()
            },
            pool: PixEntryPool::default(),
            state_dir: None,
            state_password: test_password(),
        };
        assert_eq!(cfg.pool, PixEntryPool::default());
        assert_eq!(
            cfg.strategy.max_ssa_allocation,
            PixEntryStrategy::default().max_ssa_allocation
        );
    }

    /// Exit-side fields stay at upstream defaults; only the password the Curvy pool needs is carried.
    #[cfg(feature = "pix")]
    #[test]
    fn pix_entry_leaves_the_exit_side_alone() {
        let strategy = PixEntryStrategy::default().to_upstream(&test_password());
        assert!(strategy.pix_recovery_db_path.is_none());
        assert!(strategy.pix_recovery_password_env.is_none());
        assert_eq!(
            strategy
                .pix_recovery_password("test")
                .expect("the password is carried"),
            "test password"
        );
        assert!(!format!("{strategy:?}").contains("test password"));
        assert_eq!(
            strategy.withdrawal_buffer_period,
            hopr_strategy::pix::strategy::PixStrategyConfig::default().withdrawal_buffer_period
        );
    }

    /// The secp256k1 pool is the only one with Exit-side fields to leave out; the Baby JubJub one
    /// has none, so there is no equivalent for it.
    #[cfg(all(feature = "pix-test", not(feature = "pix-curvy")))]
    #[test]
    fn pix_entry_pool_leaves_the_sweep_alone() {
        let pool = PixEntryPool::default().to_upstream(PixPoolId::ORIGINAL);
        let upstream = hopr_strategy::pix::pools::plain::PoolConfig::default();
        assert_eq!(pool.gas_xdai_per_sweep, upstream.gas_xdai_per_sweep);
        assert_eq!(pool.max_sweep_retries, upstream.max_sweep_retries);
        assert_eq!(pool.min_node_xdai_reserve, upstream.min_node_xdai_reserve);
        // The pool's own EOA connectors, which only the sweep opens -- so the placeholder `blokli_url` staying one is correct, not an oversight.
        assert_eq!(pool.blokli_url, upstream.blokli_url);
        assert_eq!(pool.tx_timeout_multiplier, upstream.tx_timeout_multiplier);
    }

    /// The quota is derived from the installed generator's three dimensions and this build's spec,
    /// so it is the same value the node will check the Session's announcement against.
    #[cfg(feature = "pix")]
    #[test]
    fn pix_ssa_quota_reads_the_nodes_own_dimensions() {
        use hopr_lib::exports::transport::{HoprPixSpec, PixSpec};

        let mut cfg = hopr_lib::config::HoprLibConfig::default();
        cfg.protocol.pix.num_ssa_parts = 64;
        cfg.protocol.pix.ssa_part_size = 16;
        cfg.protocol.pix.additional_shares = Some(4);

        let params = pix_ssa_quota(&cfg).unwrap();
        assert_eq!(params.polys_per_ssa(), 64);
        assert_eq!(params.shares_per_poly(), 16);
        assert_eq!(params.surplus_shares(), 4);
        // The build's spec, not configurable -- anything else would emit shares the Exit can't read.
        assert_eq!(params.suite(), HoprPixSpec::PIX_SUITE);
        assert_eq!(params.suite(), hopr_lib::LOCAL_PIX_SUITE);
    }

    /// `additional_shares` is `Option` only because serde cannot default to a function of a
    /// sibling, so the unset case has to go through `surplus_shares()`. Reading the field directly
    /// would announce zero surplus — no loss tolerance at all, and a quota the Exit computes
    /// differently.
    #[cfg(feature = "pix")]
    #[test]
    fn pix_ssa_quota_derives_an_unset_surplus_rather_than_zeroing_it() {
        let mut cfg = hopr_lib::config::HoprLibConfig::default();
        cfg.protocol.pix.additional_shares = None;

        let params = pix_ssa_quota(&cfg).unwrap();
        assert!(
            params.surplus_shares() > 0,
            "an unset surplus must be derived from ssa_part_size, not read as zero"
        );
        assert_eq!(
            u64::from(params.surplus_shares()),
            cfg.protocol.pix.surplus_shares() as u64,
            "the derived surplus must be the one the generator will use"
        );
    }

    /// A configuration the node would refuse at startup has to be refused here too. Rejecting it
    /// rather than narrowing it is the point: `ssa_part_size` below the validator's minimum of 2
    /// still fits a `u8`, so a cast would produce a dimension that looks valid and is not.
    #[cfg(feature = "pix")]
    #[test]
    fn pix_ssa_quota_rejects_a_config_the_node_would_reject() {
        let mut cfg = hopr_lib::config::HoprLibConfig::default();
        cfg.protocol.pix.ssa_part_size = 1;
        assert!(pix_ssa_quota(&cfg).is_err());

        // Above u8::MAX and the validator's max: must error, not truncate to a plausible 44.
        let mut cfg = hopr_lib::config::HoprLibConfig::default();
        cfg.protocol.pix.ssa_part_size = 300;
        assert!(pix_ssa_quota(&cfg).is_err());
    }

    #[cfg(feature = "pix-curvy")]
    #[test]
    fn a_pool_refills_before_it_is_short_of_a_deposit_and_the_relayers_fee() {
        let floor = |min_available: u64, deposit: u64| {
            let policy = PixFundingPolicy {
                min_available: HoprBalance::new_base(min_available),
                top_up: HoprBalance::new_base(35),
                fund_at_startup: true,
            };
            refill_before_short(policy, HoprBalance::new_base(deposit)).min_available
        };
        assert_eq!(floor(6, 6), HoprBalance::new_base(12));
        assert_eq!(floor(15, 6), HoprBalance::new_base(15));
        assert_eq!(
            floor(2, 18),
            HoprBalance::new_base(2),
            "a floor at or above the top-up is invalid"
        );
    }

    /// The surplus is inside the quota, because a cycle emits it whether or not a share is lost.
    /// Leaving it out is what let an Entry take a fifth of the Exit → Entry traffic unbilled.
    #[cfg(feature = "pix")]
    #[test]
    fn quota_per_ssa_prices_the_surplus() {
        let payload = hopr_lib::exports::transport::session::PIX_QUOTA_BYTES_PER_SHARE;

        let bare =
            hopr_lib::PixParams::try_new_for::<hopr_lib::exports::transport::HoprPixSpec>(8, 4, 0)
                .unwrap();
        let insured =
            hopr_lib::PixParams::try_new_for::<hopr_lib::exports::transport::HoprPixSpec>(8, 4, 2)
                .unwrap();

        assert_eq!(quota_per_ssa(&bare), 8 * 4 * payload);
        assert_eq!(quota_per_ssa(&insured), 8 * (4 + 2) * payload);
        assert!(
            quota_per_ssa(&insured) > quota_per_ssa(&bare),
            "a surplus the Exit delivers must be a surplus the Entry pays for"
        );
    }
}
