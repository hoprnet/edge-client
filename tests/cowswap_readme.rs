//! The refuel example from the README, compiled as an external consumer of `edgli`.
//!
//! The attempt is built and never polled, as it would need Blokli and CoW's orderbook. What this
//! pins is the surface an embedder builds its trigger on: that the module's types resolve from
//! outside, and that `Error` is still constructible there despite being `#[non_exhaustive]`, which
//! an embedder needs to test its own handling of a failed attempt.
#![cfg(feature = "cowswap")]

use std::time::{Duration, SystemTime};

use edgli::cowswap::{self, Error, Outcome, RefuelConfig, State};
use edgli::hopr_lib::api::types::primitive::prelude::Address;
use edgli::hopr_lib::builder::Keypair;
use edgli::{BlokliEndpoint, ChainKeypair};

const COOLDOWN: Duration = Duration::from_secs(30 * 60);

/// What an embedder keeps after an attempt, as the README describes it.
fn settle(res: Result<Outcome, Error>, now: SystemTime) -> State {
    match res {
        Ok(Outcome::Filled { .. } | Outcome::AlreadyRefueled) => State::Idle,
        Err(error) if error.is_permanent() => State::Disabled,
        Err(_) => State::CoolingDown(now),
    }
}

#[test]
fn readme_refuel_snippet_compiles_and_settles() -> anyhow::Result<()> {
    let endpoint = BlokliEndpoint::new("https://blokli.example.com".parse()?);
    let chain_key = ChainKeypair::random();
    let safe_address = Address::default();
    let cfg = RefuelConfig {
        app_code: "my-app".into(),
        ..Default::default()
    };
    drop(cowswap::refuel(&endpoint, &chain_key, safe_address, &cfg));

    let now = SystemTime::now();
    let filled = settle(Ok(Outcome::Filled { uid: "0x".into() }), now);
    assert!(matches!(filled, State::Idle));
    assert_eq!(filled.cooldown_remaining(COOLDOWN, now), None);

    let failed = settle(Err(Error::Expired("0x".into())), now);
    assert_eq!(failed.cooldown_remaining(COOLDOWN, now), Some(COOLDOWN));

    let wrong_chain = settle(Err(Error::UnsupportedChain(1)), now);
    assert!(matches!(wrong_chain, State::Disabled));

    Ok(())
}
