//! The one place that sends: a node transaction signed here, relayed by Blokli and followed until it is final.

use std::time::Duration;

use hopr_chain_connector::blokli_client::{
    BlokliQueryClient, BlokliTransactionClient,
    types::{ChainInfo, TransactionStatus},
};
use hopr_lib::api::types::chain::exports::alloy;
use hopr_lib::api::types::chain::prelude::{
    GasEstimation, SignableTransaction, TransactionRequest,
};
use hopr_lib::builder::Keypair;
use tokio::time;

use alloy::primitives::{Address, Bytes, U256};

use super::{CHAIN_ID, Error, evm};
use crate::blokli::{ChainKeypair, resolve_max_fee_per_gas};
use crate::errors::EdgliError;

const STATUS_POLL: Duration = Duration::from_secs(2);
/// Past this Blokli has given up on the transaction too; it may still land, which the next attempt's reads show.
const STATUS_DEADLINE: Duration = Duration::from_secs(300);
const DEFAULT_PRIORITY_FEE: u128 = 2_000_000_000;

pub(crate) struct Call {
    pub what: &'static str,
    pub to: Address,
    pub value: U256,
    pub data: Vec<u8>,
    /// Stated per call: the connector's 10M default would have the node hold ~0.1 xDAI just to be accepted.
    pub gas_limit: u64,
}

pub(crate) fn max_fee_per_gas(info: &ChainInfo) -> u128 {
    resolve_max_fee_per_gas(info.max_fee_per_gas.as_deref(), info.gas_price.as_deref())
}

fn priority_fee_per_gas(info: &ChainInfo, max_fee: u128) -> u128 {
    info.max_priority_fee_per_gas
        .as_deref()
        .and_then(|raw| raw.parse().ok())
        .unwrap_or(DEFAULT_PRIORITY_FEE)
        .min(max_fee)
}

/// Sends `call` from the node address and returns its hash once Blokli reports it confirmed.
pub(crate) async fn send<C>(client: &C, key: &ChainKeypair, call: Call) -> Result<String, Error>
where
    C: BlokliQueryClient + BlokliTransactionClient + Sync,
{
    let blokli = |err| Error::Blokli(Box::new(EdgliError::from(err)));
    let sender = evm(key.public().to_address()).into_array();
    // Read per send: the wait for a fill outlives any fee or nonce read before it.
    let (nonce, info) = futures::try_join!(
        client.query_transaction_count(&sender),
        client.query_chain_info()
    )
    .map_err(blokli)?;
    let max_fee = max_fee_per_gas(&info);
    let gas = GasEstimation {
        gas_limit: call.gas_limit,
        max_fee_per_gas: max_fee,
        max_priority_fee_per_gas: priority_fee_per_gas(&info, max_fee),
    };
    let raw = TransactionRequest::default()
        .to(call.to)
        .value(call.value)
        .input(Bytes::from(call.data).into())
        .sign_and_encode_to_eip2718(nonce, CHAIN_ID, Some(gas), key)
        .await
        .map_err(Error::TxSigning)?;

    let id = client
        .submit_and_track_transaction(&raw)
        .await
        .map_err(blokli)?;
    let deadline = time::Instant::now() + STATUS_DEADLINE;
    loop {
        match client.query_transaction_status(id.clone()).await {
            Ok(tx) => match tx.status {
                TransactionStatus::Confirmed => {
                    let hash = tx.transaction_hash.0;
                    tracing::info!(what = call.what, %hash, "transaction confirmed");
                    return Ok(hash);
                }
                TransactionStatus::Pending
                | TransactionStatus::Submitted
                | TransactionStatus::Unknown => {}
                failed => {
                    return Err(Error::TxFailed {
                        what: call.what,
                        hash: tx.transaction_hash.0,
                        status: format!("{failed:?}"),
                    });
                }
            },
            // The transaction is out already; one failed look must not abandon it.
            Err(err) => tracing::warn!(%err, what = call.what, "transaction status poll failed"),
        }
        if time::Instant::now() > deadline {
            return Err(Error::TxFailed {
                what: call.what,
                hash: id,
                status: "unconfirmed".into(),
            });
        }
        time::sleep(STATUS_POLL).await;
    }
}
