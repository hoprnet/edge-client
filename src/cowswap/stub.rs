//! In-process HTTP stub standing in for the orderbook and Blokli in tests.

use std::sync::Arc;

use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use url::Url;

pub(crate) struct Request {
    pub method: String,
    pub path: String,
    pub body: String,
}

/// Answers every request with the handler's status and JSON body.
pub(crate) async fn serve(
    handler: impl Fn(&Request) -> (u16, String) + Send + Sync + 'static,
) -> Url {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let handler = Arc::new(handler);
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let handler = handler.clone();
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let mut chunk = [0u8; 4096];
                let request = loop {
                    let read = socket.read(&mut chunk).await.unwrap();
                    raw.extend_from_slice(&chunk[..read]);
                    if let Some(request) = parse(&raw) {
                        break request;
                    }
                    if read == 0 {
                        return;
                    }
                };
                let (status, body) = handler(&request);
                let response = format!(
                    "HTTP/1.1 {status} Stub\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            });
        }
    });
    url
}

fn parse(raw: &[u8]) -> Option<Request> {
    let text = std::str::from_utf8(raw).ok()?;
    let (head, body) = text.split_once("\r\n\r\n")?;
    let length = head
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    if body.len() < length {
        return None;
    }
    let mut request_line = head.lines().next()?.split(' ');
    Some(Request {
        method: request_line.next()?.to_string(),
        path: request_line.next()?.to_string(),
        body: body.to_string(),
    })
}

/// What a Blokli on the Gnosis deployment answers each typed query of a snapshot with.
pub(crate) fn blokli_answer(query: &str, native: &str, wxhopr: &str) -> String {
    let data = if query.contains("chainInfo") {
        json!({"chainInfo": {
            "__typename": "ChainInfo",
            "channelClosureGracePeriod": "300",
            "channelDst": null,
            "blockNumber": 1,
            "chainId": 100,
            "gasPrice": null,
            "ledgerDst": null,
            "maxFeePerGas": null,
            "maxPriorityFeePerGas": null,
            "minTicketWinningProbability": 1.0,
            "keyBindingFee": "0.01 wxHOPR",
            "safeRegistryDst": null,
            "ticketPrice": "1 wxHOPR",
            "network": "stub",
            "contractAddresses": r#"{"xhopr_token":"0xd057604a14982fe8d88c5fc25aac3267ea142a08","token":"0xd4fdec44db9d44b8f2b6d529620f9c0c7066a2c1"}"#,
            "expectedBlockTime": "5",
            "finality": "3",
        }})
    } else if query.contains("nativeBalance") {
        json!({"nativeBalance": {"__typename": "NativeBalance", "balance": native}})
    } else if query.contains("transactionCount") {
        json!({"transactionCount": {"__typename": "TransactionCount", "count": "8"}})
    } else if query.contains("safeBy") {
        json!({"safeBy": null})
    } else if query.contains("XHOPR") {
        json!({"hoprBalance": {"__typename": "HoprBalance", "balance": "0 xHOPR"}})
    } else {
        json!({"hoprBalance": {"__typename": "HoprBalance", "balance": wxhopr}})
    };
    json!({ "data": data }).to_string()
}

/// Blokli's view of a transaction it relayed, as both the send mutation and the status query return it.
pub(crate) fn transaction_answer(field: &str, id: usize, status: &str) -> String {
    let transaction = json!({
        "__typename": "Transaction",
        "id": id.to_string(),
        "status": status,
        "submittedAt": "2026-01-01T00:00:00Z",
        "transactionHash": format!("0x{id:064x}"),
        "safeExecution": null,
    });
    json!({ "data": { field: transaction } }).to_string()
}

/// Blokli's record of a Safe with these owners.
pub(crate) fn safe_answer(owners: &[String], threshold: Option<&str>) -> String {
    let safe = json!({
        "address": "0x0000000000000000000000000000000000000001",
        "chainKey": "0x0000000000000000000000000000000000000002",
        "owners": owners,
        "moduleAddress": "0x0000000000000000000000000000000000000003",
        "registeredNodes": [],
        "threshold": threshold,
    });
    json!({"data": {"safeBy": {"__typename": "SafesList", "safes": [safe]}}}).to_string()
}
