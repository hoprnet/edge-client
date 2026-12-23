//! Thin client for the CoW orderbook: quote, place, poll, and the account history used for recovery.

use std::time::Duration;

use backon::Retryable;
use hopr_lib::api::types::chain::exports::alloy;
use reqwest::StatusCode;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;

use alloy::primitives::{Address, U256, hex};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::RefuelEgress;
use super::order::Order;
use super::{BUY_NATIVE, Error, RefuelConfig, XHOPR_TOKEN};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::egress::{self, InterfaceResolver};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use hickory_resolver::config::NameServerConfig;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const ACCOUNT_ORDERS_LIMIT: u32 = 10;

pub(crate) struct Client {
    http: reqwest::Client,
    base: String,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum OrderStatus {
    Open,
    Fulfilled,
    Cancelled,
    Expired,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OrderRecord {
    pub uid: String,
    pub status: OrderStatus,
    pub valid_to: u32,
    #[serde(default)]
    pub full_app_data: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QuoteResponse {
    quote: Quote,
}

/// Amounts arrive as decimal strings, which `U256` parses as such.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Quote {
    pub sell_amount: U256,
    pub fee_amount: U256,
    pub valid_to: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiErrorBody {
    error_type: String,
    #[serde(default)]
    description: String,
}

/// Resolves the orderbook host over `interface` too, as the system resolver's sockets may leave outside it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn bind_with_dns(
    builder: reqwest::ClientBuilder,
    interface: &str,
    nameservers: Vec<NameServerConfig>,
) -> Result<reqwest::ClientBuilder, Error> {
    let resolver = InterfaceResolver::new(interface, nameservers)
        .map_err(|error| Error::Egress(Box::new(error)))?;
    Ok(builder.interface(interface).dns_resolver(resolver))
}

/// Every hook carries an appData hash of its own, so "ours" is the appCode inside the stored document.
fn is_ours(order: &OrderRecord, app_code: &str) -> bool {
    order
        .full_app_data
        .as_deref()
        .and_then(|doc| serde_json::from_str::<serde_json::Value>(doc).ok())
        .map(|doc| doc["appCode"] == app_code)
        .unwrap_or(false)
}

/// Newest open order of ours that can still fill; a second one next to it could fill as well.
pub(crate) fn live_order<'a>(
    orders: &'a [OrderRecord],
    app_code: &str,
    now: u64,
) -> Option<&'a OrderRecord> {
    orders.iter().find(|o| {
        is_ours(o, app_code) && o.status == OrderStatus::Open && u64::from(o.valid_to) > now
    })
}

/// An order of ours filled within its validity window, so at most one order validity ago.
pub(crate) fn recent_fill<'a>(
    orders: &'a [OrderRecord],
    app_code: &str,
    now: u64,
    grace: u64,
) -> Option<&'a OrderRecord> {
    orders.iter().find(|o| {
        is_ours(o, app_code)
            && o.status == OrderStatus::Fulfilled
            && u64::from(o.valid_to) + grace > now
    })
}

impl Client {
    pub(crate) fn new(cfg: &RefuelConfig) -> Result<Self, Error> {
        // An env proxy would take the call off the route the embedder opened for it; connects must fail fast while that route is shut.
        let builder = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(cfg.request_timeout);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let builder = match &cfg.egress {
            None => builder,
            Some(RefuelEgress::Interface(interface)) => builder.interface(interface),
            Some(RefuelEgress::InterfaceWithDns {
                interface,
                nameservers,
            }) => {
                let nameservers = egress::nameserver_configs(nameservers)
                    .map_err(|error| Error::Egress(Box::new(error)))?;
                bind_with_dns(builder, interface, nameservers)?
            }
        };
        Self::build(builder, cfg)
    }

    fn build(builder: reqwest::ClientBuilder, cfg: &RefuelConfig) -> Result<Self, Error> {
        let http = builder.build().map_err(Error::CowUnreachable)?;
        Ok(Self {
            http,
            base: cfg.api_url.as_str().trim_end_matches('/').to_string(),
        })
    }

    pub(crate) async fn account_orders(&self, owner: Address) -> Result<Vec<OrderRecord>, Error> {
        let url = format!(
            "{}/account/{}/orders?offset=0&limit={ACCOUNT_ORDERS_LIMIT}",
            self.base,
            hex::encode_prefixed(owner)
        );
        self.send("account orders", || self.http.get(&url)).await
    }

    /// A buy-side quote for the target: the fee it returns already prices the hook's gas.
    pub(crate) async fn quote(
        &self,
        safe: Address,
        receiver: Address,
        buy_amount: U256,
        validity: Duration,
        app_data: &str,
    ) -> Result<Quote, Error> {
        let body = json!({
            "sellToken": hex::encode_prefixed(XHOPR_TOKEN),
            "buyToken": hex::encode_prefixed(BUY_NATIVE),
            "from": hex::encode_prefixed(safe),
            "receiver": hex::encode_prefixed(receiver),
            "kind": "buy",
            "buyAmountAfterFee": buy_amount.to_string(),
            "validFor": validity.as_secs(),
            "appData": app_data,
            "signingScheme": "eip1271",
            "onchainOrder": false,
            "priceQuality": "optimal",
        });
        let url = format!("{}/quote", self.base);
        let response: QuoteResponse = self
            .send("quote", || self.http.post(&url).json(&body))
            .await?;
        Ok(response.quote)
    }

    pub(crate) async fn post_order(
        &self,
        order: &Order,
        from: Address,
        signature: &[u8; 65],
        app_data: &str,
    ) -> Result<String, Error> {
        let body = json!({
            "sellToken": hex::encode_prefixed(order.sellToken),
            "buyToken": hex::encode_prefixed(order.buyToken),
            "receiver": hex::encode_prefixed(order.receiver),
            "sellAmount": order.sellAmount.to_string(),
            "buyAmount": order.buyAmount.to_string(),
            "validTo": order.validTo,
            "appData": app_data,
            "appDataHash": hex::encode_prefixed(order.appData),
            "feeAmount": order.feeAmount.to_string(),
            "kind": order.kind,
            "partiallyFillable": order.partiallyFillable,
            "sellTokenBalance": order.sellTokenBalance,
            "buyTokenBalance": order.buyTokenBalance,
            "signingScheme": "eip1271",
            "signature": hex::encode_prefixed(signature),
            "from": hex::encode_prefixed(from),
            // Prove the hook makes the whole sell amount available, not the default 1-100 atoms.
            "fullBalanceCheck": true,
        });
        let url = format!("{}/orders", self.base);
        self.send("place order", || self.http.post(&url).json(&body))
            .await
    }

    pub(crate) async fn order_status(&self, uid: &str) -> Result<OrderStatus, Error> {
        let url = format!("{}/orders/{uid}", self.base);
        let record: OrderRecord = self.send("order status", || self.http.get(&url)).await?;
        Ok(record.status)
    }

    /// Transport errors, 5xx, 403 and 429 mean "CoW is not available" and are retried briefly; anything else is final.
    async fn send<T: DeserializeOwned>(
        &self,
        what: &'static str,
        build: impl Fn() -> reqwest::RequestBuilder,
    ) -> Result<T, Error> {
        (|| self.once(&build))
            .retry(super::backoff())
            .when(|err| matches!(err, Error::CowUnreachable(_) | Error::CowUnavailable { .. }))
            .notify(|err, delay| {
                tracing::warn!(?err, ?delay, what, "cow api request failed, retrying...")
            })
            .await
    }

    async fn once<T: DeserializeOwned>(
        &self,
        build: &impl Fn() -> reqwest::RequestBuilder,
    ) -> Result<T, Error> {
        let response = build()
            .headers(super::json_headers())
            .send()
            .await
            .map_err(Error::CowUnreachable)?;
        let status = response.status();
        let body = response.text().await.map_err(Error::CowUnreachable)?;
        if status.is_success() {
            return serde_json::from_str(&body).map_err(|source| Error::InvalidResponse {
                status: status.as_u16(),
                source,
            });
        }
        if status.is_server_error()
            || matches!(
                status,
                StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS
            )
        {
            return Err(Error::CowUnavailable {
                status: status.as_u16(),
                body,
            });
        }
        let (error_type, description) = serde_json::from_str::<ApiErrorBody>(&body)
            .map(|e| (e.error_type, e.description))
            .unwrap_or_else(|_| (String::new(), body));
        Err(Error::Api {
            status: status.as_u16(),
            error_type,
            description,
        })
    }
}

#[cfg(test)]
mod tests {
    use alloy::primitives::address;

    use super::*;
    use crate::cowswap::{order, stub};

    /// The embedder the captured documents below come from.
    const APP_CODE: &str = "gnosis_vpn";

    fn record(status: OrderStatus, valid_to: u32, app_code: Option<&str>) -> OrderRecord {
        OrderRecord {
            uid: format!("0x{valid_to:x}"),
            status,
            valid_to,
            full_app_data: app_code.map(|c| format!(r#"{{"appCode":"{c}","metadata":{{}}}}"#)),
        }
    }

    #[test]
    fn live_order_prefers_an_open_order_of_ours() {
        let orders = vec![
            record(OrderStatus::Open, 2_000, Some("other-app")),
            record(OrderStatus::Open, 1_010, Some(APP_CODE)),
            record(OrderStatus::Expired, 2_000, Some(APP_CODE)),
            record(OrderStatus::Open, 2_000, Some(APP_CODE)),
            record(OrderStatus::Open, 3_000, None),
        ];
        assert_eq!(
            live_order(&orders, APP_CODE, 1_060).unwrap().valid_to,
            2_000
        );
        assert!(live_order(&orders, APP_CODE, 2_000).is_none());
    }

    #[test]
    fn live_order_leaves_another_embedders_order_alone() {
        let orders = vec![record(OrderStatus::Open, 2_000, Some(APP_CODE))];
        assert!(live_order(&orders, "another-app", 1_060).is_none());
    }

    #[test]
    fn recent_fill_is_an_order_of_ours_filled_inside_its_validity() {
        let orders = vec![
            record(OrderStatus::Fulfilled, 5_000, Some("other-app")),
            record(OrderStatus::Open, 5_000, Some(APP_CODE)),
            record(OrderStatus::Fulfilled, 2_000, Some(APP_CODE)),
        ];
        assert_eq!(
            recent_fill(&orders, APP_CODE, 2_100, 120).unwrap().valid_to,
            2_000
        );
        assert!(recent_fill(&orders, APP_CODE, 2_120, 120).is_none());
    }

    #[test]
    fn order_record_deserialises_the_orderbook_shape() {
        let json = r#"{"uid":"0xab","status":"open","validTo":1790864944,
            "fullAppData":"{\"appCode\":\"gnosis_vpn\"}",
            "interactions":{"pre":[{"target":"0xD057604A14982FE8D88c5fC25Aac3267eA142a08","value":"0","callData":"0x"}],"post":[]},
            "owner":"0x0000000000000000000000000000000000000001","kind":"sell"}"#;
        let record: OrderRecord = serde_json::from_str(json).unwrap();
        assert_eq!(record.status, OrderStatus::Open);
        assert!(is_ours(&record, APP_CODE));
        let unknown: OrderRecord =
            serde_json::from_str(r#"{"uid":"0x","status":"presignaturePending","validTo":1}"#)
                .unwrap();
        assert_eq!(unknown.status, OrderStatus::Unknown);
    }

    #[test]
    fn quote_response_deserialises_the_captured_shape() {
        let json = r#"{"quote":{"sellToken":"0xd057604a14982fe8d88c5fc25aac3267ea142a08","buyToken":"0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
            "sellAmount":"734454209529933046","buyAmount":"10000000000000000","validTo":1790931183,"appData":"0x00",
            "feeAmount":"5840216480253","kind":"buy","partiallyFillable":false,"signingScheme":"eip712"},
            "from":"0x0000000000000000000000000000000000000001","expiration":"2026-10-02T06:36:33Z","id":213768498,"verified":false,"protocolFeeBps":"2"}"#;
        let quote = serde_json::from_str::<QuoteResponse>(json).unwrap().quote;
        assert_eq!(quote.sell_amount, U256::from(734_454_209_529_933_046u64));
        assert_eq!(quote.fee_amount, U256::from(5_840_216_480_253u64));
        assert_eq!(quote.valid_to, 1_790_931_183);
    }

    async fn client(
        handler: impl Fn(&stub::Request) -> (u16, String) + Send + Sync + 'static,
    ) -> Client {
        Client::new(&RefuelConfig {
            api_url: stub::serve(handler).await,
            request_timeout: Duration::from_secs(5),
            ..RefuelConfig::new("test")
        })
        .unwrap()
    }

    #[tokio::test]
    async fn every_call_reaches_its_route() {
        let client = client(|request| {
            let body = match (request.method.as_str(), request.path.as_str()) {
                (
                    "GET",
                    "/account/0x0000000000000000000000000000000000000001/orders?offset=0&limit=10",
                ) => r#"[{"uid":"0xab","status":"open","validTo":7}]"#,
                ("POST", "/quote") if request.body.contains(r#""kind":"buy""#) => {
                    r#"{"quote":{"sellAmount":"9","feeAmount":"2","validTo":7}}"#
                }
                ("POST", "/orders") if request.body.contains(r#""fullBalanceCheck":true"#) => {
                    r#""0xplaced""#
                }
                ("GET", "/orders/0xab") => r#"{"uid":"0xab","status":"fulfilled","validTo":7}"#,
                _ => return (404, String::new()),
            };
            (200, body.to_string())
        })
        .await;
        let safe = address!("0000000000000000000000000000000000000001");

        let orders = client.account_orders(safe).await.unwrap();
        assert_eq!(orders[0].uid, "0xab");
        let quote = client
            .quote(safe, safe, U256::from(1), Duration::from_secs(60), "{}")
            .await
            .unwrap();
        assert_eq!((quote.sell_amount, quote.valid_to), (U256::from(9), 7));
        let order = order::sell_order(safe, U256::from(9), U256::from(1), 7, Default::default());
        let uid = client.post_order(&order, safe, &[0; 65], "{}").await;
        assert_eq!(uid.unwrap(), "0xplaced");
        assert_eq!(
            client.order_status("0xab").await.unwrap(),
            OrderStatus::Fulfilled
        );
    }

    #[tokio::test]
    async fn a_client_error_is_final_and_keeps_the_orderbook_reason() {
        let client = client(|request| match request.path.as_str() {
            "/orders/typed" => (
                404,
                r#"{"errorType":"NotFound","description":"no such order"}"#.into(),
            ),
            "/orders/plain" => (400, "nope".into()),
            _ => (200, "not json".into()),
        })
        .await;
        let failure = |uid: &'static str| {
            let client = &client;
            async move {
                match client.order_status(uid).await.unwrap_err() {
                    Error::Api {
                        status,
                        error_type,
                        description,
                    } => (status, error_type, description),
                    other => panic!("{other}"),
                }
            }
        };
        assert_eq!(
            failure("typed").await,
            (404, "NotFound".into(), "no such order".into())
        );
        assert_eq!(failure("plain").await, (400, String::new(), "nope".into()));
        assert!(matches!(
            client.order_status("garbled").await,
            Err(Error::InvalidResponse { status: 200, .. })
        ));
    }

    #[tokio::test]
    async fn an_unavailable_orderbook_is_told_apart() {
        let client = client(|request| match request.path.as_str() {
            "/blocked" => (403, "blocked".into()),
            _ => (502, "bad gateway".into()),
        })
        .await;
        let closed = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", listener.local_addr().unwrap())
        };
        // `once` skips the retries `send` would spend on these.
        let once = |url: String| {
            let client = &client;
            async move { client.once::<OrderRecord>(&|| client.http.get(&url)).await }
        };
        for (path, expected) in [("blocked", 403), ("down", 502)] {
            let result = once(format!("{}/{path}", client.base)).await;
            assert!(
                matches!(result, Err(Error::CowUnavailable { status, .. }) if status == expected)
            );
        }
        assert!(matches!(once(closed).await, Err(Error::CowUnreachable(_))));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn an_egress_with_dns_needs_a_nameserver() {
        let cfg = RefuelConfig {
            egress: Some(RefuelEgress::InterfaceWithDns {
                interface: "lo".into(),
                nameservers: Vec::new(),
            }),
            ..RefuelConfig::new("test")
        };
        assert!(matches!(Client::new(&cfg), Err(Error::Egress(_))));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn the_orderbook_host_resolves_through_the_egress_nameservers() {
        #[cfg(target_os = "macos")]
        const LOOPBACK_INTERFACE: &str = "lo0";
        #[cfg(target_os = "linux")]
        const LOOPBACK_INTERFACE: &str = "lo";
        let nameserver = crate::egress::dns_stub::serve(std::net::Ipv4Addr::LOCALHOST).await;
        let orderbook = stub::serve(|request| match request.path.as_str() {
            "/orders/0xab" => (200, r#"{"uid":"0xab","status":"open","validTo":7}"#.into()),
            _ => (404, String::new()),
        })
        .await;
        // Unknown to the system resolver, so only the stub nameserver can answer it.
        let api_url = format!("http://orderbook.test:{}", orderbook.port().unwrap());
        let cfg = RefuelConfig {
            api_url: api_url.parse().unwrap(),
            ..RefuelConfig::new("test")
        };
        let builder = bind_with_dns(
            reqwest::Client::builder().no_proxy(),
            LOOPBACK_INTERFACE,
            vec![crate::egress::dns_stub::nameserver(nameserver)],
        )
        .unwrap();
        let client = Client::build(builder, &cfg).unwrap();

        let url = format!("{}/orders/0xab", client.base);
        let record = client
            .once::<OrderRecord>(&|| client.http.get(&url))
            .await
            .unwrap();
        assert_eq!(record.status, OrderStatus::Open);
    }

    /// Read-only against `HOPR_EDGE_COW_API_URL` (default production): the hook in the appData must raise the quoted fee.
    #[tokio::test]
    #[ignore = "talks to api.cow.fi"]
    async fn a_quote_with_the_hook_includes_its_gas_in_the_fee() {
        use crate::cowswap::{DEFAULT_API_URL, hooks, order};

        let base =
            std::env::var("HOPR_EDGE_COW_API_URL").unwrap_or_else(|_| DEFAULT_API_URL.to_string());
        let client = Client::new(&RefuelConfig {
            api_url: base.parse().unwrap(),
            request_timeout: Duration::from_secs(20),
            ..RefuelConfig::new("test")
        })
        .unwrap();
        let safe = address!("0000000000000000000000000000000000000001");
        let target = U256::from(10_000_000_000_000_000u64);
        let validity = Duration::from_secs(1800);
        let plain = client
            .quote(
                safe,
                safe,
                target,
                validity,
                &order::app_data_json(APP_CODE, &[]),
            )
            .await
            .unwrap();
        let hooked = client
            .quote(
                safe,
                safe,
                target,
                validity,
                &order::app_data_json(APP_CODE, &[hooks::placeholder(safe)]),
            )
            .await
            .unwrap();
        assert!(plain.sell_amount > U256::ZERO);
        assert!(
            hooked.fee_amount > plain.fee_amount,
            "hooks {hooked:?} vs plain {plain:?}"
        );
    }
}
