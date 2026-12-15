//! Buys wxHOPR with node xDAI: a CoW ETH-flow order, a wrap and a transfer to the Safe, each relayed by Blokli.

use std::time::Duration;

use hopr_chain_connector::blokli_client::BlokliClient;
use hopr_lib::api::types::chain::exports::alloy;
use hopr_lib::api::types::primitive::prelude::{Address, XDaiBalance};
use hopr_lib::builder::Keypair;
use tokio::time;

use alloy::primitives::{Address as EvmAddress, Bytes, U256};
use alloy::sol;
use alloy::sol_types::SolCall;

use super::ethflow::{self, ETH_FLOW, createOrderCall, invalidateOrderCall};
use super::hooks::transferCall;
use super::order::wei;
use super::tx::{self, Call};
use super::{
    DEFAULT_GAS_TARGET, EXPIRY_GRACE, Error, HOPR_WRAPPER, WXHOPR_TOKEN, XHOPR_TOKEN, chain, evm,
    unix_now,
};
use crate::blokli::ChainKeypair;
use crate::endpoint::BlokliEndpoint;

sol! {
    function transferAndCall(address to, uint256 value, bytes data) returns (bool);
}

// Limits over what Gnosis transactions of each kind used: ~56k, 160-180k and 46-67k; the transfer is an estimate.
const CREATE_ORDER_GAS: u64 = 120_000;
const WRAP_GAS: u64 = 300_000;
const FORWARD_GAS: u64 = 250_000;
const INVALIDATE_GAS: u64 = 150_000;

const CREDIT_READS: u32 = 5;
const CREDIT_READ_GAP: Duration = Duration::from_secs(2);

/// When one [`buy_wxhopr`] attempt swaps, and what it leaves behind.
#[derive(Clone, Debug, PartialEq)]
pub struct BuyConfig {
    /// Node xDAI at or above which an attempt swaps; below it does nothing.
    pub swap_above: XDaiBalance,
    /// xDAI left on the node afterwards; keep it equal to [`super::RefuelConfig::target`], as the default is.
    pub keep: XDaiBalance,
    /// How long the order may fill; an unfilled one has its xDAI reclaimed after that.
    pub order_validity: Duration,
    /// Gap between two looks at the node's xHOPR.
    pub poll_interval: Duration,
}

impl Default for BuyConfig {
    fn default() -> Self {
        Self {
            swap_above: "1 xDai".parse().expect("valid default swap line"),
            keep: DEFAULT_GAS_TARGET
                .parse()
                .expect("valid default gas target"),
            order_validity: Duration::from_secs(30 * 60),
            poll_interval: Duration::from_secs(30),
        }
    }
}

/// All of an order that [`reclaim`] needs to take its xDAI back; logged when the order is placed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlacedOrder {
    /// xDAI sold, in wei.
    pub sell: U256,
    pub valid_to: u32,
}

#[derive(Debug, PartialEq, Eq, strum::Display)]
pub enum BuyOutcome {
    /// wxHOPR wei bought: moved into the Safe, or left on the node without one.
    #[strum(to_string = "Filled({bought})")]
    Filled { bought: U256 },
    /// The node holds less xDAI than [`BuyConfig::swap_above`].
    NothingToSwap,
}

/// What [`place_wxhopr_order`] left to do; a [`Pending`] purchase is finished by [`Pending::settle`].
pub enum Placement {
    /// The node holds less xDAI than [`BuyConfig::swap_above`].
    NothingToSwap,
    /// xHOPR left over from an earlier attempt; nothing new was placed.
    Leftover(Pending),
    Placed(PlacedOrder, Pending),
}

/// A purchase whose xHOPR is still to be wrapped and moved.
#[must_use = "a placed order is only wrapped, or reclaimed on expiry, by settling it"]
pub struct Pending {
    blokli: BlokliClient,
    chain_key: ChainKeypair,
    safe: Option<Address>,
    poll_interval: Duration,
    /// The order to wait for and the node xDAI before it; none when the xHOPR is already there.
    order: Option<(PlacedOrder, U256)>,
}

impl Pending {
    /// Waits for the fill, wraps the xHOPR and moves the wxHOPR to the Safe; an order that expires has its xDAI
    /// reclaimed. Without a Safe the wxHOPR stays on the node, for the Safe deployment to take along.
    pub async fn settle(self) -> Result<BuyOutcome, Error> {
        let Self {
            blokli,
            chain_key,
            safe,
            poll_interval,
            order,
        } = self;
        let eoa = evm(chain_key.public().to_address());
        if let Some((order, native_before)) = order
            && !await_fill(&blokli, eoa, order.valid_to, poll_interval).await
        {
            return Err(give_up(&blokli, &chain_key, eoa, order, native_before).await);
        }

        let bought = wrap(&blokli, &chain_key, eoa).await?;
        let Some(safe) = safe.map(evm) else {
            tracing::info!(%bought, "bought wxHOPR, kept on the node until its safe exists");
            return Ok(BuyOutcome::Filled { bought });
        };
        let data = transferCall {
            to: safe,
            amount: bought,
        }
        .abi_encode();
        let call = Call {
            what: "wxHOPR transfer to the safe",
            to: WXHOPR_TOKEN,
            value: U256::ZERO,
            data,
            gas_limit: FORWARD_GAS,
        };
        tx::send(&blokli, &chain_key, call).await?;
        tracing::info!(%bought, %safe, "bought wxHOPR for the safe");
        Ok(BuyOutcome::Filled { bought })
    }
}

/// What [`prepare_wxhopr_order`] found to do.
pub enum Preparation {
    /// The node holds less xDAI than [`BuyConfig::swap_above`].
    NothingToSwap,
    /// xHOPR left over from an earlier attempt; nothing new is placed.
    Leftover(Pending),
    Order(Unsent),
}

/// An order that is decided but not on chain yet, so the caller can record it before [`Unsent::send`].
#[must_use = "an order is only placed by sending it"]
pub struct Unsent {
    pending: Pending,
    order: PlacedOrder,
    native_before: U256,
}

impl Unsent {
    /// What [`reclaim`] needs, known before the send: a send cut short may still put the order on chain.
    pub fn order(&self) -> PlacedOrder {
        self.order
    }

    /// Returns once the order transaction is confirmed, so the caller can act while it fills.
    pub async fn send(self) -> Result<Pending, Error> {
        let Self {
            mut pending,
            order,
            native_before,
        } = self;
        let eoa = evm(pending.chain_key.public().to_address());
        let call = Call {
            what: "cow order",
            to: ETH_FLOW,
            value: order.sell,
            data: createOrderCall {
                order: ethflow::order(eoa, order.sell, order.valid_to),
            }
            .abi_encode(),
            gas_limit: CREATE_ORDER_GAS,
        };
        let hash = tx::send(&pending.blokli, &pending.chain_key, call).await?;
        tracing::info!(%hash, ?order, "placed cow eth-flow order");
        pending.order = Some((order, native_before));
        Ok(pending)
    }
}

/// First step of a purchase: decides what to sell of the node's xDAI above `cfg.keep`, and sends nothing.
pub async fn prepare_wxhopr_order(
    blokli_endpoint: &BlokliEndpoint,
    chain_key: &ChainKeypair,
    safe: Option<Address>,
    cfg: &BuyConfig,
) -> Result<Preparation, Error> {
    let blokli = blokli_endpoint.build_client();
    let eoa = evm(chain_key.public().to_address());
    let wallet = chain::wallet(&blokli, eoa).await?;
    let pending = Pending {
        blokli,
        chain_key: chain_key.clone(),
        safe,
        poll_interval: cfg.poll_interval,
        order: None,
    };
    if !wallet.xhopr.is_zero() {
        tracing::info!(xhopr = %wallet.xhopr, "wrapping the xHOPR an earlier purchase left on the node");
        return Ok(Preparation::Leftover(pending));
    }
    if wallet.native < wei(cfg.swap_above) {
        tracing::debug!(native = %wallet.native, "node xDAI is below the swap line - nothing to buy");
        return Ok(Preparation::NothingToSwap);
    }
    let keep = wei(cfg.keep);
    let sell = sell_amount(wallet.native, keep, wallet.max_fee_per_gas).ok_or(
        Error::NothingAboveKeep {
            native: wallet.native,
            keep,
        },
    )?;
    let valid_to = u32::try_from(unix_now() + cfg.order_validity.as_secs()).unwrap_or(u32::MAX);
    Ok(Preparation::Order(Unsent {
        pending,
        order: PlacedOrder { sell, valid_to },
        native_before: wallet.native,
    }))
}

/// [`prepare_wxhopr_order`] and [`Unsent::send`] in one call, for a caller that keeps no record of the order.
pub async fn place_wxhopr_order(
    blokli_endpoint: &BlokliEndpoint,
    chain_key: &ChainKeypair,
    safe: Option<Address>,
    cfg: &BuyConfig,
) -> Result<Placement, Error> {
    match prepare_wxhopr_order(blokli_endpoint, chain_key, safe, cfg).await? {
        Preparation::NothingToSwap => Ok(Placement::NothingToSwap),
        Preparation::Leftover(pending) => Ok(Placement::Leftover(pending)),
        Preparation::Order(unsent) => {
            let order = unsent.order();
            Ok(Placement::Placed(order, unsent.send().await?))
        }
    }
}

/// One purchase attempt, both steps in one call: [`place_wxhopr_order`], then [`Pending::settle`].
pub async fn buy_wxhopr(
    blokli_endpoint: &BlokliEndpoint,
    chain_key: &ChainKeypair,
    safe: Option<Address>,
    cfg: &BuyConfig,
) -> Result<BuyOutcome, Error> {
    match place_wxhopr_order(blokli_endpoint, chain_key, safe, cfg).await? {
        Placement::NothingToSwap => Ok(BuyOutcome::NothingToSwap),
        Placement::Leftover(pending) | Placement::Placed(_, pending) => pending.settle().await,
    }
}

/// Takes back the xDAI of an unfilled order, for an attempt interrupted before [`Pending::settle`] could do so itself.
pub async fn reclaim(
    blokli_endpoint: &BlokliEndpoint,
    chain_key: &ChainKeypair,
    order: &PlacedOrder,
) -> Result<(), Error> {
    invalidate(&blokli_endpoint.build_client(), chain_key, order).await
}

/// Everything above `keep`, less the gas of the three transactions so that the node ends at `keep`.
fn sell_amount(native: U256, keep: U256, max_fee_per_gas: u128) -> Option<U256> {
    let gas = U256::from(CREATE_ORDER_GAS + WRAP_GAS + FORWARD_GAS) * U256::from(max_fee_per_gas);
    native
        .checked_sub(keep)?
        .checked_sub(gas)
        .filter(|sell| !sell.is_zero())
}

/// Blokli cannot read the order, so a fill shows as xHOPR arriving on the node, which held none when it placed.
async fn await_fill(
    client: &BlokliClient,
    eoa: EvmAddress,
    valid_to: u32,
    poll_interval: Duration,
) -> bool {
    let deadline = u64::from(valid_to) + EXPIRY_GRACE.as_secs();
    loop {
        time::sleep(poll_interval).await;
        match chain::wallet(client, eoa).await {
            Ok(wallet) if !wallet.xhopr.is_zero() => return true,
            Ok(_) => {}
            Err(err) => tracing::warn!(?err, "xHOPR balance poll failed"),
        }
        // The contract refuses fills past validTo, so the look above was final.
        if unix_now() > deadline {
            return false;
        }
    }
}

/// The order expired unfilled: takes the xDAI back unless CoW's refunder got there first.
async fn give_up(
    client: &BlokliClient,
    key: &ChainKeypair,
    eoa: EvmAddress,
    order: PlacedOrder,
    native_before: U256,
) -> Error {
    let refunded = match chain::wallet(client, eoa).await {
        // A refund puts the node back within gas of where it started; half the sale tells that from no refund.
        Ok(wallet) => wallet.native.saturating_add(order.sell / U256::from(2)) >= native_before,
        Err(err) => {
            // Unknown is treated as not refunded: reclaiming a refunded order only fails.
            tracing::warn!(
                ?err,
                ?order,
                "could not check an expired cow order for a refund"
            );
            false
        }
    };
    let reclaimed = refunded
        || invalidate(client, key, &order)
            .await
            .inspect_err(|err| {
                tracing::error!(
                    ?err,
                    ?order,
                    "could not reclaim the xDAI of an unfilled cow order"
                )
            })
            .is_ok();
    Error::Unfilled { order, reclaimed }
}

async fn invalidate(
    client: &BlokliClient,
    key: &ChainKeypair,
    placed: &PlacedOrder,
) -> Result<(), Error> {
    let eoa = evm(key.public().to_address());
    let order = ethflow::order(eoa, placed.sell, placed.valid_to);
    let call = Call {
        what: "cow order reclaim",
        to: ETH_FLOW,
        value: U256::ZERO,
        data: invalidateOrderCall { order }.abi_encode(),
        gas_limit: INVALIDATE_GAS,
    };
    tx::send(client, key, call).await.map(drop)
}

/// Wraps all the node's xHOPR; the wrapper pays wxHOPR back to whoever `transferAndCall`s it.
async fn wrap(client: &BlokliClient, key: &ChainKeypair, eoa: EvmAddress) -> Result<U256, Error> {
    let before = chain::wallet(client, eoa).await?;
    let amount = before.xhopr;
    let data = transferAndCallCall {
        to: HOPR_WRAPPER,
        value: amount,
        data: Bytes::new(),
    }
    .abi_encode();
    let call = Call {
        what: "xHOPR wrap",
        to: XHOPR_TOKEN,
        value: U256::ZERO,
        data,
        gas_limit: WRAP_GAS,
    };
    tx::send(client, key, call).await?;

    let expected = before.wxhopr.saturating_add(amount);
    for read in 0..CREDIT_READS {
        if read > 0 {
            time::sleep(CREDIT_READ_GAP).await;
        }
        if chain::wallet(client, eoa).await?.wxhopr >= expected {
            return Ok(amount);
        }
    }
    Err(Error::WrapNotCredited(amount))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use alloy::consensus::{Transaction as _, TxEnvelope};
    use alloy::eips::eip2718::Decodable2718;
    use alloy::primitives::hex;
    use alloy::sol_types::SolValue;

    use super::*;
    use crate::cowswap::{RefuelConfig, stub};

    const ONE: u128 = 1_000_000_000_000_000_000;
    /// What the stubbed Blokli's silence on fees resolves to.
    const MAX_FEE: u128 = 10_000_000_000;
    const REFUSAL: &str = r#"{"data":{"sendTransactionAsync":{"__typename":"ContractNotAllowedError","code":"CONTRACT_NOT_ALLOWED","contractAddress":"0xba3cb449bd2b4adddbc894d8697f5170800eadec","message":"target contract not in allowlist"}}}"#;

    fn xdai(hundredths: u128) -> U256 {
        U256::from(hundredths * ONE / 100)
    }

    struct Sent {
        to: EvmAddress,
        value: U256,
        input: Vec<u8>,
    }

    /// The node's balances as the stubbed Blokli reports them, moved by what it relays.
    struct Ledger {
        native: U256,
        xhopr: U256,
        wxhopr: U256,
        /// xHOPR the node receives for an order.
        fill: U256,
        status: &'static str,
        refuse: bool,
        /// Fails the native balance read.
        blind: bool,
        sent: Vec<Sent>,
    }

    impl Default for Ledger {
        fn default() -> Self {
            Self {
                native: xdai(500),
                xhopr: U256::ZERO,
                wxhopr: U256::ZERO,
                fill: U256::from(1234 * ONE),
                status: "CONFIRMED",
                refuse: false,
                blind: false,
                sent: Vec::new(),
            }
        }
    }

    impl Ledger {
        fn relay(&mut self, raw: &[u8]) {
            let tx = TxEnvelope::decode_2718(&mut &raw[..]).unwrap();
            let sent = Sent {
                to: tx.to().unwrap(),
                value: tx.value(),
                input: tx.input().to_vec(),
            };
            if self.status == "CONFIRMED" {
                if let Ok(call) = createOrderCall::abi_decode(&sent.input) {
                    assert_eq!(sent.value, call.order.sellAmount);
                    self.native -= sent.value;
                    self.xhopr += self.fill;
                } else if let Ok(call) = invalidateOrderCall::abi_decode(&sent.input) {
                    self.native += call.order.sellAmount;
                } else if let Ok(call) = transferAndCallCall::abi_decode(&sent.input) {
                    self.xhopr -= call.value;
                    self.wxhopr += call.value;
                } else if let Ok(call) = transferCall::abi_decode(&sent.input) {
                    self.wxhopr -= call.amount;
                }
            }
            self.sent.push(sent);
        }

        fn answer(&mut self, body: &str) -> String {
            let balance = |wei: U256, unit: &str| {
                let (whole, rest) = wei.div_rem(U256::from(ONE));
                format!(
                    r#"{{"data":{{"hoprBalance":{{"__typename":"HoprBalance","balance":"{whole}.{:018} {unit}"}}}}}}"#,
                    rest.to::<u128>()
                )
            };
            if body.contains("sendTransactionAsync") {
                if self.refuse {
                    return REFUSAL.into();
                }
                let request: serde_json::Value = serde_json::from_str(body).unwrap();
                let raw = request["variables"]["rawTransaction"].as_str().unwrap();
                self.relay(&hex::decode(raw).unwrap());
                stub::transaction_answer("sendTransactionAsync", self.sent.len(), "SUBMITTED")
            } else if body.contains("transaction(") {
                stub::transaction_answer("transaction", self.sent.len(), self.status)
            } else if body.contains("nativeBalance") && self.blind {
                r#"{"errors":[{"message":"unavailable"}]}"#.into()
            } else if body.contains("nativeBalance") {
                balance(self.native, "xDai")
                    .replace("hoprBalance", "nativeBalance")
                    .replace("HoprBalance", "NativeBalance")
            } else if body.contains("hoprBalance") && body.contains("XHOPR") {
                balance(self.xhopr, "xHOPR")
            } else if body.contains("hoprBalance") {
                balance(self.wxhopr, "wxHOPR")
            } else {
                stub::blokli_answer(body, "0 xDai", "0 wxHOPR")
            }
        }
    }

    struct Node {
        key: ChainKeypair,
        safe: Address,
        endpoint: BlokliEndpoint,
        ledger: Arc<Mutex<Ledger>>,
    }

    impl Node {
        async fn new(ledger: Ledger) -> Self {
            let ledger = Arc::new(Mutex::new(ledger));
            let book = ledger.clone();
            let url =
                stub::serve(move |request| (200, book.lock().unwrap().answer(&request.body))).await;
            Self {
                key: ChainKeypair::random(),
                safe: ChainKeypair::random().public().to_address(),
                endpoint: BlokliEndpoint::new(url),
                ledger,
            }
        }

        fn eoa(&self) -> EvmAddress {
            evm(self.key.public().to_address())
        }

        async fn buy(&self, adjust: impl FnOnce(&mut BuyConfig)) -> Result<BuyOutcome, Error> {
            let mut cfg = BuyConfig {
                poll_interval: Duration::ZERO,
                ..Default::default()
            };
            adjust(&mut cfg);
            self.buy_into(Some(self.safe), &cfg).await
        }

        async fn buy_into(
            &self,
            safe: Option<Address>,
            cfg: &BuyConfig,
        ) -> Result<BuyOutcome, Error> {
            buy_wxhopr(&self.endpoint, &self.key, safe, cfg).await
        }

        async fn place(&self) -> Placement {
            let cfg = BuyConfig {
                poll_interval: Duration::ZERO,
                ..Default::default()
            };
            place_wxhopr_order(&self.endpoint, &self.key, Some(self.safe), &cfg)
                .await
                .unwrap()
        }

        fn sent(&self) -> Vec<(EvmAddress, [u8; 4])> {
            let ledger = self.ledger.lock().unwrap();
            ledger
                .sent
                .iter()
                .map(|sent| (sent.to, sent.input[..4].try_into().unwrap()))
                .collect()
        }
    }

    #[tokio::test]
    async fn a_fill_is_wrapped_and_moved_to_the_safe() {
        let node = Node::new(Ledger::default()).await;
        let bought = U256::from(1234 * ONE);
        assert_eq!(
            node.buy(|_| {}).await.unwrap(),
            BuyOutcome::Filled { bought }
        );

        let ledger = node.ledger.lock().unwrap();
        let [order, wrap, forward] = &ledger.sent[..] else {
            panic!("expected three transactions, got {}", ledger.sent.len());
        };
        assert_eq!(order.to, ETH_FLOW);
        let placed = createOrderCall::abi_decode(&order.input).unwrap().order;
        assert_eq!(placed.receiver, node.eoa());
        assert_eq!(placed.buyToken, XHOPR_TOKEN);
        // Everything but the gas target and the gas of the three transactions is sold.
        let gas = U256::from(u128::from(CREATE_ORDER_GAS + WRAP_GAS + FORWARD_GAS) * MAX_FEE);
        assert_eq!(order.value, xdai(500) - xdai(1) - gas);

        assert_eq!(wrap.to, XHOPR_TOKEN);
        assert!(wrap.value.is_zero());
        let wrapped = transferAndCallCall::abi_decode(&wrap.input).unwrap();
        assert_eq!((wrapped.to, wrapped.value), (HOPR_WRAPPER, bought));
        assert!(wrapped.data.is_empty());

        assert_eq!(forward.to, WXHOPR_TOKEN);
        let moved = transferCall::abi_decode(&forward.input).unwrap();
        assert_eq!((moved.to, moved.amount), (evm(node.safe), bought));
        assert!(ledger.wxhopr.is_zero());
    }

    #[tokio::test]
    async fn a_placed_order_is_handed_back_before_its_fill_is_settled() {
        let node = Node::new(Ledger::default()).await;
        let Placement::Placed(order, pending) = node.place().await else {
            panic!("expected a placed order");
        };
        assert_eq!(node.sent(), [(ETH_FLOW, createOrderCall::SELECTOR)]);
        {
            let ledger = node.ledger.lock().unwrap();
            let sent = createOrderCall::abi_decode(&ledger.sent[0].input).unwrap();
            assert_eq!(order.sell, ledger.sent[0].value);
            assert_eq!(order.valid_to, sent.order.validTo);
        }

        let bought = U256::from(1234 * ONE);
        assert_eq!(
            pending.settle().await.unwrap(),
            BuyOutcome::Filled { bought }
        );
        assert_eq!(node.sent().len(), 3);
    }

    #[tokio::test]
    async fn an_order_is_known_before_anything_is_sent() {
        let node = Node::new(Ledger::default()).await;
        let cfg = BuyConfig {
            poll_interval: Duration::from_millis(1),
            ..BuyConfig::default()
        };
        let prepared = prepare_wxhopr_order(&node.endpoint, &node.key, Some(node.safe), &cfg).await;
        let Ok(Preparation::Order(unsent)) = prepared else {
            panic!("expected an order to send");
        };
        let order = unsent.order();
        assert!(node.sent().is_empty());

        let _pending = unsent.send().await.unwrap();
        let ledger = node.ledger.lock().unwrap();
        let sent = createOrderCall::abi_decode(&ledger.sent[0].input).unwrap();
        assert_eq!(order.sell, ledger.sent[0].value);
        assert_eq!(order.valid_to, sent.order.validTo);
    }

    #[tokio::test]
    async fn a_node_below_the_swap_line_places_nothing() {
        let node = Node::new(Ledger {
            native: xdai(99),
            ..Default::default()
        })
        .await;
        assert!(matches!(node.place().await, Placement::NothingToSwap));
        assert!(node.sent().is_empty());
    }

    #[tokio::test]
    async fn without_a_safe_the_wxhopr_stays_on_the_node() {
        let node = Node::new(Ledger::default()).await;
        let bought = U256::from(1234 * ONE);
        let cfg = BuyConfig {
            poll_interval: Duration::ZERO,
            ..Default::default()
        };
        let outcome = node.buy_into(None, &cfg).await;
        assert_eq!(outcome.unwrap(), BuyOutcome::Filled { bought });
        assert_eq!(
            node.sent(),
            [
                (ETH_FLOW, createOrderCall::SELECTOR),
                (XHOPR_TOKEN, transferAndCallCall::SELECTOR)
            ]
        );
        assert_eq!(node.ledger.lock().unwrap().wxhopr, bought);
    }

    #[tokio::test]
    async fn a_node_below_the_swap_line_sends_nothing() {
        let node = Node::new(Ledger {
            native: xdai(99),
            ..Default::default()
        })
        .await;
        assert_eq!(node.buy(|_| {}).await.unwrap(), BuyOutcome::NothingToSwap);
        assert!(node.sent().is_empty());
    }

    #[tokio::test]
    async fn the_swap_line_is_configurable() {
        let node = Node::new(Ledger {
            native: xdai(99),
            ..Default::default()
        })
        .await;
        let outcome = node
            .buy(|cfg| cfg.swap_above = "0.5 xDai".parse().unwrap())
            .await;
        assert!(matches!(outcome, Ok(BuyOutcome::Filled { .. })));
    }

    #[tokio::test]
    async fn only_wxhopr_the_purchase_wrapped_leaves_the_node() {
        let node = Node::new(Ledger {
            wxhopr: U256::from(5 * ONE),
            ..Default::default()
        })
        .await;
        node.buy(|_| {}).await.unwrap();
        assert_eq!(node.ledger.lock().unwrap().wxhopr, U256::from(5 * ONE));
    }

    #[tokio::test]
    async fn xhopr_left_by_an_interrupted_purchase_is_wrapped_instead_of_a_new_order() {
        let left = U256::from(7 * ONE);
        let node = Node::new(Ledger {
            xhopr: left,
            ..Default::default()
        })
        .await;
        let Placement::Leftover(pending) = node.place().await else {
            panic!("expected leftover xHOPR");
        };
        assert!(node.sent().is_empty());
        let outcome = pending.settle().await.unwrap();
        assert_eq!(outcome, BuyOutcome::Filled { bought: left });
        assert_eq!(
            node.sent(),
            [
                (XHOPR_TOKEN, transferAndCallCall::SELECTOR),
                (WXHOPR_TOKEN, transferCall::SELECTOR)
            ]
        );
    }

    #[tokio::test]
    async fn a_swap_line_under_the_gas_target_leaves_nothing_to_sell() {
        let node = Node::new(Ledger {
            native: xdai(1),
            ..Default::default()
        })
        .await;
        let outcome = node
            .buy(|cfg| cfg.swap_above = "0.001 xDai".parse().unwrap())
            .await;
        assert!(matches!(outcome, Err(Error::NothingAboveKeep { .. })));
        assert!(node.sent().is_empty());
    }

    #[tokio::test]
    async fn a_blokli_that_does_not_relay_cow_orders_fails_before_anything_moves() {
        let node = Node::new(Ledger {
            refuse: true,
            ..Default::default()
        })
        .await;
        let err = node.buy(|_| {}).await.unwrap_err();
        assert!(matches!(err, Error::Blokli(_)), "{err}");
        assert!(err.to_string().contains("not allowed"), "{err}");
        assert_eq!(node.ledger.lock().unwrap().native, xdai(500));
    }

    #[tokio::test]
    async fn a_reverted_order_fails_the_attempt() {
        let node = Node::new(Ledger {
            status: "REVERTED",
            ..Default::default()
        })
        .await;
        let err = node.buy(|_| {}).await.unwrap_err();
        assert!(
            matches!(
                err,
                Error::TxFailed {
                    what: "cow order",
                    ..
                }
            ),
            "{err}"
        );
        assert_eq!(node.sent().len(), 1);
    }

    #[tokio::test]
    async fn a_fill_is_seen_however_late_and_its_absence_once_the_order_expired() {
        let expired = u32::try_from(unix_now()).unwrap() - 1000;
        for (xhopr, filled) in [(U256::from(1), true), (U256::ZERO, false)] {
            let node = Node::new(Ledger {
                xhopr,
                ..Default::default()
            })
            .await;
            let client = node.endpoint.build_client();
            assert_eq!(
                await_fill(&client, node.eoa(), expired, Duration::ZERO).await,
                filled
            );
        }
    }

    fn unfilled() -> (Ledger, PlacedOrder) {
        let order = PlacedOrder {
            sell: xdai(400),
            valid_to: 1_800_000_000,
        };
        let ledger = Ledger {
            native: xdai(100),
            ..Default::default()
        };
        (ledger, order)
    }

    #[tokio::test]
    async fn an_expired_order_has_its_xdai_reclaimed() {
        let (ledger, order) = unfilled();
        let node = Node::new(ledger).await;
        let client = node.endpoint.build_client();
        let err = give_up(&client, &node.key, node.eoa(), order, xdai(500)).await;
        assert!(
            matches!(err, Error::Unfilled { order: lost, reclaimed: true } if lost == order),
            "{err}"
        );

        let ledger = node.ledger.lock().unwrap();
        assert_eq!(ledger.native, xdai(500));
        let [reclaim] = &ledger.sent[..] else {
            panic!("expected one transaction, got {}", ledger.sent.len());
        };
        assert_eq!(reclaim.to, ETH_FLOW);
        let invalidated = invalidateOrderCall::abi_decode(&reclaim.input)
            .unwrap()
            .order;
        assert_eq!(
            invalidated.abi_encode(),
            ethflow::order(node.eoa(), order.sell, order.valid_to).abi_encode()
        );
    }

    #[tokio::test]
    async fn an_order_cow_refunded_already_is_not_reclaimed_again() {
        let (ledger, order) = unfilled();
        let node = Node::new(Ledger {
            native: xdai(499),
            ..ledger
        })
        .await;
        let client = node.endpoint.build_client();
        let err = give_up(&client, &node.key, node.eoa(), order, xdai(500)).await;
        assert!(
            matches!(
                err,
                Error::Unfilled {
                    reclaimed: true,
                    ..
                }
            ),
            "{err}"
        );
        assert!(node.sent().is_empty());
    }

    #[tokio::test]
    async fn an_unreadable_refund_check_still_reclaims() {
        let (ledger, order) = unfilled();
        let node = Node::new(Ledger {
            blind: true,
            ..ledger
        })
        .await;
        let client = node.endpoint.build_client();
        let err = give_up(&client, &node.key, node.eoa(), order, xdai(500)).await;
        assert!(
            matches!(err, Error::Unfilled { order: lost, reclaimed: true } if lost == order),
            "{err}"
        );
        assert_eq!(node.sent(), [(ETH_FLOW, invalidateOrderCall::SELECTOR)]);
    }

    #[tokio::test]
    async fn a_failed_reclaim_is_reported_with_the_order() {
        let (ledger, order) = unfilled();
        let node = Node::new(Ledger {
            status: "REVERTED",
            ..ledger
        })
        .await;
        let client = node.endpoint.build_client();
        let err = give_up(&client, &node.key, node.eoa(), order, xdai(500)).await;
        assert!(
            matches!(err, Error::Unfilled { order: lost, reclaimed: false } if lost == order),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_logged_order_can_be_reclaimed_later() {
        let (ledger, order) = unfilled();
        let node = Node::new(ledger).await;
        reclaim(&node.endpoint, &node.key, &order).await.unwrap();
        assert_eq!(node.sent(), [(ETH_FLOW, invalidateOrderCall::SELECTOR)]);
        assert_eq!(node.ledger.lock().unwrap().native, xdai(500));
    }

    #[test]
    fn the_sale_leaves_the_gas_target_and_the_gas() {
        let gas = U256::from(u128::from(CREATE_ORDER_GAS + WRAP_GAS + FORWARD_GAS) * MAX_FEE);
        let sell = sell_amount(xdai(500), xdai(1), MAX_FEE).unwrap();
        assert_eq!(sell + xdai(1) + gas, xdai(500));
        assert_eq!(sell_amount(xdai(1) + gas, xdai(1), MAX_FEE), None);
        assert_eq!(sell_amount(xdai(1), xdai(2), MAX_FEE), None);
    }

    #[test]
    fn defaults_swap_from_one_xdai_and_keep_what_a_refuel_buys() {
        let cfg = BuyConfig::default();
        assert_eq!(cfg.swap_above, "1 xDai".parse().unwrap());
        assert_eq!(cfg.keep, RefuelConfig::new("edgli").target);
        assert_eq!(cfg.keep, "0.01 xDai".parse().unwrap());
    }

    #[test]
    fn wrap_selector_matches_what_the_wrapper_is_called_with_on_chain() {
        assert_eq!(transferAndCallCall::SELECTOR, [0x40, 0x00, 0xae, 0xa0]);
        assert_eq!(createOrderCall::SELECTOR, [0x32, 0x2b, 0xba, 0x21]);
        assert_eq!(invalidateOrderCall::SELECTOR, [0x7b, 0xc4, 0x1b, 0x96]);
    }

    /// Spends real xDAI, so it runs only with `HOPR_EDGE_BUY_KEY` set: sells what that key holds above 0.01 xDAI,
    /// if it holds at least 0.02, and moves the wxHOPR to `HOPR_EDGE_BUY_SAFE` through `HOPR_EDGE_BLOKLI_URL`.
    #[tokio::test]
    #[ignore = "sends transactions and spends xDAI"]
    async fn a_live_purchase_lands_in_the_safe() {
        let var = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"));
        if std::env::var("HOPR_EDGE_BUY_KEY").is_err() {
            return;
        }
        let endpoint = BlokliEndpoint::new(var("HOPR_EDGE_BLOKLI_URL").parse().unwrap());
        let secret = hex::decode(var("HOPR_EDGE_BUY_KEY")).unwrap();
        let key = ChainKeypair::from_secret(&secret).unwrap();
        let safe: Address = var("HOPR_EDGE_BUY_SAFE").parse().unwrap();
        let cfg = BuyConfig {
            swap_above: "0.02 xDai".parse().unwrap(),
            ..Default::default()
        };
        let outcome = buy_wxhopr(&endpoint, &key, Some(safe), &cfg).await.unwrap();
        assert!(
            matches!(outcome, BuyOutcome::Filled { bought } if !bought.is_zero()),
            "{outcome}"
        );
    }
}
