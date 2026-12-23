//! Gasless xDAI refuel: sells a little Safe wxHOPR on CoW Protocol for native xDAI paid to the node EOA.
//!
//! The node never sends a transaction. The order is owned by the Safe, which vouches for it through
//! ERC-1271, and carries one pre-hook the solver executes and pays for: an owner-signed Safe
//! transaction that unwraps wxHOPR and approves CoW's vault relayer for the exact sell amount.
//! The xHOPR never leaves the Safe except into the settlement.
//!
//! [`refuel`] is one attempt and needs no running node, so it can fund a node that lacks the gas to
//! start. When to attempt, and how long to wait after a failed one, is the embedder's call, as only
//! it knows whether the orderbook is reachable; [`Error::is_permanent`] tells it when to stop.
//!
//! [`buy_wxhopr`] goes the other way: node xDAI into wxHOPR for the Safe, through an on-chain ETH-flow order relayed by Blokli.

mod api;
mod buy;
mod chain;
mod ethflow;
mod hooks;
mod order;
#[cfg(test)]
mod stub;
mod tx;

use std::fmt::{self, Display};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::net::IpAddr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hopr_lib::api::types::chain::errors::ChainTypesError;
use hopr_lib::api::types::chain::exports::alloy;
use hopr_lib::api::types::primitive::prelude::{Address, XDaiBalance};
use hopr_lib::builder::Keypair;
use reqwest::header::{self, HeaderMap, HeaderValue};
use thiserror::Error;
use tokio::time;
use url::Url;

use alloy::primitives::{Address as EvmAddress, U256, address, keccak256};
use alloy::signers::local::PrivateKeySigner;

use crate::blokli::ChainKeypair;
use crate::endpoint::BlokliEndpoint;
use crate::errors::EdgliError;

pub use buy::{
    BuyConfig, BuyOutcome, Pending, PlacedOrder, Placement, Preparation, Unsent, buy_wxhopr,
    place_wxhopr_order, prepare_wxhopr_order, reclaim,
};

/// xDAI a node should hold for gas: what a refuel buys and what a wxHOPR purchase leaves behind.
pub const DEFAULT_GAS_TARGET: &str = "0.01 xDai";

/// CoW's production orderbook for Gnosis Chain; staging is `https://barn.api.cow.fi/xdai/api/v1`.
pub const DEFAULT_API_URL: &str = "https://api.cow.fi/xdai/api/v1";

pub(crate) const CHAIN_ID: u64 = 100;
pub(crate) const SETTLEMENT: EvmAddress = address!("9008d19f58aabd9ed0d60971565aa8510560ab41");
pub(crate) const VAULT_RELAYER: EvmAddress = address!("c92e8bdf79f0507f65a392b0ab4667716bfe0110");
/// MultiSend 1.4.1 - the Safe delegatecalls it; every entry is a plain call.
pub(crate) const MULTISEND: EvmAddress = address!("38869bf66a61cf6bdb996a6ae40d5853fd43b526");
/// Unwraps wxHOPR it receives back into xHOPR for the sender; hard-wired to the two tokens below.
pub(crate) const HOPR_WRAPPER: EvmAddress = address!("097707143e01318734535676cfe2e5cf8b656ae8");
pub(crate) const WXHOPR_TOKEN: EvmAddress = address!("d4fdec44db9d44b8f2b6d529620f9c0c7066a2c1");
pub(crate) const XHOPR_TOKEN: EvmAddress = address!("d057604a14982fe8d88c5fc25aac3267ea142a08");
/// CoW's sentinel for buying the native token.
pub(crate) const BUY_NATIVE: EvmAddress = address!("eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee");
/// The hook measured about 290k gas, most of it the unwrap's ERC777 receive hook; the rest is margin.
pub(crate) const HOOK_SAFE_GAS: u64 = 350_000;

/// Indexing lag past validTo before an unobserved order counts as expired.
const EXPIRY_GRACE: Duration = Duration::from_secs(120);

/// What one [`refuel`] attempt trades, and where.
#[derive(Clone, Debug, PartialEq)]
pub struct RefuelConfig {
    /// The CoW orderbook to trade on.
    pub api_url: Url,
    /// Names the embedder in every order's appData. An attempt resumes the open order carrying
    /// it, so it has to stay the same from one attempt to the next and differ between embedders.
    pub app_code: String,
    /// Node xDAI below which the node counts as out of gas; an attempt that finds it at or above
    /// does nothing. The default leaves headroom over the [`hopr_lib::MIN_NATIVE_BALANCE`] a
    /// node needs to start.
    pub empty_below: XDaiBalance,
    /// xDAI bought per refuel. A fill has to lift the node over `empty_below`, or the next
    /// attempt is due at once.
    pub target: XDaiBalance,
    /// Sell-side buffer in basis points; unused buffer comes back as xDAI surplus.
    pub slippage_bps: u32,
    /// Tripwire against a corrupt quote: the most wxHOPR sold per xDAI bought. The default is
    /// ~70x the price when written.
    pub max_wxhopr_per_xdai: u64,
    /// validFor of the order; a stale order expires on its own, nothing cancels it.
    pub order_validity: Duration,
    /// Bound on one orderbook request, as a blocked route may drop it silently.
    pub request_timeout: Duration,
    /// Gap between two looks at a placed order.
    pub poll_interval: Duration,
    /// Where the orderbook calls leave the host; `None` follows the routing table and system resolver.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub egress: Option<RefuelEgress>,
}

/// The interface the orderbook calls leave through, and how they resolve the orderbook host.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RefuelEgress {
    /// Through this interface, e.g. `en0`, resolving with the system resolver.
    Interface(String),
    /// Through `interface`, resolving through `nameservers` over `interface` as well, e.g. a VPN tunnel
    /// and its DNS servers where the system resolver would ask them outside the tunnel; at least one.
    InterfaceWithDns {
        interface: String,
        nameservers: Vec<IpAddr>,
    },
}

impl RefuelConfig {
    /// The defaults for everything but `app_code`, which is the embedder's to choose.
    pub fn new(app_code: impl Into<String>) -> Self {
        Self {
            api_url: DEFAULT_API_URL
                .parse()
                .expect("valid default orderbook url"),
            app_code: app_code.into(),
            empty_below: "0.0015 xDai".parse().expect("valid default empty line"),
            target: DEFAULT_GAS_TARGET
                .parse()
                .expect("valid default refuel target"),
            slippage_bps: 200,
            max_wxhopr_per_xdai: 5_000,
            order_validity: Duration::from_secs(30 * 60),
            request_timeout: Duration::from_secs(20),
            poll_interval: Duration::from_secs(30),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            egress: None,
        }
    }
}

#[derive(Debug)]
pub enum Outcome {
    Filled {
        uid: String,
    },
    /// Nothing to do: gas is no longer empty, or an order of ours filled so recently that Blokli may not show it yet.
    AlreadyRefueled,
}

impl Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Outcome::Filled { uid } => write!(f, "Filled({uid})"),
            Outcome::AlreadyRefueled => write!(f, "AlreadyRefueled"),
        }
    }
}

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum Error {
    #[error("cow api unreachable: {0}")]
    CowUnreachable(#[source] reqwest::Error),
    /// The orderbook answered that it cannot serve: 5xx, 403 or 429.
    #[error("cow api unavailable: {status}: {body}")]
    CowUnavailable { status: u16, body: String },
    #[error("cow api {status} {error_type}: {description}")]
    Api {
        status: u16,
        error_type: String,
        description: String,
    },
    #[error("cow api {status} answer not understood: {source}")]
    InvalidResponse {
        status: u16,
        #[source]
        source: serde_json::Error,
    },
    /// The [`RefuelEgress`] could not be set up, e.g. no nameservers or an unknown interface.
    #[error("refuel egress: {0}")]
    Egress(#[source] Box<EdgliError>),
    #[error("blokli error: {0}")]
    Blokli(#[source] Box<EdgliError>),
    #[error("blokli answer not understood: {what} {value:?}")]
    BlokliAnswer { what: &'static str, value: String },
    #[error("refuel only supports gnosis chain, blokli reports chain id {0}")]
    UnsupportedChain(u64),
    #[error("token deployment unknown to the wrapper: token {token}, xhopr {xhopr}")]
    UnexpectedTokens {
        token: EvmAddress,
        xhopr: EvmAddress,
    },
    #[error("safe wxHOPR too low: need {needed} wei, have {available} wei")]
    InsufficientWxhopr { needed: U256, available: U256 },
    #[error("quote implies an implausible sell amount of {0} wei")]
    SellTooLarge(U256),
    #[error("order uid mismatch: local {local}, server {server}")]
    UidMismatch { local: String, server: String },
    #[error("node key {node} is not an owner of safe {safe}")]
    NotSafeOwner { safe: EvmAddress, node: EvmAddress },
    #[error("safe {safe} needs {threshold} signatures, the node key gives one")]
    SafeThreshold { safe: EvmAddress, threshold: u64 },
    /// The hook failed the simulation twice, most likely built from a Safe state Blokli has not caught up with.
    #[error("safe hook rejected by the orderbook simulation")]
    SafeHookRejected,
    #[error("order {0} expired unfilled")]
    Expired(String),
    #[error("order {0} was cancelled")]
    Cancelled(String),
    #[error("signing error: {0}")]
    Signing(#[source] alloy::signers::Error),
    #[error("transaction could not be signed: {0}")]
    TxSigning(#[source] ChainTypesError),
    /// Blokli relayed the transaction and reports it reverted, dropped or still unconfirmed.
    #[error("{what} transaction {hash} ended {status}")]
    TxFailed {
        what: &'static str,
        hash: String,
        status: String,
    },
    #[error("node xDAI of {native} wei leaves nothing to sell above {keep} wei and the gas")]
    NothingAboveKeep { native: U256, keep: U256 },
    /// `reclaimed` tells whether the xDAI is back on the node; if not, [`reclaim`] takes `order`.
    #[error("cow order selling {} wei of xDAI expired unfilled, reclaimed: {reclaimed}", order.sell)]
    Unfilled { order: PlacedOrder, reclaimed: bool },
    #[error("wrapper did not credit wxHOPR for {0} wei of xHOPR")]
    WrapNotCredited(U256),
}

impl Error {
    /// A transaction Blokli took may still land after it reports it failed or unconfirmed. A `Blokli` error from
    /// the send itself is not covered: the answer may be lost with the transaction taken. Other errors sent nothing.
    pub fn may_have_landed(&self) -> bool {
        matches!(self, Error::TxFailed { .. })
    }

    /// Errors a retry cannot fix: wrong deployment, a Safe the node key cannot act for alone, or our own encoding.
    pub fn is_permanent(&self) -> bool {
        match self {
            Error::UnsupportedChain(_)
            | Error::UnexpectedTokens { .. }
            | Error::UidMismatch { .. }
            | Error::NotSafeOwner { .. }
            | Error::SafeThreshold { .. } => true,
            Error::Api { error_type, .. } => matches!(
                error_type.as_str(),
                "TooMuchGas"
                    | "InvalidAppData"
                    | "AppDataHashMismatch"
                    | "NonZeroFee"
                    | "InvalidSignature"
                    | "InvalidEip1271Signature"
                    | "WrongOwner"
                    | "SameBuyAndSellToken"
                    | "ZeroAmount"
            ),
            _ => false,
        }
    }
}

fn evm(address: Address) -> EvmAddress {
    EvmAddress::from_slice(address.as_ref())
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn json_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(header::ACCEPT, HeaderValue::from_static("application/json"));
    headers
}

/// A few quick retries, so that one blip does not fail the whole attempt.
fn backoff() -> backon::ExponentialBuilder {
    backon::ExponentialBuilder::new()
        .with_min_delay(Duration::from_secs(1))
        .with_max_delay(Duration::from_secs(10))
        .with_factor(2.0)
        .with_jitter()
}

/// One refuel attempt: places the order, or resumes the open one, and waits for it to fill or expire.
///
/// `chain_key` is the node's key: it owns `safe`, signs for it, and its address receives the xDAI.
/// Dropping the future abandons the wait only; a placed order still fills or expires on its own.
///
/// ```no_run
/// # async fn example() -> anyhow::Result<()> {
/// use edgli::cowswap::{self, Outcome, RefuelConfig};
/// use edgli::hopr_lib::api::types::primitive::prelude::Address;
/// use edgli::hopr_lib::builder::Keypair;
/// use edgli::{BlokliEndpoint, ChainKeypair};
///
/// let endpoint = BlokliEndpoint::new("https://blokli.example.com".parse()?);
/// let chain_key = ChainKeypair::random();
/// let safe = Address::default();
/// // Names your application in the order; an attempt resumes the open order carrying it.
/// let cfg = RefuelConfig::new("my-app");
/// match cowswap::refuel(&endpoint, &chain_key, safe, &cfg).await {
///     Ok(Outcome::Filled { uid }) => println!("node xDAI topped up by order {uid}"),
///     Ok(Outcome::AlreadyRefueled) => {}
///     Err(error) if error.is_permanent() => { /* stop until the next restart */ }
///     Err(_) => { /* try again after a cooldown */ }
/// }
/// # Ok(())
/// # }
/// ```
pub async fn refuel(
    blokli_endpoint: &BlokliEndpoint,
    chain_key: &ChainKeypair,
    safe: Address,
    cfg: &RefuelConfig,
) -> Result<Outcome, Error> {
    let signer = PrivateKeySigner::from_slice(chain_key.secret().as_ref())
        .map_err(|e| Error::Signing(e.into()))?;
    let blokli = blokli_endpoint.build_client();
    let api = api::Client::new(cfg)?;
    let (safe, eoa) = (evm(safe), evm(chain_key.public().to_address()));

    let mut snapshot = chain::snapshot(&blokli, safe, eoa).await?;
    if snapshot.eoa_native >= cfg.empty_below {
        tracing::info!(native = %snapshot.eoa_native, "node xDAI is no longer empty - skipping refuel");
        return Ok(Outcome::AlreadyRefueled);
    }

    let history = api.account_orders(safe).await?;
    let now = unix_now();
    if let Some(filled) = api::recent_fill(&history, &cfg.app_code, now, EXPIRY_GRACE.as_secs()) {
        tracing::info!(uid = %filled.uid, "a refuel order just filled - waiting for blokli to show it");
        return Ok(Outcome::AlreadyRefueled);
    }
    if let Some(open) = api::live_order(&history, &cfg.app_code, now) {
        tracing::info!(uid = %open.uid, "resuming the open refuel order from a previous run");
        await_fill(&api, &open.uid, open.valid_to, cfg.poll_interval).await?;
        return Ok(Outcome::Filled {
            uid: open.uid.clone(),
        });
    }

    let target = order::wei(cfg.target);
    let placeholder = [hooks::placeholder(safe)];
    let quote = api
        .quote(
            safe,
            eoa,
            target,
            cfg.order_validity,
            &order::app_data_json(&cfg.app_code, &placeholder),
        )
        .await?;
    let sell = order::sell_amount(quote.sell_amount, quote.fee_amount, cfg.slippage_bps);
    if sell > target.saturating_mul(U256::from(cfg.max_wxhopr_per_xdai)) {
        return Err(Error::SellTooLarge(sell));
    }
    let valid_to = quote.valid_to;

    let mut safe_rebuilt = false;
    let uid = loop {
        // xHOPR an expired order left unwrapped in the Safe is sold first.
        let unwrap = sell.saturating_sub(snapshot.safe_xhopr);
        if snapshot.safe_wxhopr < unwrap {
            return Err(Error::InsufficientWxhopr {
                needed: unwrap,
                available: snapshot.safe_wxhopr,
            });
        }
        // An expired order's hook holds this same nonce: if it runs first this order expires too, and the next attempt re-reads the Safe.
        let pre = [hooks::safe_hook(
            &signer,
            safe,
            unwrap,
            sell,
            snapshot.safe_nonce,
        )?];
        let app_data = order::app_data_json(&cfg.app_code, &pre);
        let order = order::sell_order(eoa, sell, target, valid_to, keccak256(app_data.as_bytes()));
        let uid = order::order_uid(&order, safe);
        let signature = order::sign_order(&order, safe, &signer)?;
        match api.post_order(&order, safe, &signature, &app_data).await {
            Ok(server_uid) if server_uid.eq_ignore_ascii_case(&uid) => break uid,
            Ok(server_uid) => {
                return Err(Error::UidMismatch {
                    local: uid,
                    server: server_uid,
                });
            }
            Err(Error::Api { error_type, .. }) if error_type == "DuplicatedOrder" => break uid,
            // The safe hook left the Safe without the xHOPR or the allowance in simulation: re-read what it was built from.
            Err(Error::Api { error_type, .. })
                if matches!(
                    error_type.as_str(),
                    "InsufficientBalance" | "InsufficientAllowance"
                ) =>
            {
                if safe_rebuilt {
                    return Err(Error::SafeHookRejected);
                }
                safe_rebuilt = true;
                snapshot = chain::snapshot(&blokli, safe, eoa).await?;
                tracing::debug!(
                    safe_nonce = snapshot.safe_nonce,
                    "rebuilding the safe hook after a rejected simulation"
                );
            }
            Err(err) => return Err(err),
        }
    };
    tracing::info!(%uid, %sell, valid_to, "placed gasless cow order");
    await_fill(&api, &uid, valid_to, cfg.poll_interval).await?;
    Ok(Outcome::Filled { uid })
}

async fn await_fill(
    api: &api::Client,
    uid: &str,
    valid_to: u32,
    poll_interval: Duration,
) -> Result<(), Error> {
    let deadline = u64::from(valid_to) + EXPIRY_GRACE.as_secs();
    loop {
        time::sleep(poll_interval).await;
        match api.order_status(uid).await {
            Ok(api::OrderStatus::Fulfilled) => return Ok(()),
            Ok(api::OrderStatus::Expired) => return Err(Error::Expired(uid.to_string())),
            Ok(api::OrderStatus::Cancelled) => return Err(Error::Cancelled(uid.to_string())),
            Ok(_) => {}
            // Expected while the embedder's route to the orderbook is down; the order fills on-chain without us watching.
            Err(err) => tracing::warn!(?err, %uid, "refuel order poll failed"),
        }
        if unix_now() > deadline {
            return Err(Error::Expired(uid.to_string()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permanent_errors_are_classified() {
        assert!(Error::UnsupportedChain(1).is_permanent());
        assert!(
            Error::Api {
                status: 400,
                error_type: "InvalidAppData".into(),
                description: String::new(),
            }
            .is_permanent()
        );
        assert!(
            !Error::Api {
                status: 400,
                error_type: "InsufficientBalance".into(),
                description: String::new(),
            }
            .is_permanent()
        );
        assert!(!Error::SafeHookRejected.is_permanent());
        let (safe, node) = (EvmAddress::repeat_byte(1), EvmAddress::repeat_byte(2));
        assert!(Error::NotSafeOwner { safe, node }.is_permanent());
        let threshold = 2;
        assert!(Error::SafeThreshold { safe, threshold }.is_permanent());
        let unavailable = Error::CowUnavailable {
            status: 503,
            body: String::new(),
        };
        assert!(!unavailable.is_permanent());
        assert!(!Error::Expired("0x".into()).is_permanent());
        assert!(!Error::Cancelled("0x".into()).is_permanent());
    }

    const LOW: &str = "0.0001 xDai";
    const RICH: &str = "238.5 wxHOPR";
    const DUPLICATE: &str = r#"{"errorType":"DuplicatedOrder","description":"already there"}"#;

    /// What the stubbed Blokli and orderbook answer during one attempt.
    struct Book {
        native: &'static str,
        wxhopr: &'static str,
        /// `None` stands for the node key itself.
        safe_owners: Option<Vec<String>>,
        orders: String,
        quote_sell: &'static str,
        place: (u16, &'static str),
        status: &'static str,
    }

    impl Default for Book {
        fn default() -> Self {
            Self {
                native: LOW,
                wxhopr: RICH,
                safe_owners: None,
                orders: "[]".into(),
                quote_sell: "734454209529933046",
                place: (400, DUPLICATE),
                status: "fulfilled",
            }
        }
    }

    async fn attempt(book: Book) -> Result<Outcome, Error> {
        attempt_with(book, |_| {}).await
    }

    async fn attempt_with(
        book: Book,
        adjust: impl FnOnce(&mut RefuelConfig),
    ) -> Result<Outcome, Error> {
        let key = ChainKeypair::random();
        let node = evm(key.public().to_address()).to_string();
        let owners = book.safe_owners.clone().unwrap_or(vec![node]);
        let url = stub::serve(move |request| {
            match (request.method.as_str(), request.path.as_str()) {
                (_, "/graphql") if request.body.contains("safeBy") => {
                    (200, stub::safe_answer(&owners, Some("1")))
                }
                (_, "/graphql") => (
                    200,
                    stub::blokli_answer(&request.body, book.native, book.wxhopr),
                ),
                ("GET", path) if path.starts_with("/account/") => (200, book.orders.clone()),
                ("POST", "/quote") => (
                    200,
                    format!(
                        r#"{{"quote":{{"sellAmount":"{}","feeAmount":"5840216480253","validTo":{}}}}}"#,
                        book.quote_sell,
                        unix_now() + 1800
                    ),
                ),
                ("POST", "/orders") => (book.place.0, book.place.1.to_string()),
                _ => (
                    200,
                    format!(r#"{{"uid":"0x","status":"{}","validTo":1}}"#, book.status),
                ),
            }
        })
        .await;
        let mut cfg = RefuelConfig {
            api_url: url.clone(),
            poll_interval: Duration::ZERO,
            ..RefuelConfig::new("edgli")
        };
        adjust(&mut cfg);
        refuel(
            &BlokliEndpoint::new(url),
            &key,
            key.public().to_address(),
            &cfg,
        )
        .await
    }

    #[tokio::test]
    async fn a_node_with_gas_is_left_alone() {
        let outcome = attempt(Book {
            native: "0.0102 xDai",
            ..Default::default()
        })
        .await
        .unwrap();
        assert_eq!(outcome.to_string(), "AlreadyRefueled");
    }

    /// The account history holding one order of ours; placing fails, so an `Ok` proves nothing was placed.
    fn with_history(status: &str, valid_to: u64) -> Book {
        Book {
            orders: format!(
                r#"[{{"uid":"0xours","status":"{status}","validTo":{valid_to},"fullAppData":"{{\"appCode\":\"edgli\"}}"}}]"#
            ),
            place: (400, r#"{"errorType":"InvalidAppData"}"#),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn an_open_order_of_ours_is_resumed_however_little_validity_it_has_left() {
        for remaining in [1000, 5] {
            let outcome = attempt(with_history("open", unix_now() + remaining)).await;
            assert_eq!(outcome.unwrap().to_string(), "Filled(0xours)");
        }
    }

    // Blokli may still show the node empty right after the settlement.
    #[tokio::test]
    async fn a_fresh_fill_of_ours_is_not_repeated() {
        let outcome = attempt(with_history("fulfilled", unix_now() + 1000)).await;
        assert!(matches!(outcome, Ok(Outcome::AlreadyRefueled)));
    }

    #[tokio::test]
    async fn an_old_fill_of_ours_does_not_hold_back_the_next() {
        let book = Book {
            place: (400, DUPLICATE),
            ..with_history("fulfilled", 1)
        };
        assert!(matches!(attempt(book).await, Ok(Outcome::Filled { .. })));
    }

    #[tokio::test]
    async fn a_duplicated_order_counts_as_placed() {
        let outcome = attempt(Book::default()).await.unwrap();
        assert!(matches!(outcome, Outcome::Filled { uid } if uid.starts_with("0x")));
    }

    #[tokio::test]
    async fn an_order_that_expires_fails_the_attempt() {
        let book = Book {
            status: "expired",
            ..Default::default()
        };
        assert!(matches!(attempt(book).await, Err(Error::Expired(_))));
    }

    #[tokio::test]
    async fn a_cancelled_order_is_told_apart_from_an_expired_one() {
        let book = Book {
            status: "cancelled",
            ..Default::default()
        };
        assert!(matches!(attempt(book).await, Err(Error::Cancelled(_))));
    }

    #[tokio::test]
    async fn a_foreign_uid_from_the_orderbook_is_permanent() {
        let err = attempt(Book {
            place: (201, r#""0xdead""#),
            ..Default::default()
        })
        .await
        .unwrap_err();
        assert!(matches!(&err, Error::UidMismatch { server, .. } if server == "0xdead"));
        assert!(err.is_permanent());
    }

    #[tokio::test]
    async fn a_hook_rejected_twice_is_left_to_a_later_attempt() {
        let err = attempt(Book {
            place: (400, r#"{"errorType":"InsufficientAllowance"}"#),
            ..Default::default()
        })
        .await
        .unwrap_err();
        assert!(matches!(err, Error::SafeHookRejected));
        assert!(!err.is_permanent());
    }

    #[tokio::test]
    async fn a_safe_the_node_does_not_own_is_permanent() {
        let err = attempt(Book {
            safe_owners: Some(vec![EvmAddress::repeat_byte(7).to_string()]),
            ..Default::default()
        })
        .await
        .unwrap_err();
        assert!(matches!(err, Error::NotSafeOwner { .. }));
        assert!(err.is_permanent());
    }

    #[tokio::test]
    async fn another_orderbook_error_is_passed_on() {
        let err = attempt(Book {
            place: (400, r#"{"errorType":"InvalidAppData"}"#),
            ..Default::default()
        })
        .await
        .unwrap_err();
        assert!(err.is_permanent(), "{err}");
    }

    #[tokio::test]
    async fn a_safe_short_of_wxhopr_does_not_place() {
        let book = Book {
            wxhopr: "0.1 wxHOPR",
            ..Default::default()
        };
        assert!(matches!(
            attempt(book).await,
            Err(Error::InsufficientWxhopr { .. })
        ));
    }

    #[tokio::test]
    async fn an_implausible_quote_is_refused() {
        let book = Book {
            quote_sell: "60000000000000000000",
            ..Default::default()
        };
        assert!(matches!(attempt(book).await, Err(Error::SellTooLarge(_))));
    }

    #[tokio::test]
    async fn a_larger_target_raises_the_tripwire() {
        let book = Book {
            quote_sell: "73445420952993304600",
            ..Default::default()
        };
        let outcome = attempt_with(book, |cfg| cfg.target = "1 xDai".parse().unwrap()).await;
        assert!(matches!(outcome, Ok(Outcome::Filled { .. })));
    }

    #[tokio::test]
    async fn the_tripwire_is_the_embedders_to_set() {
        let outcome = attempt_with(Book::default(), |cfg| cfg.max_wxhopr_per_xdai = 50).await;
        assert!(matches!(outcome, Err(Error::SellTooLarge(_))));
    }

    #[tokio::test]
    async fn an_unobserved_order_expires_after_its_deadline() {
        let open =
            stub::serve(|_| (200, r#"{"uid":"0x","status":"open","validTo":1}"#.into())).await;
        let unreachable = stub::serve(|_| (404, String::new())).await;
        for url in [open, unreachable] {
            let api = api::Client::new(&RefuelConfig {
                api_url: url,
                request_timeout: Duration::from_secs(5),
                ..RefuelConfig::new("test")
            })
            .unwrap();
            assert!(matches!(
                await_fill(&api, "0xab", 0, Duration::ZERO).await,
                Err(Error::Expired(uid)) if uid == "0xab"
            ));
        }
    }

    // A fill that leaves the node empty would make the next attempt due at once.
    #[test]
    fn the_default_target_lifts_the_node_over_the_empty_line() {
        let cfg = RefuelConfig::new("edgli");
        assert!(cfg.target > cfg.empty_below);
        assert!(cfg.empty_below > *hopr_lib::MIN_NATIVE_BALANCE);
    }
}
