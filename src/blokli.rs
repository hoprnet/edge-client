use std::sync::Arc;

use blokli_client::AccountSelector;
use hopr_chain_connector::{
    BlockchainConnectorConfig, HoprBlockchainBasicConnector,
    blokli_client::{
        BlokliClient, BlokliQueryClient, BlokliSubscriptionClient, BlokliTransactionClient,
    },
    create_trustful_safeless_hopr_blokli_connector,
};
use hopr_lib::{
    api::{
        chain::{
            ChainReadSafeOperations, ChainValues, ChainWriteAccountOperations,
            ChainWriteSafeOperations, SafeSelector,
        },
        types::{
            internal::prelude::WinningProbability,
            primitive::prelude::{Address, Balance, HoprBalance, WxHOPR, XDaiBalance},
        },
    },
    builder::Keypair,
};

use crate::endpoint::BlokliEndpoint;
use crate::errors::Result;

pub use hopr_lib::builder::ChainKeypair;

/// Fallback gas price when Blokli reports none, in wei per gas — matches the
/// connector's own `GasEstimation::default().max_fee_per_gas` (10 Gwei), the
/// value it would sign transactions with in the same situation.
const DEFAULT_MAX_FEE_PER_GAS: u128 = 10_000_000_000;

/// Picks the EIP-1559 `max_fee_per_gas`, falling back to the legacy `gas_price`
/// and then to [`DEFAULT_MAX_FEE_PER_GAS`] when neither is reported or parseable.
pub(crate) fn resolve_max_fee_per_gas(
    max_fee_per_gas: Option<&str>,
    gas_price: Option<&str>,
) -> u128 {
    max_fee_per_gas
        .and_then(|v| v.parse().ok())
        .or_else(|| gas_price.and_then(|v| v.parse().ok()))
        .unwrap_or(DEFAULT_MAX_FEE_PER_GAS)
}

/// Queries the chain's current `max_fee_per_gas` (wei per gas) from Blokli.
///
/// `hopr-chain-connector` parses these gas values but keeps them crate-private
/// and does not surface them through `ChainValues`, so the raw Blokli query is
/// the only way to reach them. A failed query is an error; a chain that simply
/// reports no gas price falls back per [`resolve_max_fee_per_gas`].
pub(crate) async fn query_max_fee_per_gas<C: BlokliQueryClient>(client: &C) -> Result<u128> {
    let info = client.query_chain_info().await?;
    let resolved =
        resolve_max_fee_per_gas(info.max_fee_per_gas.as_deref(), info.gas_price.as_deref());
    tracing::debug!(
        max_fee_per_gas = ?info.max_fee_per_gas,
        gas_price = ?info.gas_price,
        resolved,
        "resolved chain gas price"
    );
    Ok(resolved)
}

/// Keyless `chainInfo.network` lookup so consumers can key per-network state on the chain's own name.
pub async fn query_network(blokli_endpoint: &BlokliEndpoint) -> Result<String> {
    let info = blokli_endpoint.build_client().query_chain_info().await?;
    Ok(info.network)
}

/// Constructs a fully-wired [`IncentiveOperations`] handle backed by a Blokli client.
///
/// This is the only public entry point for obtaining an `IncentiveOperations` impl —
/// the underlying [`BlokliClient`] and connector are constructed internally and
/// never exposed to callers.
///
/// The endpoint's DNS override is honoured, so on-boarding works in environments
/// where system DNS cannot resolve the Blokli host.
pub async fn make_incentive_operations(
    blokli_endpoint: BlokliEndpoint,
    chain_key: &ChainKeypair,
    connector_config: Option<BlockchainConnectorConfig>,
) -> Result<Box<dyn IncentiveOperations>> {
    let interactor = SafelessInteractor::new(blokli_endpoint, chain_key, connector_config).await?;
    Ok(Box::new(interactor))
}

/// On-chain ticket pricing parameters.
#[derive(Copy, Clone, Debug)]
pub struct TicketStats {
    pub ticket_price: Balance<WxHOPR>,
    /// Minimum winning probability enforced by the network.
    ///
    /// Call `.as_f64()` (via
    /// [`UnitaryFloatOps`](hopr_lib::api::types::primitive::prelude::UnitaryFloatOps)) to convert
    /// to f64.
    pub winning_probability: WinningProbability,
}

pub(crate) async fn read_ticket_stats<C>(chain: &C) -> Result<TicketStats>
where
    C: ChainValues,
    crate::errors::EdgliError: From<<C as ChainValues>::Error>,
{
    Ok(TicketStats {
        ticket_price: chain.minimum_ticket_price().await?,
        winning_probability: chain.minimum_incoming_ticket_win_prob().await?,
    })
}

/// Trait facade for HOPR incentive-layer blockchain operations that do not
/// require an active Safe — balance queries, ticket pricing, Safe deployment,
/// and node-wallet withdrawals used during the on-boarding flow.
///
/// Consumers should program against this trait rather than the concrete
/// connector type, which makes unit testing possible without a live
/// blockchain connection.
#[async_trait::async_trait]
pub trait IncentiveOperations: Send + Sync {
    /// Look up an existing Safe/module deployment for this key-pair.
    async fn retrieve_safe(&self) -> Result<Option<SafeModuleDeploymentResult>>;

    /// Deploy a new Safe and module, funding it with `token_amount` WxHOPR, which may be zero.
    /// If a Safe already exists for this key-pair, returns it without funding it.
    async fn deploy_safe(&self, token_amount: HoprBalance) -> Result<SafeModuleDeploymentResult>;

    /// Fetch current on-chain ticket pricing parameters.
    async fn ticket_stats(&self) -> Result<TicketStats>;

    /// Fetch the chain's current EIP-1559 `max_fee_per_gas`, in wei per gas.
    async fn max_fee_per_gas(&self) -> Result<u128>;

    /// Returns what this key-pair still owes before being fully up and running,
    /// verified against on-chain state: the one-time key-binding fee burned from
    /// the Safe when a fresh node announces itself (zero once the key is bound),
    /// and the number of on-chain transactions left before channel funding can
    /// begin (Safe deployment, Safe registration, key-binding announcement).
    async fn compute_costs_to_start(&self) -> Result<crate::strategy::StartupCosts>;

    /// Fetch the WxHOPR and xDAI balances for this key-pair.
    async fn balances(&self) -> Result<(HoprBalance, XDaiBalance)>;

    /// Fetch the WxHOPR `address` holds, e.g. a Safe whose node does not run yet.
    async fn wxhopr_balance(&self, address: Address) -> Result<HoprBalance>;

    /// Withdraw `amount` WxHOPR tokens from the node wallet to the given `safe_address`.
    async fn withdraw_wxhopr(&self, safe_address: Address, amount: HoprBalance) -> Result<()>;
}

/// Blockchain interactor that operates without a HOPR Safe module.
///
/// Used for on-boarding flows that need to query balances or deploy a Safe
/// before a full [`crate::Edgli`] node is started. Crate-internal — external
/// callers obtain an [`IncentiveOperations`] handle via [`make_incentive_operations`].
pub(crate) struct SafelessInteractor<C = BlokliClient> {
    connector: Arc<HoprBlockchainBasicConnector<C>>,
    chain_key: ChainKeypair,
}

impl SafelessInteractor<BlokliClient> {
    pub(crate) async fn new(
        blokli_endpoint: BlokliEndpoint,
        chain_key: &ChainKeypair,
        connector_config: Option<BlockchainConnectorConfig>,
    ) -> Result<Self> {
        Self::new_with_client(blokli_endpoint.build_client(), chain_key, connector_config).await
    }
}

impl<C> SafelessInteractor<C>
where
    C: BlokliSubscriptionClient
        + BlokliQueryClient
        + BlokliTransactionClient
        + Send
        + Sync
        + 'static,
{
    pub(crate) async fn new_with_client(
        client: C,
        chain_key: &ChainKeypair,
        connector_config: Option<BlockchainConnectorConfig>,
    ) -> Result<Self> {
        let cfg = connector_config.unwrap_or_default();
        let connector =
            create_trustful_safeless_hopr_blokli_connector(chain_key, cfg, client).await?;

        Ok(Self {
            connector: Arc::new(connector),
            chain_key: chain_key.clone(),
        })
    }

    #[tracing::instrument(skip(self), ret)]
    pub async fn retrieve_safe(&self) -> Result<Option<SafeModuleDeploymentResult>> {
        let me = self.chain_key.public().to_address();
        // A node registered in a Safe it does not own (e.g. a shared test Safe) is found by node address.
        let res = match self.connector.safe_info(SafeSelector::Owner(me)).await? {
            Some(safe) => Some(safe),
            None => {
                self.connector
                    .safe_info(SafeSelector::NodeAddress(me))
                    .await?
            }
        };
        match res {
            Some(safe_info) => Ok(Some(SafeModuleDeploymentResult {
                safe_address: safe_info.address,
                module_address: safe_info.module,
            })),
            None => Ok(None),
        }
    }

    #[tracing::instrument(skip(self), ret)]
    pub async fn deploy_safe(
        &self,
        token_amount: HoprBalance,
    ) -> Result<SafeModuleDeploymentResult> {
        if let Some(safe_info) = self.retrieve_safe().await? {
            tracing::debug!(?safe_info, "safe already deployed");
            return Ok(safe_info);
        }

        let connector = self.connector.clone();
        let me = self.chain_key.public().to_address();

        let subscription_handle = tokio::spawn(async move {
            tracing::debug!("subscribing to safe deployment event");
            connector
                .await_safe_deployment(SafeSelector::Owner(me), std::time::Duration::from_mins(2))
                .await
        });

        let tx_hash = self.connector.deploy_safe(token_amount).await?.await?;
        tracing::debug!(%tx_hash, "safe deployment transaction submitted");

        let safe = subscription_handle.await??;

        Ok(SafeModuleDeploymentResult {
            safe_address: safe.address,
            module_address: safe.module,
        })
    }

    #[tracing::instrument(skip(self), ret)]
    pub async fn withdraw_wxhopr(&self, safe_address: Address, amount: HoprBalance) -> Result<()> {
        self.connector
            .withdraw(amount, &safe_address)
            .await?
            .await?;
        Ok(())
    }

    pub async fn ticket_stats(&self) -> Result<TicketStats> {
        read_ticket_stats(&self.connector).await
    }

    pub async fn max_fee_per_gas(&self) -> Result<u128> {
        query_max_fee_per_gas(self.connector.client()).await
    }

    pub async fn compute_costs_to_start(&self) -> Result<crate::strategy::StartupCosts> {
        let me = self.chain_key.public().to_address();
        let safe_deployed = self.retrieve_safe().await?.is_some();
        let bound = !self
            .connector
            .client()
            .query_accounts(AccountSelector::Address(me.into()))
            .await?
            .is_empty();
        crate::strategy::compute_costs_given_binding(self.connector.as_ref(), bound, safe_deployed)
            .await
    }

    pub async fn balances(&self) -> Result<(HoprBalance, XDaiBalance)> {
        let me = self.chain_key.public().to_address();
        let hopr: HoprBalance = ChainValues::balance(&self.connector, me).await?;
        let xdai: XDaiBalance = ChainValues::balance(&self.connector, me).await?;
        Ok((hopr, xdai))
    }

    pub async fn wxhopr_balance(&self, address: Address) -> Result<HoprBalance> {
        Ok(ChainValues::balance(&self.connector, address).await?)
    }
}

#[async_trait::async_trait]
impl<C> IncentiveOperations for SafelessInteractor<C>
where
    C: BlokliSubscriptionClient
        + BlokliQueryClient
        + BlokliTransactionClient
        + Send
        + Sync
        + 'static,
{
    async fn retrieve_safe(&self) -> Result<Option<SafeModuleDeploymentResult>> {
        SafelessInteractor::retrieve_safe(self).await
    }

    async fn deploy_safe(&self, token_amount: HoprBalance) -> Result<SafeModuleDeploymentResult> {
        SafelessInteractor::deploy_safe(self, token_amount).await
    }

    async fn ticket_stats(&self) -> Result<TicketStats> {
        SafelessInteractor::ticket_stats(self).await
    }

    async fn max_fee_per_gas(&self) -> Result<u128> {
        SafelessInteractor::max_fee_per_gas(self).await
    }

    async fn compute_costs_to_start(&self) -> Result<crate::strategy::StartupCosts> {
        SafelessInteractor::compute_costs_to_start(self).await
    }

    async fn balances(&self) -> Result<(HoprBalance, XDaiBalance)> {
        SafelessInteractor::balances(self).await
    }

    async fn wxhopr_balance(&self, address: Address) -> Result<HoprBalance> {
        SafelessInteractor::wxhopr_balance(self, address).await
    }

    async fn withdraw_wxhopr(&self, safe_address: Address, amount: HoprBalance) -> Result<()> {
        SafelessInteractor::withdraw_wxhopr(self, safe_address, amount).await
    }
}

#[derive(Clone, Debug)]
pub struct SafeModuleDeploymentResult {
    pub safe_address: Address,
    pub module_address: Address,
}

#[cfg(test)]
mod tests {
    use super::*;
    use hopr_chain_connector::testing::BlokliTestStateBuilder;

    #[test]
    fn resolve_max_fee_per_gas_prefers_eip1559_value() {
        assert_eq!(
            resolve_max_fee_per_gas(Some("2000000000"), Some("1000000000")),
            2_000_000_000
        );
    }

    #[test]
    fn resolve_max_fee_per_gas_falls_back_to_legacy_gas_price() {
        assert_eq!(
            resolve_max_fee_per_gas(None, Some("1500000000")),
            1_500_000_000
        );
        // An unparseable EIP-1559 value must not shadow a usable legacy one.
        assert_eq!(
            resolve_max_fee_per_gas(Some(""), Some("1500000000")),
            1_500_000_000
        );
    }

    #[test]
    fn resolve_max_fee_per_gas_falls_back_to_default() {
        // Neither reported, and unparseable values (which must not be treated as
        // a free chain) both land on the connector's own default.
        assert_eq!(resolve_max_fee_per_gas(None, None), DEFAULT_MAX_FEE_PER_GAS);
        assert_eq!(
            resolve_max_fee_per_gas(Some("not a number"), None),
            DEFAULT_MAX_FEE_PER_GAS
        );
    }

    #[test]
    fn ticket_stats_fields_accessible() {
        let stats = TicketStats {
            ticket_price: Balance::<WxHOPR>::zero(),
            winning_probability: WinningProbability::default(),
        };
        let _ = stats.ticket_price;
        let _ = stats.winning_probability;
    }

    #[test]
    fn winning_probability_as_f64_in_range() {
        let prob = WinningProbability::default();
        let f = prob.as_f64();
        assert!((0.0..=1.0).contains(&f));
    }

    #[test]
    fn safe_module_deployment_result_is_clone() {
        let r = SafeModuleDeploymentResult {
            safe_address: Address::default(),
            module_address: Address::default(),
        };
        let _ = r.clone();
    }

    fn placeholder_module_addr() -> Address {
        [0x11u8; 20].into()
    }

    fn build_test_client(
        node: Address,
        node_wxhopr: HoprBalance,
        recipient: Address,
    ) -> hopr_chain_connector::testing::BlokliTestClient<
        hopr_chain_connector::testing::FullStateEmulator,
    > {
        BlokliTestStateBuilder::default()
            .with_balances([(node, node_wxhopr)])
            .with_balances([(node, XDaiBalance::new_base(10))])
            .with_balances([(recipient, HoprBalance::zero())])
            .with_balances([(recipient, XDaiBalance::zero())])
            .with_hopr_network_chain_info("anvil-localhost")
            .build_dynamic_client(placeholder_module_addr())
    }

    #[tokio::test]
    async fn withdraw_wxhopr_succeeds_with_sufficient_balance() -> anyhow::Result<()> {
        let chain_key = ChainKeypair::random();
        let me = chain_key.public().to_address();
        let recipient: Address = [0x22u8; 20].into();

        let client = build_test_client(me, HoprBalance::new_base(1000), recipient);
        let interactor = SafelessInteractor::new_with_client(client, &chain_key, None).await?;

        interactor
            .withdraw_wxhopr(recipient, HoprBalance::new_base(10))
            .await?;

        Ok(())
    }

    #[tokio::test]
    async fn wxhopr_balance_reads_another_address() -> anyhow::Result<()> {
        let chain_key = ChainKeypair::random();
        let me = chain_key.public().to_address();
        let safe: Address = [0x22u8; 20].into();

        let client = build_test_client(me, HoprBalance::new_base(1000), safe);
        let interactor = SafelessInteractor::new_with_client(client, &chain_key, None).await?;
        assert_eq!(interactor.wxhopr_balance(safe).await?, HoprBalance::zero());

        interactor
            .withdraw_wxhopr(safe, HoprBalance::new_base(10))
            .await?;

        assert_eq!(
            interactor.wxhopr_balance(safe).await?,
            HoprBalance::new_base(10)
        );
        Ok(())
    }

    #[tokio::test]
    async fn withdraw_wxhopr_fails_with_insufficient_balance() -> anyhow::Result<()> {
        let chain_key = ChainKeypair::random();
        let me = chain_key.public().to_address();
        let recipient: Address = [0x22u8; 20].into();

        let client = build_test_client(me, HoprBalance::new_base(1), recipient);
        let interactor = SafelessInteractor::new_with_client(client, &chain_key, None).await?;

        let err = interactor
            .withdraw_wxhopr(recipient, HoprBalance::new_base(10))
            .await
            .expect_err("expected withdrawal to fail with insufficient balance");
        let crate::errors::EdgliError::Connector(connector_err) = &err else {
            panic!("expected ConnectorError, got: {err:#}");
        };
        assert!(
            connector_err.as_transaction_rejection_error().is_some(),
            "expected tx-rejection error from chain emulator, got: {connector_err:?}"
        );

        Ok(())
    }

    #[tokio::test]
    async fn compute_costs_to_start_charges_fee_when_key_not_bound() -> anyhow::Result<()> {
        let chain_key = ChainKeypair::random();
        let me = chain_key.public().to_address();
        let recipient: Address = [0x22u8; 20].into();

        let client = build_test_client(me, HoprBalance::new_base(100), recipient);
        let interactor = SafelessInteractor::new_with_client(client, &chain_key, None).await?;

        let costs = interactor.compute_costs_to_start().await?;
        assert_eq!(
            costs.fee_to_start,
            "0.01 wxHOPR".parse::<HoprBalance>().unwrap()
        );
        // No Safe and no key binding yet: deploy + register + announce.
        assert_eq!(costs.txs_to_start, 3);

        Ok(())
    }

    #[tokio::test]
    async fn compute_costs_to_start_is_zero_once_key_is_bound() -> anyhow::Result<()> {
        let chain_key = ChainKeypair::random();
        let me = chain_key.public().to_address();

        let client = BlokliTestStateBuilder::default()
            .with_generated_accounts(
                &[&me],
                false,
                XDaiBalance::new_base(10),
                HoprBalance::new_base(100),
            )
            .with_hopr_network_chain_info("anvil-localhost")
            .build_dynamic_client(placeholder_module_addr());
        let interactor = SafelessInteractor::new_with_client(client, &chain_key, None).await?;

        let costs = interactor.compute_costs_to_start().await?;
        assert_eq!(costs.fee_to_start, HoprBalance::zero());
        // Bound key implies registration and announcement are done.
        assert_eq!(costs.txs_to_start, 0);

        Ok(())
    }

    #[tokio::test]
    async fn new_with_client_returns_without_connecting() -> anyhow::Result<()> {
        let chain_key = ChainKeypair::random();
        let me = chain_key.public().to_address();
        let recipient: Address = [0x22u8; 20].into();

        let client = build_test_client(me, HoprBalance::new_base(100), recipient);
        let interactor = SafelessInteractor::new_with_client(client, &chain_key, None).await?;

        assert!(!interactor.connector.is_connected());
        interactor
            .withdraw_wxhopr(recipient, HoprBalance::new_base(1))
            .await?;
        assert!(interactor.retrieve_safe().await?.is_none());

        Ok(())
    }

    #[tokio::test]
    async fn retrieve_safe_finds_a_safe_the_node_is_registered_in_but_does_not_own()
    -> anyhow::Result<()> {
        let chain_key = ChainKeypair::random();
        let me = chain_key.public().to_address();
        let owner: Address = [0x33u8; 20].into();
        let shared = hopr_lib::api::chain::DeployedSafe {
            address: [0x44u8; 20].into(),
            owners: vec![owner],
            module: placeholder_module_addr(),
            registered_nodes: vec![me],
            deployer: owner,
        };

        let client = BlokliTestStateBuilder::default()
            .with_balances([(me, XDaiBalance::new_base(10))])
            .with_deployed_safes([shared.clone()])
            .with_hopr_network_chain_info("anvil-localhost")
            .build_dynamic_client(placeholder_module_addr());
        let interactor = SafelessInteractor::new_with_client(client, &chain_key, None).await?;

        let found = interactor
            .retrieve_safe()
            .await?
            .expect("shared safe found");
        assert_eq!(found.safe_address, shared.address);
        assert_eq!(found.module_address, shared.module);
        // deploy_safe reuses it instead of deploying a new one
        let deployed = interactor.deploy_safe(HoprBalance::zero()).await?;
        assert_eq!(deployed.safe_address, shared.address);

        Ok(())
    }
}
