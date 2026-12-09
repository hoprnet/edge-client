//! CoW's ETH-flow contract: an order placed by sending it the xDAI, with nothing signed off-chain. Pure.

use hopr_lib::api::types::chain::exports::alloy;

use alloy::primitives::{Address, B256, U256, address, keccak256};
use alloy::sol;

use super::XHOPR_TOKEN;

/// The production deployment; CoW's staging one is `0x04501b9b1d52e67f6862d157e00d13419d2d6e95`.
pub(crate) const ETH_FLOW: Address = address!("ba3cb449bd2b4adddbc894d8697f5170800eadec");

sol! {
    struct EthFlowOrder {
        address buyToken;
        address receiver;
        uint256 sellAmount;
        uint256 buyAmount;
        bytes32 appData;
        uint256 feeAmount;
        uint32 validTo;
        bool partiallyFillable;
        int64 quoteId;
    }
    function createOrder(EthFlowOrder order) payable returns (bytes32 orderHash);
    function invalidateOrder(EthFlowOrder order);
}

/// The empty appData document, which every orderbook knows: no hooks, no upload.
fn app_data() -> B256 {
    keccak256(b"{}")
}

/// A market order: no quote backs it and one wei is the least the contract and CoW accept.
pub(crate) fn order(receiver: Address, sell: U256, valid_to: u32) -> EthFlowOrder {
    EthFlowOrder {
        buyToken: XHOPR_TOKEN,
        receiver,
        sellAmount: sell,
        buyAmount: U256::from(1),
        appData: app_data(),
        feeAmount: U256::ZERO,
        validTo: valid_to,
        partiallyFillable: false,
        quoteId: 0,
    }
}

#[cfg(test)]
mod tests {
    use alloy::primitives::{b256, hex};
    use alloy::sol_types::SolCall;

    use super::*;

    /// Gnosis transaction 0x3b494b34ccc797aec9db6b91052673eb5e33c6b5c92a8c749b7e3eaf2bca69f0, sent with 900447703267869418962 wei.
    const LIVE_CREATE_ORDER: &str = "322bba210000000000000000000000005cb9073902f2035222b9749f8fb0c9bfe55271080000000000000000000000000320713feac86f5e156ec185c5ec2cbe80310aa3000000000000000000000000000000000000000000000030d038df5881b365d20000000000000000000000000000000000000000000000256dfc28cbdb53cb1d45961f48840846f91901487be1def1fcf0498f73812eef191978dfe89836257c0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000006b14bbda000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000111d3948";

    #[test]
    fn a_live_order_decodes_and_encodes_back() {
        let raw = hex::decode(LIVE_CREATE_ORDER).unwrap();
        let call = createOrderCall::abi_decode(&raw).unwrap();
        assert_eq!(
            call.order.buyToken,
            address!("5cb9073902f2035222b9749f8fb0c9bfe5527108")
        );
        assert_eq!(
            call.order.receiver,
            address!("0320713feac86f5e156ec185c5ec2cbe80310aa3")
        );
        assert_eq!(
            call.order.sellAmount,
            U256::from(900_447_703_267_869_418_962u128)
        );
        assert_eq!(call.order.feeAmount, U256::ZERO);
        assert_eq!(call.order.validTo, 0x6b14_bbda);
        assert!(!call.order.partiallyFillable);
        assert_eq!(call.order.quoteId, 0x111d_3948);
        assert_eq!(call.abi_encode(), raw);
    }

    #[test]
    fn our_order_is_a_market_buy_of_xhopr_without_fee_or_quote() {
        let receiver = Address::repeat_byte(7);
        let order = order(receiver, U256::from(5), 1_800_000_000);
        assert_eq!(order.buyToken, XHOPR_TOKEN);
        assert_eq!(order.receiver, receiver);
        assert_eq!(order.sellAmount, U256::from(5));
        assert_eq!(order.buyAmount, U256::from(1));
        assert_eq!(order.feeAmount, U256::ZERO);
        assert!(!order.partiallyFillable);
        assert_eq!(order.quoteId, 0);
    }

    #[test]
    fn app_data_is_the_empty_document() {
        assert_eq!(
            app_data(),
            b256!("b48d38f93eaa084033fc5970bf96e559c33c4cdc07d889ab00b4d63f9590739d")
        );
    }
}
