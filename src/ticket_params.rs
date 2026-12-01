//! Live on-chain ticket pricing parameters.
//!
//! The chain emits `TicketPriceChanged` and `WinningProbability{Increased,Decreased}` only when the
//! value changes, never at subscription start, so [`TicketParamsWatcher`] seeds from the connector
//! getters. It re-seeds periodically to recover from events this subscriber dropped when it fell
//! behind; a stale connector cache is not corrected by the re-seed.

use std::future::Future;

use futures::{Stream, StreamExt};
use hopr_lib::api::chain::{ChainEvent, ChainEvents, ChainValues};

use crate::blokli::{TicketStats, read_ticket_stats};
use crate::discovery::RECONCILE_INTERVAL;
use crate::errors::EdgliError;

#[derive(Clone, Copy, Debug)]
enum TicketParamUpdate {
    TicketPrice(hopr_lib::api::types::primitive::prelude::HoprBalance),
    WinningProbability(hopr_lib::api::types::internal::prelude::WinningProbability),
}

fn decode_event(event: ChainEvent) -> Option<TicketParamUpdate> {
    match event {
        ChainEvent::TicketPriceChanged(price) => Some(TicketParamUpdate::TicketPrice(price)),
        ChainEvent::WinningProbabilityIncreased(prob)
        | ChainEvent::WinningProbabilityDecreased(prob) => {
            Some(TicketParamUpdate::WinningProbability(prob))
        }
        _ => None,
    }
}

/// Exact comparison; the encoded probability has no `PartialEq`, so compare its luck value.
fn same_stats(a: &TicketStats, b: &TicketStats) -> bool {
    a.ticket_price == b.ticket_price && a.winning_probability.lex_eq(&b.winning_probability)
}

/// Live view of the ticket price and minimum winning probability; owns the subscription and
/// re-seed task.
#[must_use = "dropping the watcher stops live ticket-parameter updates"]
pub struct TicketParamsWatcher {
    stats: tokio::sync::watch::Receiver<TicketStats>,
    task: tokio::task::AbortHandle,
}

impl TicketParamsWatcher {
    /// The current ticket price and minimum winning probability.
    pub fn current(&self) -> TicketStats {
        *self.stats.borrow()
    }

    /// Waits for the next change to [`Self::current`]; an unchanged value does not wake it.
    pub async fn changed(&mut self) -> crate::errors::Result<()> {
        self.stats
            .changed()
            .await
            .map_err(|_| EdgliError::TicketParamsStopped)
    }
}

impl Drop for TicketParamsWatcher {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn apply_update(tx: &tokio::sync::watch::Sender<TicketStats>, update: TicketParamUpdate) {
    tx.send_if_modified(|current| match update {
        TicketParamUpdate::TicketPrice(price) => {
            let changed = current.ticket_price != price;
            current.ticket_price = price;
            changed
        }
        TicketParamUpdate::WinningProbability(prob) => {
            let changed = !current.winning_probability.lex_eq(&prob);
            current.winning_probability = prob;
            changed
        }
    });
}

async fn reconcile_ticket_params<S, R, Fut>(
    updates: S,
    read: R,
    tx: tokio::sync::watch::Sender<TicketStats>,
) where
    S: Stream<Item = TicketParamUpdate> + Send + 'static,
    R: Fn() -> Fut,
    Fut: Future<Output = crate::errors::Result<TicketStats>>,
{
    let mut live_updates = Some(std::pin::pin!(updates));
    // The seed was read just before this task started, so the first re-seed is due a full
    // interval from now.
    let mut reconcile = tokio::time::interval_at(
        tokio::time::Instant::now() + RECONCILE_INTERVAL,
        RECONCILE_INTERVAL,
    );
    reconcile.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            update = async { live_updates.as_mut()?.next().await }, if live_updates.is_some() => {
                match update {
                    Some(update) => apply_update(&tx, update),
                    None => {
                        tracing::warn!("ticket-parameter subscription ended; falling back to periodic re-seed only");
                        live_updates = None;
                    }
                }
            }
            _ = reconcile.tick() => {
                match read().await {
                    Ok(stats) => {
                        tx.send_if_modified(|current| {
                            let changed = !same_stats(current, &stats);
                            *current = stats;
                            changed
                        });
                    }
                    Err(error) => tracing::warn!(%error, "periodic ticket-parameter re-seed failed"),
                }
            }
        }

        if tx.is_closed() {
            break;
        }
    }
}

/// Spawns the maintenance task around an already-opened subscription and an initial value.
fn spawn<S, R, Fut>(initial: TicketStats, updates: S, read: R) -> TicketParamsWatcher
where
    S: Stream<Item = TicketParamUpdate> + Send + 'static,
    R: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = crate::errors::Result<TicketStats>> + Send + 'static,
{
    let (tx, rx) = tokio::sync::watch::channel(initial);
    let task = tokio::spawn(reconcile_ticket_params(updates, read, tx));

    TicketParamsWatcher {
        stats: rx,
        task: task.abort_handle(),
    }
}

/// Starts maintaining live ticket parameters, seeded from the chain's current values.
///
/// Subscribes before the seed read: an event emitted between the two is then replayed on top
/// of a seed that may or may not include it, which converges, whereas the reverse order could
/// lose it until the next re-seed. Spawns onto the current Tokio runtime, which needs the time
/// driver (`#[tokio::main]` default).
pub async fn watch_ticket_params<C>(chain: C) -> crate::errors::Result<TicketParamsWatcher>
where
    C: ChainEvents + ChainValues + Clone + Send + Sync + 'static,
    EdgliError: From<<C as ChainEvents>::Error> + From<<C as ChainValues>::Error>,
{
    let updates = chain
        .subscribe()?
        .filter_map(|event| futures::future::ready(decode_event(event)));
    let initial = read_ticket_stats(&chain).await?;
    let read = move || {
        let chain = chain.clone();
        async move { read_ticket_stats(&chain).await }
    };

    Ok(spawn(initial, updates, read))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use futures::channel::mpsc;
    use hopr_lib::api::types::{
        internal::prelude::WinningProbability, primitive::prelude::HoprBalance,
    };

    use super::*;

    fn stats(price: u64, prob: f64) -> anyhow::Result<TicketStats> {
        Ok(TicketStats {
            ticket_price: HoprBalance::from(price),
            winning_probability: WinningProbability::try_from(prob)?,
        })
    }

    struct Harness {
        watcher: TicketParamsWatcher,
        events: mpsc::UnboundedSender<TicketParamUpdate>,
        chain: Arc<Mutex<TicketStats>>,
        reads: Arc<std::sync::atomic::AtomicUsize>,
        fail: Arc<std::sync::atomic::AtomicBool>,
    }

    fn harness(initial: TicketStats) -> Harness {
        let (events, rx) = mpsc::unbounded();
        let chain = Arc::new(Mutex::new(initial));
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (chain_c, reads_c, fail_c) = (chain.clone(), reads.clone(), fail.clone());
        let read = move || {
            let (chain, reads, fail) = (chain_c.clone(), reads_c.clone(), fail_c.clone());
            async move {
                reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if fail.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err(EdgliError::TicketParamsStopped);
                }
                chain
                    .lock()
                    .map(|stats| *stats)
                    .map_err(|_| EdgliError::TicketParamsStopped)
            }
        };
        Harness {
            watcher: spawn(initial, rx, read),
            events,
            chain,
            reads,
            fail,
        }
    }

    async fn settle() {
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
    }

    #[test]
    fn decode_only_ticket_param_events() -> anyhow::Result<()> {
        let prob = WinningProbability::try_from(0.5)?;
        assert!(matches!(
            decode_event(ChainEvent::TicketPriceChanged(HoprBalance::from(7u64))),
            Some(TicketParamUpdate::TicketPrice(_))
        ));
        assert!(matches!(
            decode_event(ChainEvent::WinningProbabilityIncreased(prob)),
            Some(TicketParamUpdate::WinningProbability(_))
        ));
        assert!(matches!(
            decode_event(ChainEvent::WinningProbabilityDecreased(prob)),
            Some(TicketParamUpdate::WinningProbability(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn seeded_at_start() -> anyhow::Result<()> {
        let initial = stats(10, 0.5)?;
        let h = harness(initial);

        assert!(same_stats(&initial, &h.watcher.current()));
        Ok(())
    }

    #[tokio::test]
    async fn price_event_updates_only_the_price() -> anyhow::Result<()> {
        let initial = stats(10, 0.5)?;
        let mut h = harness(initial);

        h.events
            .unbounded_send(TicketParamUpdate::TicketPrice(HoprBalance::from(20u64)))?;
        h.watcher.changed().await?;

        let now = h.watcher.current();
        assert_eq!(HoprBalance::from(20u64), now.ticket_price);
        assert!(now.winning_probability.lex_eq(&initial.winning_probability));
        Ok(())
    }

    #[tokio::test]
    async fn probability_events_update_only_the_probability() -> anyhow::Result<()> {
        let initial = stats(10, 0.5)?;
        let mut h = harness(initial);

        for prob in [0.7, 0.2] {
            let prob = WinningProbability::try_from(prob)?;
            h.events
                .unbounded_send(TicketParamUpdate::WinningProbability(prob))?;
            h.watcher.changed().await?;

            let now = h.watcher.current();
            assert!(now.winning_probability.lex_eq(&prob));
            assert_eq!(initial.ticket_price, now.ticket_price);
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn unchanged_value_does_not_wake_changed() -> anyhow::Result<()> {
        let initial = stats(10, 0.5)?;
        let mut h = harness(initial);

        h.events
            .unbounded_send(TicketParamUpdate::TicketPrice(initial.ticket_price))?;
        h.events
            .unbounded_send(TicketParamUpdate::WinningProbability(
                initial.winning_probability,
            ))?;
        settle().await;

        let woke = tokio::time::timeout(Duration::from_millis(50), h.watcher.changed()).await;
        assert!(woke.is_err(), "changed() woke on an unchanged value");
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn reseeds_every_interval_and_only_wakes_on_change() -> anyhow::Result<()> {
        let initial = stats(10, 0.5)?;
        let mut h = harness(initial);
        settle().await;
        assert_eq!(0, h.reads.load(std::sync::atomic::Ordering::SeqCst));

        // Unchanged chain value: re-read, but no wake-up.
        tokio::time::advance(RECONCILE_INTERVAL + Duration::from_secs(1)).await;
        settle().await;
        assert_eq!(1, h.reads.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!h.watcher.stats.has_changed()?);

        // Changed chain value is picked up by the next re-seed.
        let updated = stats(30, 0.25)?;
        *h.chain.lock().map_err(|_| anyhow::anyhow!("poisoned"))? = updated;
        tokio::time::advance(RECONCILE_INTERVAL).await;
        h.watcher.changed().await?;
        assert!(same_stats(&updated, &h.watcher.current()));
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn reseeds_after_the_subscription_ends() -> anyhow::Result<()> {
        let initial = stats(10, 0.5)?;
        let mut h = harness(initial);

        h.events.close_channel();
        settle().await;
        assert!(same_stats(&initial, &h.watcher.current()));

        let updated = stats(30, 0.25)?;
        *h.chain.lock().map_err(|_| anyhow::anyhow!("poisoned"))? = updated;
        tokio::time::advance(RECONCILE_INTERVAL + Duration::from_secs(1)).await;
        h.watcher.changed().await?;

        assert_eq!(1, h.reads.load(std::sync::atomic::Ordering::SeqCst));
        assert!(same_stats(&updated, &h.watcher.current()));
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn failed_reseed_keeps_the_previous_value() -> anyhow::Result<()> {
        let initial = stats(10, 0.5)?;
        let h = harness(initial);
        settle().await;

        h.fail.store(true, std::sync::atomic::Ordering::SeqCst);
        tokio::time::advance(RECONCILE_INTERVAL + Duration::from_secs(1)).await;
        settle().await;

        assert_eq!(1, h.reads.load(std::sync::atomic::Ordering::SeqCst));
        assert!(same_stats(&initial, &h.watcher.current()));
        assert!(!h.watcher.task.is_finished());
        Ok(())
    }

    #[tokio::test]
    async fn task_is_aborted_on_drop() -> anyhow::Result<()> {
        let h = harness(stats(10, 0.5)?);
        let task = h.watcher.task.clone();
        assert!(!task.is_finished());

        drop(h.watcher);
        settle().await;

        assert!(task.is_finished());
        Ok(())
    }
}
