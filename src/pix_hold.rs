//! The PIX pool's route to the Curvy relayer: its HTTP client, holding relayer calls until the embedder's route is up, and cancelling a closed session's deposits.

use std::sync::{Arc, Mutex, PoisonError};

use hopr_lib::api::chain::{
    BatchOutcomes, DepositNotification, DepositPool, PixAddressId, PoolTransferSource,
};
use hopr_lib::api::types::crypto::prelude::Keypair;
use hopr_lib::api::types::internal::prelude::HoprPseudonym;
use hopr_lib::api::types::primitive::prelude::{Address, HoprBalance};
use hopr_strategy::pix::pools::curvy::PoolKeypair;
use tokio::sync::watch;

type DepositAddress = <PoolKeypair as Keypair>::Public;

/// Pings an HTTP/2 relayer connection this often while calls are in flight, and drops it after one unanswered ping.
const RELAYER_KEEP_ALIVE: std::time::Duration = std::time::Duration::from_secs(10);

/// The Curvy pool's HTTP client; with `relayer_via` the relayer host resolves to that local address.
pub(crate) fn relayer_http_client(
    pool: &crate::strategy::PixEntryPool,
) -> crate::errors::Result<reqwest::Client> {
    use crate::errors::EdgliError;
    use crate::strategy::PixCurvySubmission;

    let relayer_url = match &pool.submission {
        PixCurvySubmission::Relayer(url) => Some(url),
        PixCurvySubmission::Operator => None,
    };
    let builder = match (relayer_url, pool.relayer_via) {
        // One HTTP/2 connection is one session through the exit; a closed listener ends it, so reuse is safe.
        (Some(url), Some(via)) => reqwest::Client::builder()
            .resolve(routable_relayer_host(url)?, via)
            .http2_prior_knowledge()
            // A session that stays up while its return path is gone would otherwise stall every call to its timeout.
            .http2_keep_alive_interval(RELAYER_KEEP_ALIVE)
            .http2_keep_alive_timeout(RELAYER_KEEP_ALIVE)
            .http2_keep_alive_while_idle(false),
        (None, Some(_)) => {
            return Err(EdgliError::ConfigError(
                "relayer_via is set, but the pool submits without a relayer".into(),
            ));
        }
        // An idle connection outlives the route it was opened on and hangs the next relayer call until keepalive gives up.
        (_, None) => reqwest::Client::builder().pool_max_idle_per_host(0),
    };
    builder.build().map_err(|error| {
        EdgliError::ConfigError(format!("building the Curvy HTTP client: {error}"))
    })
}

/// The relayer host `relayer_via` can reroute; reqwest skips `resolve` for IP literals and lets an explicit URL port win.
fn routable_relayer_host(url: &url::Url) -> crate::errors::Result<&str> {
    use crate::errors::EdgliError;

    let Some(host) = url.domain() else {
        return Err(EdgliError::ConfigError(format!(
            "relayer_via needs a relayer URL with a domain name, got {url}"
        )));
    };
    if url.port().is_some() {
        return Err(EdgliError::ConfigError(format!(
            "relayer_via needs a relayer URL without an explicit port, got {url}"
        )));
    }
    Ok(host)
}

/// Holds and releases the relayer calls of the PIX pool; starts released. Closed sessions are [`PixDepositCancel`]'s.
#[derive(Clone)]
pub struct PixDepositHold(Arc<watch::Sender<bool>>);

impl PixDepositHold {
    /// Relayer calls made from now on wait until [`Self::release`].
    pub fn hold(&self) {
        let mut was_released = false;
        self.0
            .send_modify(|released| was_released = std::mem::replace(released, false));
        if was_released {
            tracing::info!(held = true, "pix deposits held");
        }
    }

    /// Lets held and future deposit calls through.
    pub fn release(&self) {
        let mut was_released = false;
        self.0
            .send_modify(|released| was_released = std::mem::replace(released, true));
        if !was_released {
            tracing::info!(held = false, "pix deposits released");
        }
    }
}

/// Cancels a closed session's deposits and tells which of them the pool already has.
#[derive(Clone)]
pub struct PixDepositCancel {
    strategy: hopr_strategy::pix::strategy::PixDepositCancel,
    submitted: Submitted,
}

impl PixDepositCancel {
    /// Abandons `session`'s deposits, so never for a pseudonym that will be resumed.
    ///
    /// Returns the deposits already handed to the pool: each still completes and is counted once,
    /// every other deposit of the session is dropped uncounted.
    pub fn cancel_session(&self, session: HoprPseudonym) -> Vec<PixAddressId> {
        // Cancelled first, so no deposit of the session enters the pool after the read.
        self.strategy.cancel_session(session);
        self.submitted.of_session(&session)
    }
}

/// Deposits the strategy handed to the pool and has no answer for yet, held ones included.
#[derive(Clone, Default)]
struct Submitted(Arc<Mutex<Vec<PixAddressId>>>);

impl Submitted {
    fn enter(&self, ids: impl IntoIterator<Item = PixAddressId>) -> SubmittedGuard {
        let ids: Vec<PixAddressId> = ids.into_iter().collect();
        self.lock().extend(ids.iter().copied());
        SubmittedGuard {
            submitted: self.clone(),
            ids,
        }
    }

    fn of_session(&self, session: &HoprPseudonym) -> Vec<PixAddressId> {
        self.lock()
            .iter()
            .filter(|id| id.session_id() == *session)
            .copied()
            .collect()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<PixAddressId>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Dropped with the pool call, so a call abandoned midway stops counting as submitted.
struct SubmittedGuard {
    submitted: Submitted,
    ids: Vec<PixAddressId>,
}

impl Drop for SubmittedGuard {
    fn drop(&mut self) {
        let mut submitted = self.submitted.lock();
        for id in &self.ids {
            if let Some(at) = submitted.iter().position(|known| known == id) {
                submitted.swap_remove(at);
            }
        }
    }
}

/// A deposit pool whose relayer calls wait while its [`PixDepositHold`] holds them; local and Blokli calls pass through.
pub struct HeldDepositPool<P> {
    inner: P,
    released: watch::Receiver<bool>,
    submitted: Submitted,
}

/// Wraps `inner` in a released hold.
pub fn hold_deposits<P>(inner: P) -> (HeldDepositPool<P>, PixDepositHold) {
    let (tx, rx) = watch::channel(true);
    let pool = HeldDepositPool {
        inner,
        released: rx,
        submitted: Submitted::default(),
    };
    (pool, PixDepositHold(Arc::new(tx)))
}

impl<P> HeldDepositPool<P> {
    /// `strategy` must be the cancel of the strategy that deposits through this pool.
    pub fn deposit_cancel(
        &self,
        strategy: hopr_strategy::pix::strategy::PixDepositCancel,
    ) -> PixDepositCancel {
        PixDepositCancel {
            strategy,
            submitted: self.submitted.clone(),
        }
    }

    async fn wait_for_release(&self) {
        // A dropped hold can never release, so it stops holding.
        let _ = self.released.clone().wait_for(|released| *released).await;
    }
}

#[async_trait::async_trait]
impl<P> DepositPool<PoolKeypair> for HeldDepositPool<P>
where
    P: DepositPool<PoolKeypair> + Send + Sync,
{
    type Error = P::Error;
    type Receipt = P::Receipt;
    type PoolDepositData = P::PoolDepositData;

    async fn generate_deposit_data(
        &self,
        id: &PixAddressId,
    ) -> Result<Self::PoolDepositData, Self::Error> {
        self.inner.generate_deposit_data(id).await
    }

    fn accepts_funding(&self) -> bool {
        self.inner.accepts_funding()
    }

    // Funding asks the relayer when it recovers an unfinished aggregation.
    async fn fund(&self, amount: HoprBalance) -> Result<(), Self::Error> {
        self.wait_for_release().await;
        self.inner.fund(amount).await
    }

    async fn available_balance(&self) -> Result<HoprBalance, Self::Error> {
        self.inner.available_balance().await
    }

    async fn deposit_funds_to(
        &self,
        id: &PixAddressId,
        dst: &DepositAddress,
        amount: HoprBalance,
        additional_data: Self::PoolDepositData,
    ) -> Result<Self::Receipt, Self::Error> {
        let _submitted = self.submitted.enter([*id]);
        self.wait_for_release().await;
        self.inner
            .deposit_funds_to(id, dst, amount, additional_data)
            .await
    }

    async fn deposit_funds_to_multiple(
        &self,
        deposits: &[(
            PixAddressId,
            DepositAddress,
            HoprBalance,
            Self::PoolDepositData,
        )],
    ) -> Result<BatchOutcomes<Self::Receipt, Self::Error>, Self::Error> {
        let _submitted = self.submitted.enter(deposits.iter().map(|(id, ..)| *id));
        self.wait_for_release().await;
        self.inner.deposit_funds_to_multiple(deposits).await
    }

    fn notify_deposit(
        &self,
        id: PixAddressId,
        dst: DepositAddress,
        min_amount: HoprBalance,
    ) -> Result<DepositNotification<'static, DepositAddress, Self::Error>, Self::Error> {
        self.inner.notify_deposit(id, dst, min_amount)
    }

    async fn withdraw_deposit(
        &self,
        id: &PixAddressId,
        key: &PoolKeypair,
        dst: Address,
        amount: Option<HoprBalance>,
    ) -> Result<Self::Receipt, Self::Error> {
        self.wait_for_release().await;
        self.inner.withdraw_deposit(id, key, dst, amount).await
    }

    async fn withdraw_multiple_deposits(
        &self,
        keys: &[(PixAddressId, PoolKeypair)],
        dst: Address,
    ) -> Result<BatchOutcomes<Self::Receipt, Self::Error>, Self::Error> {
        self.wait_for_release().await;
        self.inner.withdraw_multiple_deposits(keys, dst).await
    }

    async fn pool_transfer(
        &self,
        src: PoolTransferSource<'_, PoolKeypair>,
        dst_id: &PixAddressId,
        dst: DepositAddress,
        additional_dst_data: Self::PoolDepositData,
        amount: Option<HoprBalance>,
    ) -> Result<Self::Receipt, Self::Error> {
        self.wait_for_release().await;
        self.inner
            .pool_transfer(src, dst_id, dst, additional_dst_data, amount)
            .await
    }

    async fn pool_transfer_multiple(
        &self,
        keys: &[(PixAddressId, PoolKeypair)],
        dst_id: &PixAddressId,
        dst: DepositAddress,
        additional_dst_data: Self::PoolDepositData,
    ) -> Result<BatchOutcomes<Self::Receipt, Self::Error>, Self::Error> {
        self.wait_for_release().await;
        self.inner
            .pool_transfer_multiple(keys, dst_id, dst, additional_dst_data)
            .await
    }
}

#[cfg(test)]
mod relayer_route_tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use tokio::net::TcpListener;

    use super::*;
    use crate::strategy::{PixCurvySubmission, PixEntryPool};

    /// Counts accepted connections and never answers; `hold` keeps them open, otherwise each is closed at once.
    async fn listener(hold: bool) -> anyhow::Result<(std::net::SocketAddr, Arc<AtomicUsize>)> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let accepted = Arc::new(AtomicUsize::new(0));
        let counter = accepted.clone();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::SeqCst);
                if hold {
                    held.push(stream);
                }
            }
        });
        Ok((addr, accepted))
    }

    fn pool_via(via: std::net::SocketAddr) -> anyhow::Result<PixEntryPool> {
        Ok(PixEntryPool {
            submission: PixCurvySubmission::Relayer("http://relayer.test".parse()?),
            relayer_via: Some(via),
            ..PixEntryPool::default()
        })
    }

    #[tokio::test]
    async fn concurrent_relayer_calls_share_one_connection() -> anyhow::Result<()> {
        let (addr, accepted) = listener(true).await?;
        let http = relayer_http_client(&pool_via(addr)?)?;
        let calls = (0..4).map(|_| {
            http.get("http://relayer.test/quote")
                .timeout(Duration::from_millis(500))
                .send()
        });
        let _ = futures::future::join_all(calls).await;
        assert_eq!(accepted.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[tokio::test]
    async fn a_closed_connection_is_replaced_without_waiting() -> anyhow::Result<()> {
        let (addr, accepted) = listener(false).await?;
        let http = relayer_http_client(&pool_via(addr)?)?;
        for _ in 0..2 {
            let call = http.get("http://relayer.test/networks").send();
            tokio::time::timeout(Duration::from_secs(2), call)
                .await?
                .ok();
        }
        assert_eq!(accepted.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[test]
    fn relayer_via_without_a_relayer_is_rejected() -> anyhow::Result<()> {
        let pool = PixEntryPool {
            submission: PixCurvySubmission::Operator,
            relayer_via: Some("127.0.0.1:1".parse()?),
            ..PixEntryPool::default()
        };
        assert!(relayer_http_client(&pool).is_err());
        Ok(())
    }

    #[test]
    fn relayer_via_rejects_urls_it_cannot_reroute() -> anyhow::Result<()> {
        for url in [
            "http://203.0.113.7",
            "http://[2001:db8::1]",
            "https://relayer.test:8443",
        ] {
            let pool = PixEntryPool {
                submission: PixCurvySubmission::Relayer(url.parse()?),
                relayer_via: Some("127.0.0.1:1".parse()?),
                ..PixEntryPool::default()
            };
            assert!(relayer_http_client(&pool).is_err(), "{url} was accepted");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use hopr_lib::api::types::primitive::errors::GeneralError;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use hopr_lib::api::chain::PixDepositData;
    use hopr_lib::api::types::crypto::prelude::SimplePseudonym;
    use hopr_lib::api::types::crypto_random::Randomizable;

    use super::*;

    #[derive(Default)]
    struct CountingPool {
        relayer_calls: AtomicUsize,
    }

    impl CountingPool {
        fn count(&self) -> Result<(), GeneralError> {
            self.relayer_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl DepositPool<PoolKeypair> for CountingPool {
        type Error = GeneralError;
        type Receipt = ();
        type PoolDepositData = TestDepositData;

        async fn generate_deposit_data(
            &self,
            id: &PixAddressId,
        ) -> Result<TestDepositData, GeneralError> {
            Ok(deposit_data(*id))
        }

        async fn fund(&self, _amount: HoprBalance) -> Result<(), GeneralError> {
            self.count()
        }

        async fn available_balance(&self) -> Result<HoprBalance, GeneralError> {
            Ok(HoprBalance::zero())
        }

        async fn deposit_funds_to(
            &self,
            _id: &PixAddressId,
            _dst: &DepositAddress,
            _amount: HoprBalance,
            _data: TestDepositData,
        ) -> Result<(), GeneralError> {
            self.count()
        }

        fn notify_deposit(
            &self,
            id: PixAddressId,
            dst: DepositAddress,
            min_amount: HoprBalance,
        ) -> Result<DepositNotification<'static, DepositAddress, GeneralError>, GeneralError>
        {
            Ok(Box::pin(async move { Ok((id, dst, min_amount)) }))
        }

        async fn withdraw_deposit(
            &self,
            _id: &PixAddressId,
            _key: &PoolKeypair,
            _dst: Address,
            _amount: Option<HoprBalance>,
        ) -> Result<(), GeneralError> {
            self.count()
        }

        async fn pool_transfer(
            &self,
            _src: PoolTransferSource<'_, PoolKeypair>,
            _dst_id: &PixAddressId,
            _dst: DepositAddress,
            _data: TestDepositData,
            _amount: Option<HoprBalance>,
        ) -> Result<(), GeneralError> {
            self.count()
        }
    }

    type Pool = Arc<HeldDepositPool<Arc<CountingPool>>>;

    #[derive(Clone, Copy, Debug)]
    enum RelayerCall {
        Fund,
        Deposit,
        DepositMultiple,
        Withdraw,
        WithdrawMultiple,
        Transfer,
        TransferMultiple,
    }

    /// The pool's error must be its payload conversion's, so the payload converts with the error the hold raises.
    #[derive(Clone, Debug)]
    struct TestDepositData(PixDepositData);

    impl TryFrom<PixDepositData> for TestDepositData {
        type Error = GeneralError;

        fn try_from(data: PixDepositData) -> Result<Self, GeneralError> {
            Ok(Self(data))
        }
    }

    impl TryFrom<TestDepositData> for PixDepositData {
        type Error = GeneralError;

        fn try_from(data: TestDepositData) -> Result<Self, GeneralError> {
            Ok(data.0)
        }
    }

    fn deposit_data(id: PixAddressId) -> TestDepositData {
        TestDepositData(PixDepositData {
            id,
            data: Box::new([]),
        })
    }

    async fn call(pool: Pool, call: RelayerCall) -> Result<(), GeneralError> {
        let id = PixAddressId::new(&SimplePseudonym::random(), NonZeroU32::MIN);
        let key = PoolKeypair::random();
        let dst = *PoolKeypair::random().public();
        let zero = HoprBalance::zero();
        match call {
            RelayerCall::Fund => pool.fund(zero).await,
            RelayerCall::Deposit => pool
                .deposit_funds_to(&id, &dst, zero, deposit_data(id))
                .await
                .map(drop),
            RelayerCall::DepositMultiple => pool
                .deposit_funds_to_multiple(&[(id, dst, zero, deposit_data(id))])
                .await
                .map(drop),
            RelayerCall::Withdraw => pool
                .withdraw_deposit(&id, &key, Address::default(), None)
                .await
                .map(drop),
            RelayerCall::WithdrawMultiple => pool
                .withdraw_multiple_deposits(&[(id, key)], Address::default())
                .await
                .map(drop),
            RelayerCall::Transfer => pool
                .pool_transfer(
                    PoolTransferSource::Funding,
                    &id,
                    dst,
                    deposit_data(id),
                    None,
                )
                .await
                .map(drop),
            RelayerCall::TransferMultiple => pool
                .pool_transfer_multiple(&[(id, key)], &id, dst, deposit_data(id))
                .await
                .map(drop),
        }
    }

    #[tokio::test]
    async fn released_hold_passes_deposits_through() {
        let inner = Arc::new(CountingPool::default());
        let (pool, _hold) = hold_deposits(Arc::clone(&inner));

        call(Arc::new(pool), RelayerCall::Deposit)
            .await
            .expect("deposit");

        assert_eq!(inner.relayer_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn held_relayer_calls_wait_for_release() {
        let relayer_calls = [
            RelayerCall::Fund,
            RelayerCall::Deposit,
            RelayerCall::DepositMultiple,
            RelayerCall::Withdraw,
            RelayerCall::WithdrawMultiple,
            RelayerCall::Transfer,
            RelayerCall::TransferMultiple,
        ];
        for relayer_call in relayer_calls {
            let inner = Arc::new(CountingPool::default());
            let (pool, hold) = hold_deposits(Arc::clone(&inner));
            hold.hold();

            let pending = tokio::spawn(call(Arc::new(pool), relayer_call));
            tokio::time::sleep(Duration::from_millis(50)).await;
            let calls_while_held = inner.relayer_calls.load(Ordering::SeqCst);
            assert_eq!(calls_while_held, 0, "{relayer_call:?} ran while held");

            hold.release();
            pending
                .await
                .expect("relayer call task")
                .expect("relayer call");
            let calls_after_release = inner.relayer_calls.load(Ordering::SeqCst);
            assert_eq!(calls_after_release, 1, "{relayer_call:?} after release");
        }
    }

    #[tokio::test]
    async fn held_pool_passes_local_calls_through() {
        let (pool, hold) = hold_deposits(Arc::new(CountingPool::default()));
        hold.hold();
        let id = PixAddressId::new(&SimplePseudonym::random(), NonZeroU32::MIN);

        assert!(pool.accepts_funding());
        assert_eq!(pool.available_balance().await, Ok(HoprBalance::zero()));
        let data = pool.generate_deposit_data(&id).await.expect("deposit data");
        assert_eq!(data.0.id, id);
        let dst = *PoolKeypair::random().public();
        let notification = pool
            .notify_deposit(id, dst, HoprBalance::zero())
            .expect("deposit notification");
        assert_eq!(notification.await, Ok((id, dst, HoprBalance::zero())));
    }

    fn cancel_of(pool: &HeldDepositPool<Arc<CountingPool>>) -> PixDepositCancel {
        let strategy = hopr_strategy::pix::strategy::PixStrategy::new(Default::default());
        pool.deposit_cancel(strategy.deposit_cancel())
    }

    fn submit(pool: &Pool, id: PixAddressId) -> tokio::task::JoinHandle<()> {
        let pool = Arc::clone(pool);
        tokio::spawn(async move {
            let dst = *PoolKeypair::random().public();
            pool.deposit_funds_to(&id, &dst, HoprBalance::zero(), deposit_data(id))
                .await
                .expect("deposit");
        })
    }

    #[tokio::test]
    async fn a_cancel_names_only_the_sessions_deposits_the_pool_already_has() {
        let (pool, hold) = hold_deposits(Arc::new(CountingPool::default()));
        let cancel = cancel_of(&pool);
        let pool: Pool = Arc::new(pool);
        hold.hold();
        let (closed, open) = (SimplePseudonym::random(), SimplePseudonym::random());
        let submitted = PixAddressId::new(&closed, NonZeroU32::MIN);
        let pending = [
            submit(&pool, submitted),
            submit(&pool, PixAddressId::new(&open, NonZeroU32::MIN)),
        ];
        tokio::time::sleep(Duration::from_millis(50)).await;

        assert_eq!(cancel.cancel_session(closed), vec![submitted]);

        hold.release();
        for call in pending {
            call.await.expect("deposit task");
        }
        assert!(cancel.cancel_session(closed).is_empty());
    }

    #[tokio::test]
    async fn a_batch_in_the_pool_is_submitted_item_by_item() {
        let (pool, hold) = hold_deposits(Arc::new(CountingPool::default()));
        let cancel = cancel_of(&pool);
        let pool: Pool = Arc::new(pool);
        hold.hold();
        let closed = SimplePseudonym::random();
        let ids = [1, 2].map(|index| PixAddressId::new(&closed, NonZeroU32::new(index).unwrap()));
        let other = PixAddressId::new(&SimplePseudonym::random(), NonZeroU32::MIN);
        let batch = tokio::spawn({
            let pool = Arc::clone(&pool);
            async move {
                let dst = *PoolKeypair::random().public();
                let deposits: Vec<_> = ids
                    .into_iter()
                    .chain([other])
                    .map(|id| (id, dst, HoprBalance::zero(), deposit_data(id)))
                    .collect();
                pool.deposit_funds_to_multiple(&deposits).await.map(drop)
            }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;

        let mut submitted = cancel.cancel_session(closed);
        submitted.sort_by_key(|id| id.ssa_index());
        assert_eq!(submitted, ids);

        hold.release();
        batch.await.expect("batch task").expect("batch");
    }

    #[tokio::test]
    async fn an_abandoned_pool_call_is_no_longer_submitted() {
        let (pool, hold) = hold_deposits(Arc::new(CountingPool::default()));
        let cancel = cancel_of(&pool);
        let pool: Pool = Arc::new(pool);
        hold.hold();
        let closed = SimplePseudonym::random();
        let pending = submit(&pool, PixAddressId::new(&closed, NonZeroU32::MIN));
        tokio::time::sleep(Duration::from_millis(50)).await;

        pending.abort();
        let _ = pending.await;

        assert!(cancel.cancel_session(closed).is_empty());
    }

    #[tokio::test]
    async fn dropped_hold_stops_holding() {
        let inner = Arc::new(CountingPool::default());
        let (pool, hold) = hold_deposits(Arc::clone(&inner));
        hold.hold();
        drop(hold);

        call(Arc::new(pool), RelayerCall::Deposit)
            .await
            .expect("deposit");

        assert_eq!(inner.relayer_calls.load(Ordering::SeqCst), 1);
    }
}
