//! Shares the Safe between strategies by shaping what each one sees of the chain.
//!
//! Each strategy assumes the whole Safe is its own. The channel-lifecycle strategy runs on a
//! [`PolicyNode`], which hides a [`SafeReserve`] from it; the PIX strategy runs on the plain node,
//! so its pool refill has first claim on that part.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures::FutureExt;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use hopr_lib::api::chain::{
    AccountEntry, AccountSelector, AnnouncementError, ChainEvent, ChainEvents, ChainInfo,
    ChainKeyOperations, ChainReadAccountOperations, ChainReadChannelOperations,
    ChainReadSafeOperations, ChainReadServiceOperations, ChainReadTicketOperations, ChainReceipt,
    ChainValues, ChainWriteAccountOperations, ChainWriteChannelOperations,
    ChainWriteSafeOperations, ChainWriteServiceOperations, ChainWriteTicketOperations,
    ChannelEntry, ChannelId, ChannelSelector, DeployedSafe, DomainSeparators, HoprChainApi,
    Multiaddr, RedeemableTicket, RedemptionStats, SafeRegistrationError, SafeSelector,
    ServiceEntry, ServiceMetadata, ServiceRegistryConfig, ServiceSelector, ServiceType,
    ServiceTypeConfig, StateSyncOptions, SubmissionFailure, TicketRedeemError, VerifiedTicket,
    WinningProbability,
};
use hopr_lib::api::node::{
    ActionableEvent, ActionableEventDiscriminant, ActionableEventSource, ComponentStatus,
    ComponentStatusReporter, EventWaitResult, HasChainApi, HasGraphView, HasNetworkView,
    NodeOnchainIdentity, PacketTransport,
};
use hopr_lib::api::types::chain::prelude::Erc777Payload;
use hopr_lib::api::types::crypto::prelude::{ChainKeypair, OffchainKeypair, OffchainPublicKey};
use hopr_lib::api::types::primitive::prelude::{Address, Balance, Currency, HoprBalance, WxHOPR};
use tokio::sync::watch;

use crate::reclaim::LifecycleMode;

/// The Safe wxHOPR held back from the channel-lifecycle strategy for the next PIX pool refill.
///
/// Clones share one value. Zero by default, which leaves the strategy the whole Safe.
#[derive(Clone, Debug, Default)]
pub struct SafeReserve(Arc<Mutex<HoprBalance>>);

impl SafeReserve {
    pub fn get(&self) -> HoprBalance {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg_attr(
        not(feature = "pix-curvy"),
        allow(dead_code, reason = "only a Curvy PIX pool claims a reserve")
    )]
    pub(crate) fn set(&self, reserved: HoprBalance) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = reserved;
    }
}

/// Stops every new channel open, top-up and close while set: the embedder has no data funds left to spend.
///
/// Clones share one flag. Unset by default.
#[derive(Clone, Debug, Default)]
pub struct ChannelFreeze(Arc<std::sync::atomic::AtomicBool>);

impl ChannelFreeze {
    pub fn get(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn set(&self, frozen: bool) {
        if self.0.swap(frozen, std::sync::atomic::Ordering::Relaxed) != frozen {
            tracing::info!(frozen, "channel changes frozen by the embedder");
        }
    }
}

/// A channel write the policy did not let through.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct Refused(&'static str);

const SAFE_RESERVED: &str = "the Safe's wxHOPR is reserved for the PIX pool refill";
const CHANNELS_FROZEN: &str = "channel changes are frozen";

impl From<Refused> for hopr_chain_connector::errors::ConnectorError {
    fn from(refused: Refused) -> Self {
        Self::InvalidState(refused.0)
    }
}

#[cfg(feature = "pix-curvy")]
const MODE_REFRESH: Duration = Duration::from_secs(15);

/// Keeps `reserve` at [`reserve_for`](crate::reclaim::reserve_for) and `mode` at
/// [`next_mode`](crate::reclaim::next_mode) for what `safe_view` reports; closes nothing new
/// before `warm_after` or without `pool_below_top_up`, nothing at all without `reclaim`, and
/// changes nothing while `freeze` is set. Never completes.
#[cfg(feature = "pix-curvy")]
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_safe_policy<V, VFut, VErr, P, PFut, PErr>(
    safe_view: V,
    pool_below_top_up: P,
    top_up: HoprBalance,
    reclaim: bool,
    warm_after: Duration,
    reserve: SafeReserve,
    freeze: ChannelFreeze,
    mode: watch::Sender<LifecycleMode>,
) -> impl Future<Output = ()>
where
    V: Fn() -> VFut,
    VFut: Future<Output = Result<crate::reclaim::SafeView, VErr>>,
    VErr: std::fmt::Display,
    P: Fn() -> PFut,
    PFut: Future<Output = Result<bool, PErr>>,
    PErr: std::fmt::Display,
{
    use crate::reclaim::{next_mode, reclaim_floor, reserve_for};

    // The channel strategy reads the Safe as soon as it starts, before the first view.
    reserve.set(top_up);
    async move {
        let started = tokio::time::Instant::now();
        let mut ticks = tokio::time::interval(MODE_REFRESH);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            if freeze.get() {
                continue;
            }
            let view = match safe_view().await {
                Ok(view) => view,
                Err(error) => {
                    tracing::debug!(%error, "Safe or channels unreadable; channel mode unchanged");
                    continue;
                }
            };
            let pool_below_top_up = match pool_below_top_up().await {
                Ok(below) => below,
                Err(error) => {
                    tracing::debug!(%error, "PIX pool balance unreadable; channel mode unchanged");
                    continue;
                }
            };
            let warm = started.elapsed() >= warm_after;
            let floor = reclaim
                .then(|| reclaim_floor(&view, pool_below_top_up, warm))
                .flatten();
            let current = *mode.borrow();
            let next = next_mode(current, top_up, &view, floor);
            let reserved = reserve_for(&view, top_up);
            let outside_pool = view.data_funds_outside_pool();
            if reserve.get() != reserved {
                tracing::info!(
                    %outside_pool, %reserved, open = view.open.len(),
                    "Safe reserve for the PIX pool refill changed"
                );
                reserve.set(reserved);
            }
            if next == current {
                continue;
            }
            tracing::info!(
                %outside_pool, safe = %view.safe, closing = %view.closing, open = view.open.len(),
                %top_up, pool_below_top_up, ?current, ?next,
                "channel mode changed for the PIX pool refill"
            );
            mode.send_replace(next);
        }
    }
}

/// What buys no data, for [`read_safe_view`].
#[cfg(feature = "pix-curvy")]
#[derive(Clone, Debug)]
pub(crate) struct KeptFromData {
    pub funding: hopr_strategy::channel_lifecycle::FundingConfig,
    pub min_open_channels: usize,
    pub top_up: HoprBalance,
    pub multiplier: f64,
    /// Not kept: the pool balance below which a refill is due.
    pub refill_floor: HoprBalance,
}

/// What `safe`, `chain`'s node and its outgoing channels hold, and the share `kept` buys no data with.
#[cfg(feature = "pix-curvy")]
pub(crate) async fn read_safe_view<C>(
    chain: &C,
    safe: Address,
    kept: &KeptFromData,
) -> Result<crate::reclaim::SafeView, C::ChainError>
where
    C: HoprChainApi + Sync,
{
    use futures::StreamExt;
    use hopr_lib::api::chain::ChannelStatusDiscriminants;
    use hopr_lib::api::types::internal::channels::ChannelStatus;

    let balance: HoprBalance = chain.balance(safe).await?;
    let node: HoprBalance = chain.balance(*chain.me()).await?;
    let ticket_price = chain.minimum_ticket_price().await?;
    let win_prob = chain.minimum_incoming_ticket_win_prob().await?;
    let selector = ChannelSelector::default()
        .with_source(*chain.me())
        .with_allowed_states(&[
            ChannelStatusDiscriminants::Open,
            ChannelStatusDiscriminants::PendingToClose,
        ]);
    let channels: Vec<ChannelEntry> = chain.stream_channels(selector)?.collect().await;

    let mut view = crate::reclaim::SafeView {
        safe: balance,
        node,
        kept_from_data: crate::strategy::funds_kept_from_data(
            &kept.funding,
            kept.min_open_channels,
            ticket_price,
            win_prob.as_f64(),
            kept.top_up,
            kept.multiplier,
        ),
        refill_floor: kept.refill_floor,
        ..Default::default()
    };
    for channel in channels {
        match channel.status {
            ChannelStatus::Open => view.open.push(channel.balance),
            _ => view.closing += channel.balance,
        }
    }
    Ok(view)
}

#[derive(Clone, Copy, Debug, Default)]
struct Pending {
    writes: usize,
    spend: HoprBalance,
}

/// The channel writes sent through a [`PolicyChain`] and not yet confirmed or failed.
#[derive(Clone, Debug)]
pub(crate) struct ChannelWrites {
    pending: Arc<watch::Sender<Pending>>,
    admitting: Arc<tokio::sync::Mutex<()>>,
}

impl Default for ChannelWrites {
    fn default() -> Self {
        Self {
            pending: Arc::new(watch::Sender::new(Pending::default())),
            admitting: Arc::default(),
        }
    }
}

impl ChannelWrites {
    fn begin(&self, spend: HoprBalance) -> ChannelWrite {
        self.pending.send_modify(|pending| {
            pending.writes += 1;
            pending.spend += spend;
        });
        ChannelWrite {
            pending: Arc::clone(&self.pending),
            spend,
        }
    }

    /// Resolves once nothing is awaiting confirmation: the chain then shows every write sent.
    pub(crate) async fn settled(&self) {
        let _ = self
            .pending
            .subscribe()
            .wait_for(|pending| pending.writes == 0)
            .await;
    }
}

/// Counts as pending until dropped.
struct ChannelWrite {
    pending: Arc<watch::Sender<Pending>>,
    spend: HoprBalance,
}

impl ChannelWrite {
    fn until<'a, T: Send + 'a>(self, confirmation: BoxFuture<'a, T>) -> BoxFuture<'a, T> {
        async move {
            let _pending = self;
            confirmation.await
        }
        .boxed()
    }
}

impl Drop for ChannelWrite {
    fn drop(&mut self) {
        self.pending.send_modify(|pending| {
            pending.writes -= 1;
            pending.spend -= self.spend;
        });
    }
}

/// A chain API that hides `reserve` of the Safe's wxHOPR and refuses to spend it; while `mode`
/// reclaims channels the Safe reads as empty and nothing is spent, and while `freeze` is set no
/// channel is opened, funded or newly closed.
#[derive(Clone)]
pub(crate) struct PolicyChain<C> {
    inner: C,
    safe: Address,
    reserve: SafeReserve,
    freeze: ChannelFreeze,
    mode: watch::Receiver<LifecycleMode>,
    writes: ChannelWrites,
}

impl<C> PolicyChain<C> {
    pub(crate) fn new(
        inner: C,
        safe: Address,
        reserve: SafeReserve,
        freeze: ChannelFreeze,
        mode: watch::Receiver<LifecycleMode>,
    ) -> Self {
        Self {
            inner,
            safe,
            reserve,
            freeze,
            mode,
            writes: ChannelWrites::default(),
        }
    }

    fn reclaiming(&self) -> bool {
        *self.mode.borrow() != LifecycleMode::Normal
    }
}

impl<C> PolicyChain<C>
where
    C: HoprChainApi + Send + Sync,
    C::ChainError: From<Refused>,
{
    // One at a time, counting spends not yet confirmed: the Safe doesn't show those.
    async fn admit_spend(&self, amount: HoprBalance) -> Result<ChannelWrite, C::ChainError> {
        let _admitting = self.writes.admitting.lock().await;
        if self.freeze.get() {
            tracing::debug!(%amount, "{CHANNELS_FROZEN}: channel spend refused");
            return Err(Refused(CHANNELS_FROZEN).into());
        }
        if self.reclaiming() {
            tracing::debug!(%amount, "{SAFE_RESERVED}: channels are being closed for it");
            return Err(Refused(SAFE_RESERVED).into());
        }
        if !self.reserve.get().is_zero() {
            let safe: HoprBalance = self.inner.balance(self.safe).await?;
            // Read after the Safe: both may have changed since the strategy read its balance.
            let reserved = self.reserve.get();
            let pending = self.writes.pending.borrow().spend;
            if safe < reserved + pending + amount {
                tracing::debug!(
                    %safe, %reserved, %pending, %amount,
                    "{SAFE_RESERVED}: channel spend refused"
                );
                return Err(Refused(SAFE_RESERVED).into());
            }
        }
        Ok(self.writes.begin(amount))
    }
}

impl<C: ComponentStatusReporter> ComponentStatusReporter for PolicyChain<C> {
    fn component_status(&self) -> ComponentStatus {
        self.inner.component_status()
    }
}

#[async_trait::async_trait]
impl<C> ChainValues for PolicyChain<C>
where
    C: HoprChainApi + Send + Sync,
{
    type Error = C::ChainError;

    async fn balance<Cur: Currency, A: Into<Address> + Send>(
        &self,
        address: A,
    ) -> Result<Balance<Cur>, Self::Error> {
        let address = address.into();
        let balance: Balance<Cur> = self.inner.balance(address).await?;
        if address == self.safe && Cur::is::<WxHOPR>() {
            if self.reclaiming() {
                return Ok(Balance::zero());
            }
            return Ok(balance - self.reserve.get().amount());
        }
        Ok(balance)
    }

    async fn domain_separators(&self) -> Result<DomainSeparators, Self::Error> {
        self.inner.domain_separators().await
    }

    async fn minimum_incoming_ticket_win_prob(&self) -> Result<WinningProbability, Self::Error> {
        self.inner.minimum_incoming_ticket_win_prob().await
    }

    async fn minimum_ticket_price(&self) -> Result<HoprBalance, Self::Error> {
        self.inner.minimum_ticket_price().await
    }

    async fn key_binding_fee(&self) -> Result<HoprBalance, Self::Error> {
        self.inner.key_binding_fee().await
    }

    async fn channel_closure_notice_period(&self) -> Result<Duration, Self::Error> {
        self.inner.channel_closure_notice_period().await
    }

    async fn chain_info(&self) -> Result<ChainInfo, Self::Error> {
        self.inner.chain_info().await
    }

    async fn redemption_stats<A: Into<Address> + Send>(
        &self,
        safe_addr: A,
    ) -> Result<RedemptionStats, Self::Error> {
        self.inner.redemption_stats(safe_addr).await
    }

    async fn typical_resolution_time(&self) -> Result<Duration, Self::Error> {
        self.inner.typical_resolution_time().await
    }
}

#[async_trait::async_trait]
impl<C> ChainWriteChannelOperations for PolicyChain<C>
where
    C: HoprChainApi + Send + Sync,
    C::ChainError: From<Refused>,
{
    type Error = C::ChainError;

    async fn open_channel<'a>(
        &'a self,
        dst: &'a Address,
        amount: HoprBalance,
    ) -> Result<BoxFuture<'a, Result<ChainReceipt, Self::Error>>, Self::Error> {
        let write = self.admit_spend(amount).await?;
        Ok(write.until(self.inner.open_channel(dst, amount).await?))
    }

    async fn fund_channel<'a>(
        &'a self,
        channel_id: &'a ChannelId,
        amount: HoprBalance,
    ) -> Result<BoxFuture<'a, Result<ChainReceipt, Self::Error>>, Self::Error> {
        let write = self.admit_spend(amount).await?;
        Ok(write.until(self.inner.fund_channel(channel_id, amount).await?))
    }

    async fn close_channel<'a>(
        &'a self,
        channel_id: &'a ChannelId,
    ) -> Result<BoxFuture<'a, Result<ChainReceipt, Self::Error>>, Self::Error> {
        // A channel already closing only returns its stake to the Safe.
        let still_open = || {
            use hopr_lib::api::types::internal::channels::ChannelStatus;
            let channel = self.inner.channel_by_id(channel_id).ok().flatten();
            channel.is_none_or(|channel| channel.status == ChannelStatus::Open)
        };
        if self.freeze.get() && still_open() {
            tracing::debug!(%channel_id, "{CHANNELS_FROZEN}: channel close refused");
            return Err(Refused(CHANNELS_FROZEN).into());
        }
        let write = self.writes.begin(HoprBalance::zero());
        Ok(write.until(self.inner.close_channel(channel_id).await?))
    }
}

impl<C> ChainReadChannelOperations for PolicyChain<C>
where
    C: HoprChainApi,
{
    type Error = C::ChainError;

    fn me(&self) -> &Address {
        self.inner.me()
    }

    fn channel_by_parties(
        &self,
        src: &Address,
        dst: &Address,
    ) -> Result<Option<ChannelEntry>, Self::Error> {
        self.inner.channel_by_parties(src, dst)
    }

    fn channel_by_id(&self, channel_id: &ChannelId) -> Result<Option<ChannelEntry>, Self::Error> {
        self.inner.channel_by_id(channel_id)
    }

    fn stream_channels<'a>(
        &'a self,
        selector: ChannelSelector,
    ) -> Result<BoxStream<'a, ChannelEntry>, Self::Error> {
        self.inner.stream_channels(selector)
    }
}

#[async_trait::async_trait]
impl<C> ChainReadSafeOperations for PolicyChain<C>
where
    C: HoprChainApi + Send + Sync,
{
    type Error = C::ChainError;

    async fn safe_allowance<Cur: Currency, A: Into<Address> + Send>(
        &self,
        safe_address: A,
    ) -> Result<Balance<Cur>, Self::Error> {
        self.inner.safe_allowance(safe_address).await
    }

    async fn safe_info(&self, selector: SafeSelector) -> Result<Option<DeployedSafe>, Self::Error> {
        self.inner.safe_info(selector).await
    }

    async fn await_safe_deployment(
        &self,
        selector: SafeSelector,
        timeout: Duration,
    ) -> Result<DeployedSafe, Self::Error> {
        self.inner.await_safe_deployment(selector, timeout).await
    }

    async fn predict_module_address(
        &self,
        nonce: u64,
        owner: &Address,
        safe_address: &Address,
    ) -> Result<Address, Self::Error> {
        self.inner
            .predict_module_address(nonce, owner, safe_address)
            .await
    }
}

#[async_trait::async_trait]
impl<C> ChainWriteSafeOperations for PolicyChain<C>
where
    C: HoprChainApi + Send + Sync,
{
    type Error = C::ChainError;

    async fn deploy_safe<'a>(
        &'a self,
        balance: HoprBalance,
    ) -> Result<BoxFuture<'a, Result<ChainReceipt, Self::Error>>, Self::Error> {
        self.inner.deploy_safe(balance).await
    }
}

#[async_trait::async_trait]
impl<C> ChainReadAccountOperations for PolicyChain<C>
where
    C: HoprChainApi + Send + Sync,
{
    type Error = C::ChainError;

    fn stream_accounts<'a>(
        &'a self,
        selector: AccountSelector,
    ) -> Result<BoxStream<'a, AccountEntry>, Self::Error> {
        self.inner.stream_accounts(selector)
    }

    async fn count_accounts(&self, selector: AccountSelector) -> Result<usize, Self::Error> {
        self.inner.count_accounts(selector).await
    }

    async fn await_key_binding(
        &self,
        offchain_key: &OffchainPublicKey,
        timeout: Duration,
    ) -> Result<AccountEntry, Self::Error> {
        self.inner.await_key_binding(offchain_key, timeout).await
    }
}

#[async_trait::async_trait]
impl<C> ChainWriteAccountOperations for PolicyChain<C>
where
    C: HoprChainApi + Send + Sync,
{
    type Error = C::ChainError;

    fn submission_failure(&self, error: &Self::Error) -> SubmissionFailure {
        self.inner.submission_failure(error)
    }

    async fn announce(
        &self,
        multiaddrs: &[Multiaddr],
        key: &OffchainKeypair,
    ) -> Result<BoxFuture<'life0, Result<ChainReceipt, Self::Error>>, AnnouncementError<Self::Error>>
    {
        self.inner.announce(multiaddrs, key).await
    }

    async fn withdraw<Cur: Currency + Send>(
        &self,
        balance: Balance<Cur>,
        recipient: &Address,
    ) -> Result<BoxFuture<'life0, Result<ChainReceipt, Self::Error>>, Self::Error> {
        self.inner.withdraw(balance, recipient).await
    }

    async fn send_erc777(
        &self,
        balance: HoprBalance,
        recipient: &Address,
        payload: &Erc777Payload,
    ) -> Result<BoxFuture<'life0, Result<ChainReceipt, Self::Error>>, Self::Error> {
        self.inner.send_erc777(balance, recipient, payload).await
    }

    async fn withdraw_from_signer<Cur: Currency + Send>(
        &self,
        signer: &ChainKeypair,
        balance: Balance<Cur>,
        recipient: &Address,
    ) -> Result<BoxFuture<'life0, Result<ChainReceipt, Self::Error>>, Self::Error> {
        self.inner
            .withdraw_from_signer(signer, balance, recipient)
            .await
    }

    async fn register_safe(
        &self,
        safe_address: &Address,
    ) -> Result<
        BoxFuture<'life0, Result<ChainReceipt, Self::Error>>,
        SafeRegistrationError<Self::Error>,
    > {
        self.inner.register_safe(safe_address).await
    }
}

#[async_trait::async_trait]
impl<C> ChainReadServiceOperations for PolicyChain<C>
where
    C: HoprChainApi + Send + Sync,
{
    type Error = C::ChainError;

    fn stream_services<'a>(
        &'a self,
        selector: ServiceSelector,
    ) -> Result<BoxStream<'a, ServiceEntry>, Self::Error> {
        self.inner.stream_services(selector)
    }

    async fn count_services(&self, selector: ServiceSelector) -> Result<usize, Self::Error> {
        self.inner.count_services(selector).await
    }

    async fn get_service_type_config(
        &self,
        service_type: ServiceType,
    ) -> Result<Option<ServiceTypeConfig>, Self::Error> {
        self.inner.get_service_type_config(service_type).await
    }

    async fn get_service_registry_config(&self) -> Result<ServiceRegistryConfig, Self::Error> {
        self.inner.get_service_registry_config().await
    }
}

#[async_trait::async_trait]
impl<C> ChainWriteServiceOperations for PolicyChain<C>
where
    C: HoprChainApi + Send + Sync,
{
    type Error = C::ChainError;

    async fn register_service<'a>(
        &'a self,
        service_type: ServiceType,
        metadata: ServiceMetadata,
    ) -> Result<BoxFuture<'a, Result<ChainReceipt, Self::Error>>, Self::Error> {
        self.inner.register_service(service_type, metadata).await
    }

    async fn update_service<'a>(
        &'a self,
        service_type: ServiceType,
        metadata: ServiceMetadata,
    ) -> Result<BoxFuture<'a, Result<ChainReceipt, Self::Error>>, Self::Error> {
        self.inner.update_service(service_type, metadata).await
    }

    async fn deregister_service<'a>(
        &'a self,
        service_type: ServiceType,
    ) -> Result<BoxFuture<'a, Result<ChainReceipt, Self::Error>>, Self::Error> {
        self.inner.deregister_service(service_type).await
    }
}

impl<C> ChainEvents for PolicyChain<C>
where
    C: HoprChainApi,
{
    type Error = C::ChainError;

    fn subscribe(
        &self,
    ) -> Result<impl futures::Stream<Item = ChainEvent> + Send + 'static, Self::Error> {
        self.inner.subscribe()
    }

    fn subscribe_with_state_sync<I: IntoIterator<Item = StateSyncOptions>>(
        &self,
        options: I,
    ) -> Result<impl futures::Stream<Item = ChainEvent> + Send + 'static, Self::Error> {
        self.inner.subscribe_with_state_sync(options)
    }
}

impl<C> ChainKeyOperations for PolicyChain<C>
where
    C: HoprChainApi,
{
    type Error = C::ChainError;
    type Mapper = <C as ChainKeyOperations>::Mapper;

    fn chain_key_to_packet_key(
        &self,
        chain: &Address,
    ) -> Result<Option<OffchainPublicKey>, Self::Error> {
        self.inner.chain_key_to_packet_key(chain)
    }

    fn packet_key_to_chain_key(
        &self,
        packet: &OffchainPublicKey,
    ) -> Result<Option<Address>, Self::Error> {
        self.inner.packet_key_to_chain_key(packet)
    }

    fn key_id_mapper_ref(&self) -> &Self::Mapper {
        self.inner.key_id_mapper_ref()
    }
}

impl<C> ChainReadTicketOperations for PolicyChain<C>
where
    C: HoprChainApi,
{
    type Error = C::ChainError;

    fn incoming_ticket_values(&self) -> Result<(WinningProbability, HoprBalance), Self::Error> {
        self.inner.incoming_ticket_values()
    }

    fn outgoing_ticket_values(
        &self,
        configured_wp: Option<WinningProbability>,
        configured_price: Option<HoprBalance>,
    ) -> Result<(WinningProbability, HoprBalance), Self::Error> {
        self.inner
            .outgoing_ticket_values(configured_wp, configured_price)
    }
}

#[async_trait::async_trait]
impl<C> ChainWriteTicketOperations for PolicyChain<C>
where
    C: HoprChainApi + Send + Sync,
{
    type Error = C::ChainError;

    async fn redeem_ticket<'a>(
        &'a self,
        ticket: RedeemableTicket,
    ) -> Result<
        BoxFuture<'a, Result<(VerifiedTicket, ChainReceipt), TicketRedeemError<Self::Error>>>,
        TicketRedeemError<Self::Error>,
    > {
        self.inner.redeem_ticket(ticket).await
    }
}

/// A node whose chain is a [`PolicyChain`] over the node's own; everything else is the node's.
pub(crate) struct PolicyNode<N: HasChainApi> {
    node: Arc<N>,
    chain: PolicyChain<N::ChainApi>,
}

impl<N: HasChainApi> PolicyNode<N> {
    pub(crate) fn new(
        node: Arc<N>,
        reserve: SafeReserve,
        freeze: ChannelFreeze,
        mode: watch::Receiver<LifecycleMode>,
    ) -> Self {
        let chain = PolicyChain::new(
            node.chain_api().clone(),
            node.identity().safe_address,
            reserve,
            freeze,
            mode,
        );
        Self { node, chain }
    }

    pub(crate) fn channel_writes(&self) -> ChannelWrites {
        self.chain.writes.clone()
    }
}

impl<N> HasChainApi for PolicyNode<N>
where
    N: HasChainApi,
    <N::ChainApi as HoprChainApi>::ChainError: From<Refused>,
{
    type ChainApi = PolicyChain<N::ChainApi>;
    type ChainError = N::ChainError;

    fn identity(&self) -> &NodeOnchainIdentity {
        self.node.identity()
    }

    fn chain_api(&self) -> &Self::ChainApi {
        &self.chain
    }

    fn status(&self) -> ComponentStatus {
        HasChainApi::status(&*self.node)
    }

    fn wait_for_on_chain_event<F>(
        &self,
        predicate: F,
        context: String,
        timeout: Duration,
    ) -> EventWaitResult<<Self::ChainApi as HoprChainApi>::ChainError, Self::ChainError>
    where
        F: Fn(&ChainEvent) -> bool + Send + Sync + 'static,
    {
        self.node
            .wait_for_on_chain_event(predicate, context, timeout)
    }
}

impl<N: HasChainApi + HasNetworkView> HasNetworkView for PolicyNode<N> {
    type NetworkView = N::NetworkView;

    fn network_view(&self) -> &Self::NetworkView {
        self.node.network_view()
    }

    fn status(&self) -> ComponentStatus {
        HasNetworkView::status(&*self.node)
    }
}

impl<N: HasChainApi + HasGraphView> HasGraphView for PolicyNode<N> {
    type Graph = N::Graph;

    fn graph(&self) -> &Self::Graph {
        self.node.graph()
    }

    fn status(&self) -> ComponentStatus {
        HasGraphView::status(&*self.node)
    }
}

impl<N: HasChainApi + ActionableEventSource> ActionableEventSource for PolicyNode<N> {
    fn subscribe_to_actionable_events(
        &self,
        filter: Option<&[ActionableEventDiscriminant]>,
    ) -> Result<BoxStream<'static, ActionableEvent>, String> {
        self.node.subscribe_to_actionable_events(filter)
    }
}

impl<N: HasChainApi + PacketTransport> PacketTransport for PolicyNode<N> {
    fn packet_payload_size() -> usize {
        N::packet_payload_size()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hopr_chain_connector::testing::{
        BlokliTestClient, BlokliTestStateBuilder, FullStateEmulator, TestChainConnector,
        TestConnectorError, create_test_blokli_connector,
    };
    use hopr_lib::api::types::crypto::prelude::Keypair;
    use hopr_lib::api::types::internal::prelude::{AccountType, generate_channel_id};
    use hopr_lib::api::types::primitive::prelude::{XDai, XDaiBalance};

    impl From<Refused> for TestConnectorError {
        fn from(e: Refused) -> Self {
            anyhow::Error::new(e).into()
        }
    }

    const SAFE: [u8; 20] = [0x5a; 20];
    const PEER: [u8; 20] = [0x22; 20];
    const PEER_SAFE: [u8; 20] = [0x2a; 20];
    const OTHER_PEER: [u8; 20] = [0x33; 20];
    const OTHER_PEER_SAFE: [u8; 20] = [0x3a; 20];
    const MODULE: [u8; 20] = [0x11; 20];

    type TestChain = PolicyChain<Arc<TestChainConnector<BlokliTestClient<FullStateEmulator>>>>;

    fn account(chain_addr: Address, safe: [u8; 20], key_id: u32) -> AccountEntry {
        AccountEntry {
            public_key: *OffchainKeypair::random().public(),
            chain_addr,
            entry_type: AccountType::NotAnnounced,
            safe_address: Some(safe.into()),
            key_id: key_id.into(),
        }
    }

    async fn chain_with_safe(
        safe_wxhopr: u64,
        reserved: u64,
    ) -> anyhow::Result<(TestChain, ChannelId)> {
        // A dropped sender leaves the mode at normal.
        let mode = watch::Sender::new(LifecycleMode::Normal).subscribe();
        chain_with_mode(safe_wxhopr, reserved, mode).await
    }

    /// The node's Safe and each peer's hold `safe_wxhopr`.
    async fn chain_with_mode(
        safe_wxhopr: u64,
        reserved: u64,
        mode: watch::Receiver<LifecycleMode>,
    ) -> anyhow::Result<(TestChain, ChannelId)> {
        let key = ChainKeypair::random();
        let me = key.public().to_address();
        let wxhopr = HoprBalance::new_base(safe_wxhopr);
        let xdai = XDaiBalance::new_base(10);
        let client = BlokliTestStateBuilder::default()
            .with_accounts([
                (account(me, SAFE, 1), wxhopr, xdai),
                (account(PEER.into(), PEER_SAFE, 2), wxhopr, xdai),
                (account(OTHER_PEER.into(), OTHER_PEER_SAFE, 3), wxhopr, xdai),
            ])
            .with_balances([(Address::from(SAFE), XDaiBalance::new_base(1))])
            .with_hopr_network_chain_info("anvil-localhost")
            .build_dynamic_client(MODULE.into());
        let connector = create_test_blokli_connector(&key, client, MODULE.into()).await?;
        let reserve = SafeReserve::default();
        reserve.set(HoprBalance::new_base(reserved));
        let chain = PolicyChain::new(
            Arc::new(connector),
            SAFE.into(),
            reserve,
            ChannelFreeze::default(),
            mode,
        );
        Ok((chain, generate_channel_id(&me, &PEER.into())))
    }

    async fn safe_wxhopr(chain: &TestChain) -> anyhow::Result<HoprBalance> {
        Ok(chain.balance(Address::from(SAFE)).await?)
    }

    fn refused<T>(result: Result<T, TestConnectorError>) -> bool {
        refused_as(result, SAFE_RESERVED)
    }

    fn refused_as<T>(result: Result<T, TestConnectorError>, reason: &str) -> bool {
        result.err().is_some_and(|e| e.to_string().contains(reason))
    }

    /// In hundredths of a wxHOPR: a top-up of 35.35 and eight opening stakes of 15 buy no data.
    #[cfg(feature = "pix-curvy")]
    fn safe_view(safe: u64, open: &[u64], closing: u64) -> crate::reclaim::SafeView {
        crate::reclaim::SafeView {
            safe: HoprBalance::new_base(safe),
            open: open.iter().copied().map(HoprBalance::new_base).collect(),
            closing: HoprBalance::new_base(closing),
            kept_from_data: HoprBalance::new_base(3535 + 8 * 1500),
            ..Default::default()
        }
    }

    #[cfg(feature = "pix-curvy")]
    fn top_up() -> HoprBalance {
        HoprBalance::new_base(3535)
    }

    #[cfg(feature = "pix-curvy")]
    struct Policy {
        reserve: SafeReserve,
        freeze: ChannelFreeze,
        modes: tokio::sync::watch::Receiver<crate::reclaim::LifecycleMode>,
        task: tokio::task::JoinHandle<()>,
    }

    /// Runs the policy over `views`, one Safe view per tick it is not frozen on, with the pool
    /// below a top-up throughout.
    #[cfg(feature = "pix-curvy")]
    fn run_policy(
        views: Vec<Result<crate::reclaim::SafeView, &'static str>>,
        reclaim: bool,
        warm_after: Duration,
    ) -> Policy {
        run_policy_with_pool(views, std::iter::repeat(Ok(true)), reclaim, warm_after)
    }

    /// Like [`run_policy`], with one `pool_below_top_up` reading per Safe view read.
    #[cfg(feature = "pix-curvy")]
    fn run_policy_with_pool(
        views: Vec<Result<crate::reclaim::SafeView, &'static str>>,
        pools: impl IntoIterator<Item = Result<bool, &'static str>, IntoIter: Send + 'static>,
        reclaim: bool,
        warm_after: Duration,
    ) -> Policy {
        let reserve = SafeReserve::default();
        let freeze = ChannelFreeze::default();
        let (mode, modes) = tokio::sync::watch::channel(crate::reclaim::LifecycleMode::Normal);
        let views = Mutex::new(views.into_iter());
        let pools = Mutex::new(pools.into_iter());
        let policy = run_safe_policy(
            move || std::future::ready(views.lock().expect("views").next().expect("a read")),
            move || std::future::ready(pools.lock().expect("pools").next().expect("a read")),
            top_up(),
            reclaim,
            warm_after,
            reserve.clone(),
            freeze.clone(),
            mode,
        );
        assert_eq!(
            reserve.get(),
            top_up(),
            "a whole top-up before the first read"
        );
        Policy {
            reserve,
            freeze,
            modes,
            task: tokio::spawn(policy),
        }
    }

    /// Eight channels topped up above their opening stakes and a Safe short of a top-up.
    #[cfg(feature = "pix-curvy")]
    fn data_funds_in_the_channels() -> crate::reclaim::SafeView {
        safe_view(500, &[1900; 8], 0)
    }

    #[cfg(feature = "pix-curvy")]
    #[tokio::test(start_paused = true)]
    async fn a_pool_holding_all_the_data_funds_reserves_and_closes_nothing() {
        // The 2026-12-15 report: 3.51 wxHOPR in the Safe and four channels.
        let policy = run_policy(
            vec![Ok(safe_view(351, &[1250, 1500, 1500, 1500], 0))],
            true,
            Duration::ZERO,
        );
        tokio::time::sleep(MODE_REFRESH / 2).await;
        assert_eq!(policy.reserve.get(), HoprBalance::zero());
        assert_eq!(*policy.modes.borrow(), LifecycleMode::Normal);
        policy.task.abort();
    }

    #[cfg(feature = "pix-curvy")]
    #[tokio::test(start_paused = true)]
    async fn data_funds_outside_the_pool_are_reclaimed_into_a_short_safe() {
        let policy = run_policy(
            vec![
                Ok(data_funds_in_the_channels()),
                Ok(safe_view(500, &[1900; 6], 3800)),
                Err("down"),
                Ok(safe_view(500, &[1500; 6], 3800)),
                Ok(safe_view(4300, &[1500; 6], 0)),
            ],
            true,
            Duration::ZERO,
        );
        tokio::time::sleep(MODE_REFRESH / 2).await;
        assert_eq!(policy.reserve.get(), top_up());
        assert_eq!(
            *policy.modes.borrow(),
            LifecycleMode::Reclaim { keep: 6 },
            "two channels cover the 30.35 the Safe is short of"
        );
        tokio::time::sleep(MODE_REFRESH).await;
        assert_eq!(
            *policy.modes.borrow(),
            LifecycleMode::Reclaim { keep: 6 },
            "the stake is still closing"
        );
        tokio::time::sleep(MODE_REFRESH).await;
        assert_eq!(
            *policy.modes.borrow(),
            LifecycleMode::Reclaim { keep: 6 },
            "a failed read keeps the mode"
        );
        tokio::time::sleep(MODE_REFRESH).await;
        assert_eq!(policy.reserve.get(), HoprBalance::zero());
        assert_eq!(
            *policy.modes.borrow(),
            LifecycleMode::Reclaim { keep: 6 },
            "the pool holds all the data funds, the stake closing is still awaited"
        );
        tokio::time::sleep(MODE_REFRESH).await;
        assert_eq!(*policy.modes.borrow(), LifecycleMode::Normal);
        assert_eq!(
            policy.reserve.get(),
            HoprBalance::zero(),
            "the stake is kept share: it goes back to the channels"
        );
        policy.task.abort();
    }

    #[cfg(feature = "pix-curvy")]
    #[tokio::test(start_paused = true)]
    async fn channels_close_only_once_the_pool_holds_less_than_a_top_up() {
        let policy = run_policy_with_pool(
            vec![Ok(data_funds_in_the_channels()); 3],
            [Ok(false), Err("sealed"), Ok(true)],
            true,
            Duration::ZERO,
        );
        tokio::time::sleep(MODE_REFRESH / 2).await;
        assert_eq!(policy.reserve.get(), top_up());
        assert_eq!(*policy.modes.borrow(), LifecycleMode::Normal);
        tokio::time::sleep(MODE_REFRESH).await;
        assert_eq!(
            *policy.modes.borrow(),
            LifecycleMode::Normal,
            "a failed read keeps the mode"
        );
        tokio::time::sleep(MODE_REFRESH).await;
        assert_eq!(*policy.modes.borrow(), LifecycleMode::Reclaim { keep: 6 });
        policy.task.abort();
    }

    #[cfg(feature = "pix-curvy")]
    #[tokio::test(start_paused = true)]
    async fn a_cold_node_closes_nothing_new() {
        let policy = run_policy(
            vec![
                Ok(data_funds_in_the_channels()),
                Ok(data_funds_in_the_channels()),
            ],
            true,
            MODE_REFRESH,
        );
        tokio::time::sleep(MODE_REFRESH / 2).await;
        assert_eq!(policy.reserve.get(), top_up());
        assert_eq!(*policy.modes.borrow(), LifecycleMode::Normal);
        tokio::time::sleep(MODE_REFRESH).await;
        assert_eq!(*policy.modes.borrow(), LifecycleMode::Reclaim { keep: 6 });
        policy.task.abort();
    }

    #[cfg(feature = "pix-curvy")]
    #[tokio::test(start_paused = true)]
    async fn with_reclaim_off_the_reserve_is_kept_and_nothing_is_closed() {
        let policy = run_policy(
            vec![Ok(data_funds_in_the_channels())],
            false,
            Duration::ZERO,
        );
        tokio::time::sleep(MODE_REFRESH / 2).await;
        assert_eq!(policy.reserve.get(), top_up());
        assert_eq!(*policy.modes.borrow(), LifecycleMode::Normal);
        policy.task.abort();
    }

    #[cfg(feature = "pix-curvy")]
    #[tokio::test(start_paused = true)]
    async fn a_freeze_keeps_the_mode_and_the_reserve() {
        let policy = run_policy(
            vec![
                Ok(data_funds_in_the_channels()),
                Ok(safe_view(4300, &[1500; 6], 0)),
            ],
            true,
            Duration::ZERO,
        );
        tokio::time::sleep(MODE_REFRESH / 2).await;
        assert_eq!(*policy.modes.borrow(), LifecycleMode::Reclaim { keep: 6 });

        policy.freeze.set(true);
        tokio::time::sleep(MODE_REFRESH * 2).await;
        assert_eq!(policy.reserve.get(), top_up());
        assert_eq!(*policy.modes.borrow(), LifecycleMode::Reclaim { keep: 6 });

        policy.freeze.set(false);
        tokio::time::sleep(MODE_REFRESH).await;
        assert_eq!(policy.reserve.get(), HoprBalance::zero());
        assert_eq!(*policy.modes.borrow(), LifecycleMode::Normal);
        policy.task.abort();
    }

    #[cfg(feature = "pix-curvy")]
    #[tokio::test]
    async fn the_safe_view_counts_open_and_closing_outgoing_channels() -> anyhow::Result<()> {
        use hopr_lib::api::types::internal::channels::ChannelStatus;

        let key = ChainKeypair::random();
        let me = key.public().to_address();
        let channel = |src: Address, dst: Address, balance: u32, status| {
            ChannelEntry::builder()
                .between(src, dst)
                .amount(balance)
                .ticket_index(0)
                .status(status)
                .epoch(0)
                .build()
        };
        let closing =
            ChannelStatus::PendingToClose(std::time::SystemTime::now() + Duration::from_secs(600));
        let client = BlokliTestStateBuilder::default()
            .with_accounts([
                (
                    account(me, SAFE, 1),
                    HoprBalance::new_base(40),
                    XDaiBalance::new_base(1),
                ),
                (
                    account(PEER.into(), PEER_SAFE, 2),
                    HoprBalance::zero(),
                    XDaiBalance::new_base(1),
                ),
                (
                    account(OTHER_PEER.into(), OTHER_PEER_SAFE, 3),
                    HoprBalance::zero(),
                    XDaiBalance::new_base(1),
                ),
            ])
            .with_channels([
                channel(me, PEER.into(), 7, ChannelStatus::Open)?,
                channel(me, OTHER_PEER.into(), 3, closing)?,
                channel(PEER.into(), me, 11, ChannelStatus::Open)?,
            ])
            .with_hopr_network_chain_info("anvil-localhost")
            .build_dynamic_client(MODULE.into());
        let connector = create_test_blokli_connector(&key, client, MODULE.into()).await?;

        let kept = KeptFromData {
            funding: Default::default(),
            min_open_channels: 5,
            top_up: HoprBalance::new_base(35),
            multiplier: 1.0,
            refill_floor: HoprBalance::new_base(6),
        };
        let view = read_safe_view(&connector, SAFE.into(), &kept).await?;
        let node: HoprBalance = connector.balance(me).await?;
        assert_eq!(view.node, node);
        assert_eq!(view.refill_floor, kept.refill_floor);
        assert_eq!(
            view.kept_from_data,
            crate::strategy::funds_kept_from_data(
                &kept.funding,
                kept.min_open_channels,
                connector.minimum_ticket_price().await?,
                connector.minimum_incoming_ticket_win_prob().await?.as_f64(),
                kept.top_up,
                kept.multiplier,
            )
        );
        assert!(view.kept_from_data > kept.top_up);
        assert_eq!(view.safe, HoprBalance::new_base(40));
        assert_eq!(view.open, vec![HoprBalance::from(7u32)]);
        assert_eq!(view.closing, HoprBalance::from(3u32));
        Ok(())
    }

    #[tokio::test]
    async fn the_safe_reads_without_the_reserve() -> anyhow::Result<()> {
        let (chain, _) = chain_with_safe(100, 30).await?;
        assert_eq!(safe_wxhopr(&chain).await?, HoprBalance::new_base(70));
        Ok(())
    }

    #[tokio::test]
    async fn a_reserve_above_the_safe_reads_as_an_empty_safe() -> anyhow::Result<()> {
        let (chain, _) = chain_with_safe(100, 150).await?;
        assert_eq!(safe_wxhopr(&chain).await?, HoprBalance::zero());
        Ok(())
    }

    #[tokio::test]
    async fn other_balances_read_unchanged() -> anyhow::Result<()> {
        let (chain, _) = chain_with_safe(100, 30).await?;
        let peer_safe: HoprBalance = chain.balance(Address::from(PEER_SAFE)).await?;
        let safe_xdai: Balance<XDai> = chain.balance(Address::from(SAFE)).await?;
        assert_eq!(peer_safe, HoprBalance::new_base(100));
        assert_eq!(safe_xdai, XDaiBalance::new_base(1));
        Ok(())
    }

    #[tokio::test]
    async fn an_open_into_the_reserve_is_refused() -> anyhow::Result<()> {
        let (chain, _) = chain_with_safe(100, 30).await?;
        let peer = Address::from(PEER);
        assert!(refused(
            chain.open_channel(&peer, HoprBalance::new_base(71)).await
        ));
        assert_eq!(safe_wxhopr(&chain).await?, HoprBalance::new_base(70));
        Ok(())
    }

    #[tokio::test]
    async fn opens_and_top_ups_spend_the_safe_down_to_the_reserve() -> anyhow::Result<()> {
        let (chain, channel) = chain_with_safe(100, 30).await?;
        chain
            .open_channel(&PEER.into(), HoprBalance::new_base(40))
            .await?
            .await?;
        chain
            .fund_channel(&channel, HoprBalance::new_base(30))
            .await?
            .await?;
        assert_eq!(safe_wxhopr(&chain).await?, HoprBalance::zero());

        assert!(refused(
            chain.fund_channel(&channel, HoprBalance::new_base(1)).await
        ));
        Ok(())
    }

    #[tokio::test]
    async fn overlapping_spends_share_what_is_above_the_reserve() -> anyhow::Result<()> {
        let (chain, channel) = chain_with_safe(100, 35).await?;
        let (peer, other) = (Address::from(PEER), Address::from(OTHER_PEER));
        let amount = HoprBalance::new_base(40);

        let (first, second) = futures::join!(
            chain.open_channel(&peer, amount),
            chain.open_channel(&other, amount),
        );
        let second_refused = refused(second);
        assert!(second_refused, "100 − 35 covers one open of 40, not two");
        first?.await?;
        assert_eq!(safe_wxhopr(&chain).await?, HoprBalance::new_base(25));

        // Confirmed, the first open no longer counts twice.
        chain
            .fund_channel(&channel, HoprBalance::new_base(25))
            .await?
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_spend_awaiting_confirmation_counts_without_a_reserve_too() -> anyhow::Result<()> {
        let (chain, _) = chain_with_safe(100, 0).await?;
        let (peer, other) = (Address::from(PEER), Address::from(OTHER_PEER));
        let unconfirmed = chain.open_channel(&peer, HoprBalance::new_base(80)).await?;

        chain.reserve.set(HoprBalance::new_base(35));
        assert!(refused(
            chain.open_channel(&other, HoprBalance::new_base(1)).await
        ));
        unconfirmed.await?;
        Ok(())
    }

    #[tokio::test]
    async fn nothing_is_spent_while_channels_are_reclaimed() -> anyhow::Result<()> {
        let mode = watch::Sender::new(LifecycleMode::Normal);
        let (chain, channel) = chain_with_mode(100, 0, mode.subscribe()).await?;
        chain
            .open_channel(&PEER.into(), HoprBalance::new_base(10))
            .await?
            .await?;

        mode.send_replace(LifecycleMode::Reclaim { keep: 1 });
        assert_eq!(safe_wxhopr(&chain).await?, HoprBalance::zero());
        assert!(refused(
            chain.fund_channel(&channel, HoprBalance::new_base(1)).await
        ));
        let other = Address::from(OTHER_PEER);
        assert!(refused(
            chain.open_channel(&other, HoprBalance::new_base(1)).await
        ));
        chain.close_channel(&channel).await?.await?;

        mode.send_replace(LifecycleMode::Normal);
        assert_eq!(safe_wxhopr(&chain).await?, HoprBalance::new_base(90));
        Ok(())
    }

    #[tokio::test]
    async fn a_freeze_refuses_opens_top_ups_and_new_closes() -> anyhow::Result<()> {
        let (chain, channel) = chain_with_safe(100, 0).await?;
        chain
            .open_channel(&PEER.into(), HoprBalance::new_base(10))
            .await?
            .await?;

        chain.freeze.set(true);
        let frozen = |result| refused_as(result, CHANNELS_FROZEN);
        assert!(frozen(
            chain.fund_channel(&channel, HoprBalance::new_base(1)).await
        ));
        let other = Address::from(OTHER_PEER);
        assert!(frozen(
            chain.open_channel(&other, HoprBalance::new_base(1)).await
        ));
        assert!(frozen(chain.close_channel(&channel).await));
        assert_eq!(safe_wxhopr(&chain).await?, HoprBalance::new_base(90));

        chain.freeze.set(false);
        chain
            .fund_channel(&channel, HoprBalance::new_base(1))
            .await?
            .await?;
        chain.close_channel(&channel).await?.await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_channel_already_closing_is_not_held_by_a_freeze() -> anyhow::Result<()> {
        let (chain, channel) = chain_with_safe(100, 0).await?;
        chain
            .open_channel(&PEER.into(), HoprBalance::new_base(10))
            .await?
            .await?;
        chain.close_channel(&channel).await?.await?;

        chain.freeze.set(true);
        assert!(!refused_as(
            chain.close_channel(&channel).await,
            CHANNELS_FROZEN
        ));
        Ok(())
    }

    #[tokio::test]
    async fn writes_are_settled_once_confirmed() -> anyhow::Result<()> {
        let (chain, channel) = chain_with_safe(100, 0).await?;
        chain
            .open_channel(&PEER.into(), HoprBalance::new_base(10))
            .await?
            .await?;
        assert!(chain.writes.settled().now_or_never().is_some());

        let unconfirmed = chain.close_channel(&channel).await?;
        assert!(chain.writes.settled().now_or_never().is_none());
        unconfirmed.await?;
        assert!(chain.writes.settled().now_or_never().is_some());
        Ok(())
    }

    #[tokio::test]
    async fn closing_is_never_refused() -> anyhow::Result<()> {
        let (chain, channel) = chain_with_safe(100, 30).await?;
        chain
            .open_channel(&PEER.into(), HoprBalance::new_base(70))
            .await?
            .await?;
        chain.reserve.set(HoprBalance::new_base(500));
        chain.close_channel(&channel).await?.await?;
        Ok(())
    }

    #[tokio::test]
    async fn no_reserve_spends_the_whole_safe() -> anyhow::Result<()> {
        let (chain, _) = chain_with_safe(100, 0).await?;
        chain
            .open_channel(&PEER.into(), HoprBalance::new_base(100))
            .await?
            .await?;
        assert_eq!(safe_wxhopr(&chain).await?, HoprBalance::zero());
        Ok(())
    }
}
