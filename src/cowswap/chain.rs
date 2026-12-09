//! Blokli reads: deployment and signer checks, balances and the Safe nonce. Nothing here signs or sends.

use std::collections::HashMap;
use std::future::Future;
use std::str::FromStr;

use backon::Retryable;
use blokli_client::SafeSelector;
use hopr_chain_connector::blokli_client::{
    BlokliQueryClient,
    types::{ChainInfo, Safe, Token},
};
use hopr_lib::api::types::chain::exports::alloy;
use hopr_lib::api::types::primitive::prelude::{Balance, Currency, WxHOPR, XDaiBalance, XHOPR};

use alloy::primitives::{Address, U256};

use super::order::wei;
use super::{CHAIN_ID, Error, WXHOPR_TOKEN, XHOPR_TOKEN, tx};
use crate::errors::{EdgliError, FailureKind};

#[derive(Debug)]
pub(crate) struct Snapshot {
    pub eoa_native: XDaiBalance,
    pub safe_wxhopr: U256,
    pub safe_xhopr: U256,
    /// For a Safe address Blokli answers with the Safe's own `nonce()`, which only owner-path executions advance.
    pub safe_nonce: u64,
}

/// What the node address holds, for the purchase it pays for itself.
#[derive(Debug)]
pub(crate) struct Wallet {
    pub native: U256,
    pub xhopr: U256,
    pub wxhopr: U256,
    pub max_fee_per_gas: u128,
}

/// An unreachable or struggling Blokli is retried briefly, its answer is final.
async fn retried<T, Fut>(read: impl FnMut() -> Fut) -> Result<T, Error>
where
    Fut: Future<Output = Result<T, EdgliError>>,
{
    read.retry(super::backoff())
        .when(|err| {
            matches!(
                err.failure_kind(),
                FailureKind::Unreachable | FailureKind::ServiceUnavailable
            )
        })
        .notify(|err, delay| tracing::warn!(?err, ?delay, "blokli request failed, retrying..."))
        .await
        .map_err(|e| Error::Blokli(Box::new(e)))
}

fn native_balance(raw: &str) -> Result<XDaiBalance, Error> {
    raw.parse().map_err(|_| Error::BlokliAnswer {
        what: "native balance",
        value: raw.to_string(),
    })
}

/// Everything a refuel attempt reads.
pub(crate) async fn snapshot<C>(client: &C, safe: Address, eoa: Address) -> Result<Snapshot, Error>
where
    C: BlokliQueryClient + Sync,
{
    let (safe_key, eoa_key) = (safe.into_array(), eoa.into_array());
    let (info, native, wxhopr, xhopr, safe_nonce, safes) = retried(|| async {
        futures::try_join!(
            client.query_chain_info(),
            client.query_native_balance(&eoa_key),
            client.query_token_balance(&safe_key, Token::WxHOPR),
            client.query_token_balance(&safe_key, Token::XHOPR),
            client.query_transaction_count(&safe_key),
            client.query_safe(SafeSelector::SafeAddress(safe_key)),
        )
        .map_err(EdgliError::from)
    })
    .await?;

    check_chain(&info)?;
    check_signer(safes.first(), safe, eoa)?;
    Ok(Snapshot {
        eoa_native: native_balance(&native.balance.0)?,
        safe_wxhopr: token_wei::<WxHOPR>(&wxhopr.balance.0)?,
        safe_xhopr: token_wei::<XHOPR>(&xhopr.balance.0)?,
        safe_nonce,
    })
}

/// Everything a purchase reads, before and between its transactions.
pub(crate) async fn wallet<C>(client: &C, eoa: Address) -> Result<Wallet, Error>
where
    C: BlokliQueryClient + Sync,
{
    let eoa_key = eoa.into_array();
    let (info, native, xhopr, wxhopr) = retried(|| async {
        futures::try_join!(
            client.query_chain_info(),
            client.query_native_balance(&eoa_key),
            client.query_token_balance(&eoa_key, Token::XHOPR),
            client.query_token_balance(&eoa_key, Token::WxHOPR),
        )
        .map_err(EdgliError::from)
    })
    .await?;

    check_chain(&info)?;
    Ok(Wallet {
        native: wei(native_balance(&native.balance.0)?),
        xhopr: token_wei::<XHOPR>(&xhopr.balance.0)?,
        wxhopr: token_wei::<WxHOPR>(&wxhopr.balance.0)?,
        max_fee_per_gas: tx::max_fee_per_gas(&info),
    })
}

fn check_chain(info: &ChainInfo) -> Result<(), Error> {
    let chain_id = u64::try_from(info.chain_id).map_err(|_| Error::BlokliAnswer {
        what: "chain id",
        value: info.chain_id.to_string(),
    })?;
    check_deployment(chain_id, &info.contract_addresses.0)
}

/// The wrapper is hard-wired to one token pair; on any other deployment its calls would revert.
fn check_deployment(chain_id: u64, contract_addresses: &str) -> Result<(), Error> {
    if chain_id != CHAIN_ID {
        return Err(Error::UnsupportedChain(chain_id));
    }
    let unreadable = || Error::BlokliAnswer {
        what: "contract addresses",
        value: contract_addresses.to_string(),
    };
    let addresses: HashMap<String, String> =
        serde_json::from_str(contract_addresses).map_err(|_| unreadable())?;
    let address = |key: &str| -> Result<Address, Error> {
        let raw = addresses.get(key).ok_or_else(unreadable)?;
        Address::from_str(raw).map_err(|_| unreadable())
    };
    let (token, xhopr) = (address("token")?, address("xhopr_token")?);
    if token != WXHOPR_TOKEN || xhopr != XHOPR_TOKEN {
        return Err(Error::UnexpectedTokens { token, xhopr });
    }
    Ok(())
}

/// The hook carries the node key's signature alone; a Safe Blokli does not index is not judged.
fn check_signer(record: Option<&Safe>, safe: Address, node: Address) -> Result<(), Error> {
    let Some(record) = record else {
        tracing::debug!(%safe, "blokli holds no record of the safe - its owners are not checked");
        return Ok(());
    };
    let mut owners = record.owners.iter().map(|raw| {
        Address::from_str(raw).map_err(|_| Error::BlokliAnswer {
            what: "safe owner",
            value: raw.clone(),
        })
    });
    if !owners.try_fold(false, |found, owner| {
        owner.map(|owner| found || owner == node)
    })? {
        return Err(Error::NotSafeOwner { safe, node });
    }
    let threshold = match &record.threshold {
        Some(raw) => raw.parse::<u64>().map_err(|_| Error::BlokliAnswer {
            what: "safe threshold",
            value: raw.clone(),
        })?,
        None => 1,
    };
    if threshold > 1 {
        return Err(Error::SafeThreshold { safe, threshold });
    }
    Ok(())
}

/// A parse failure must surface, never read as zero: it would size the unwrap or the wrap wrong.
fn token_wei<C: Currency>(raw: &str) -> Result<U256, Error> {
    raw.parse::<Balance<C>>()
        .map(wei)
        .map_err(|_| Error::BlokliAnswer {
            what: "token balance",
            value: raw.to_string(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cowswap::stub;
    use crate::endpoint::{BlokliDnsOverride, BlokliEndpoint};

    async fn read(
        answer: impl Fn(&str) -> String + Send + Sync + 'static,
    ) -> Result<Snapshot, Error> {
        let url = stub::serve(move |request| (200, answer(&request.body))).await;
        let any = Address::repeat_byte(1);
        snapshot(&BlokliEndpoint::new(url).build_client(), any, any).await
    }

    #[tokio::test]
    async fn a_snapshot_is_read_through_the_pin() {
        let url = stub::serve(|request| {
            match request.method == "POST" && request.path == "/api/graphql" {
                true => (
                    200,
                    stub::blokli_answer(&request.body, "0.5 xDai", "2 wxHOPR"),
                ),
                false => (404, String::new()),
            }
        })
        .await;
        let named: url::Url = format!("http://blokli.invalid:{}/api/", url.port().unwrap())
            .parse()
            .unwrap();
        let pin = BlokliDnsOverride::new([127, 0, 0, 1].into(), None);
        let client = BlokliEndpoint::new(named)
            .with_dns_override(pin)
            .build_client();
        let any = Address::repeat_byte(1);
        let snapshot = snapshot(&client, any, any).await.unwrap();
        assert_eq!(snapshot.eoa_native, "0.5 xDai".parse().unwrap());
        assert_eq!(
            snapshot.safe_wxhopr,
            U256::from(2_000_000_000_000_000_000u64)
        );
        assert_eq!(snapshot.safe_xhopr, U256::ZERO);
        assert_eq!(snapshot.safe_nonce, 8);
    }

    #[tokio::test]
    async fn an_error_member_fails_the_snapshot() {
        let err = read(|body| match body.contains("transactionCount") {
            true => r#"{"data":{"transactionCount":{"__typename":"QueryFailedError","code":"RPC","message":"rpc down"}}}"#.into(),
            false => stub::blokli_answer(body, "0.5 xDai", "2 wxHOPR"),
        })
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("rpc down"), "{err}");
    }

    #[tokio::test]
    async fn another_chain_is_unsupported() {
        let result = read(|body| {
            stub::blokli_answer(body, "0.5 xDai", "2 wxHOPR")
                .replace(r#""chainId":100"#, r#""chainId":1"#)
        })
        .await;
        assert!(matches!(result, Err(Error::UnsupportedChain(1))));
    }

    fn with_safe(
        owners: Vec<String>,
        threshold: Option<&'static str>,
    ) -> impl Fn(&str) -> String + Send + Sync + 'static {
        move |body| match body.contains("safeBy") {
            true => stub::safe_answer(&owners, threshold),
            false => stub::blokli_answer(body, "0.5 xDai", "2 wxHOPR"),
        }
    }

    #[tokio::test]
    async fn a_safe_the_node_key_signs_for_alone_is_accepted() {
        let node = Address::repeat_byte(1).to_string();
        for threshold in [None, Some("1")] {
            let owners = vec![Address::repeat_byte(2).to_string(), node.clone()];
            assert!(read(with_safe(owners, threshold)).await.is_ok());
        }
    }

    #[tokio::test]
    async fn a_safe_the_node_key_cannot_sign_for_alone_is_refused() {
        let (node, other) = (Address::repeat_byte(1), Address::repeat_byte(2));
        let result = read(with_safe(vec![other.to_string()], Some("1"))).await;
        assert!(matches!(result, Err(Error::NotSafeOwner { node: key, .. }) if key == node));
        let result = read(with_safe(vec![node.to_string()], Some("2"))).await;
        assert!(matches!(
            result,
            Err(Error::SafeThreshold { threshold: 2, .. })
        ));
    }

    #[tokio::test]
    async fn an_unreadable_safe_record_fails_the_snapshot() {
        let node = Address::repeat_byte(1).to_string();
        for (owners, threshold) in [(vec!["0x12".to_string()], "1"), (vec![node], "many")] {
            let result = read(with_safe(owners, Some(threshold))).await;
            assert!(matches!(result, Err(Error::BlokliAnswer { .. })));
        }
    }

    #[test]
    fn another_token_deployment_is_refused() {
        let swapped = format!(r#"{{"token":"{XHOPR_TOKEN}","xhopr_token":"{WXHOPR_TOKEN}"}}"#);
        assert!(matches!(
            check_deployment(CHAIN_ID, &swapped),
            Err(Error::UnexpectedTokens { .. })
        ));
        for unreadable in ["{}", "[]", r#"{"token":"0x12","xhopr_token":"0x12"}"#] {
            assert!(matches!(
                check_deployment(CHAIN_ID, unreadable),
                Err(Error::BlokliAnswer { .. })
            ));
        }
    }

    #[tokio::test]
    async fn an_unparsable_balance_fails_the_snapshot() {
        for (native, wxhopr) in [("some", "2 wxHOPR"), ("0.5 xDai", "lots")] {
            let result = read(move |body| stub::blokli_answer(body, native, wxhopr)).await;
            assert!(matches!(result, Err(Error::BlokliAnswer { .. })));
        }
    }

    /// Covers what the stub cannot: a real Blokli behind a DNS pin.
    /// Reads the Blokli at `HOPR_EDGE_BLOKLI_URL`, the variable the `edgli` binary takes it from.
    #[tokio::test]
    #[ignore = "talks to blokli"]
    async fn a_pinned_live_snapshot_is_read() {
        let url: url::Url = std::env::var("HOPR_EDGE_BLOKLI_URL")
            .expect("blokli url")
            .parse()
            .unwrap();
        let ip = tokio::net::lookup_host((url.host_str().unwrap(), 443))
            .await
            .unwrap()
            .find(std::net::SocketAddr::is_ipv4)
            .unwrap()
            .ip();
        let endpoint = BlokliEndpoint::new(url)
            .with_request_timeout(std::time::Duration::from_secs(20))
            .with_dns_override(BlokliDnsOverride::new(ip, None));
        let any = Address::repeat_byte(1);
        snapshot(&endpoint.build_client(), any, any).await.unwrap();
    }
}
