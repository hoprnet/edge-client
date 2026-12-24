//! The PIX example from the README, compiled and run.
//!
//! An integration test rather than a doctest, for two reasons. The README is not included as crate
//! documentation, so nothing would compile the snippet otherwise — and a documented example is the
//! first thing to rot. And a `tests/` binary is an *external* consumer of `edgli`, so this also
//! checks what only a consumer can hit: that the re-exports resolve, and that
//! `EdgeStrategyKind::Pix` is still constructible from outside despite the enum being
//! `#[non_exhaustive]`. That attribute restricts matching rather than construction, which is worth
//! pinning here, since the opposite would leave PIX documented and unusable.
#![cfg(feature = "pix")]

use edgli::hopr_lib::{HoprSessionClientConfig, SessionCapability};
use edgli::strategy::{EdgeStrategyKind, IncentiveConfiguration, default_strategy_cfg};
use edgli::{PixEntryConfig, PixEntryStrategy, pix_ssa_quota, quota_per_ssa};

#[test]
fn readme_pix_snippet_compiles_and_runs() -> anyhow::Result<()> {
    // Pay: add the PIX strategy; only pricing is set here, pool defaults are fine.
    let mut strategies = default_strategy_cfg(&IncentiveConfiguration::default())?;
    strategies
        .strategies
        .push(EdgeStrategyKind::Pix(Box::new(PixEntryConfig {
            pool_id: Default::default(),
            strategy: PixEntryStrategy {
                price_per_byte: "0.0001 wxHOPR".parse()?,
                max_ssa_allocation: "10 wxHOPR".parse()?,
                ..Default::default()
            },
            pool: Default::default(),
            state_dir: None,
            state_password: "correct horse battery staple".to_owned().into(),
        })));
    // Appended after the defaults (ChannelLifecycle, AutoApproval), whatever their number.
    assert!(matches!(
        strategies.strategies.last(),
        Some(EdgeStrategyKind::Pix(_))
    ));

    // Ask: with_pix/pix_ssa_quota need a live node; both wrap the free function below.
    let cfg = edgli::hopr_lib::config::HoprLibConfig::default();
    let params = pix_ssa_quota(&cfg)?;
    assert!(
        quota_per_ssa(&params) > 0,
        "the shipped dimensions must price a non-empty quota"
    );

    // The base a caller hands to `with_pix`; every other field of it is passed through.
    let base = HoprSessionClientConfig::default();
    assert!(
        !base.capabilities.contains(SessionCapability::UsePIX),
        "PIX must stay opt-in: a default Session does not request it"
    );

    Ok(())
}
