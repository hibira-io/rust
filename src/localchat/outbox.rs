//! Publishing outbox rows after their transaction committed.

use std::time::Duration;

use jiff::SignedDuration;
use serde::Serialize;

use super::service::{Publisher, Service};
use super::store::{Arg, Col, Store};
use super::types::Error;

/// How the outbox worker runs. Several workers may run at once: each row is
/// claimed with a lease, so two workers never publish it at the same time,
/// and a crashed worker's rows are retried when the lease runs out.
/// Delivery is at least once.
#[derive(Debug, Clone)]
pub struct WorkerOptions {
    /// Rows one pass claims. Default 100.
    pub batch: i64,
    /// How long a claim lasts. Default 30 s.
    pub lease: Duration,
    /// Attempts before a row is dead. Default 12.
    pub max_attempts: i64,
    /// Pause between passes when the outbox is empty. Default 1 s.
    pub interval: Duration,
}

impl Default for WorkerOptions {
    fn default() -> Self {
        Self {
            batch: 100,
            lease: Duration::from_secs(30),
            max_attempts: 12,
            interval: Duration::from_secs(1),
        }
    }
}

/// Outbox counts, for a diagnostics command.
#[derive(Debug, Clone, Copy, Default, Serialize, PartialEq, Eq)]
pub struct OutboxStats {
    pub pending: i64,
    pub dead: i64,
    pub published: i64,
}

/// The wait before retry `attempt` (1-based): 1 s doubling to at most 5 min,
/// with ±20% jitter.
pub fn backoff(attempt: i64) -> Duration {
    let mut d = Duration::from_secs(1);
    let cap = Duration::from_secs(300);
    let mut i = 1;
    while i < attempt.max(1) && d < cap {
        d *= 2;
        i += 1;
    }
    d.min(cap).mul_f64(super::ulid::jitter())
}

fn sd(d: Duration) -> SignedDuration {
    SignedDuration::try_from(d).unwrap_or(SignedDuration::ZERO)
}

impl<S: Store> Service<S> {
    /// Claims and publishes one batch; returns how many rows it published.
    pub async fn publish_outbox(
        &self,
        opts: &WorkerOptions,
        publisher: &dyn Publisher,
    ) -> Result<usize, Error> {
        let mut x = self.store.conn();
        let now = self.now();
        let rows = self
            .q(&mut x, "SELECT id FROM {p}outbox WHERE published_at IS NULL AND dead_at IS NULL AND available_at <= ? AND (claimed_until IS NULL OR claimed_until < ?) ORDER BY id LIMIT ?",
                vec![now.into(), now.into(), opts.batch.max(1).into()], &[Col::Int])
            .await?;
        let mut published = 0;
        for r in rows {
            let id = r[0].int();
            let claimed = self
                .x(&mut x, "UPDATE {p}outbox SET claimed_until = ?, attempts = attempts + 1 WHERE id = ? AND published_at IS NULL AND dead_at IS NULL AND (claimed_until IS NULL OR claimed_until < ?)",
                    vec![self.later(sd(opts.lease)).into(), id.into(), now.into()])
                .await?;
            if claimed == 0 {
                continue; // another worker has it
            }
            let row = self
                .q(
                    &mut x,
                    "SELECT channel, event, payload, attempts FROM {p}outbox WHERE id = ?",
                    vec![id.into()],
                    &[Col::Text, Col::Text, Col::Json, Col::Int],
                )
                .await?;
            let Some(row) = row.first() else { continue };
            let (channel, event, payload, attempts) =
                (row[0].text(), row[1].text(), row[2].text(), row[3].int());
            match publisher.publish(&channel, &event, &payload).await {
                Ok(()) => {
                    self.x(&mut x, "UPDATE {p}outbox SET published_at = ?, claimed_until = NULL, last_error = NULL WHERE id = ?",
                        vec![self.now().into(), id.into()]).await?;
                    published += 1;
                }
                Err(e) => {
                    let reason: Arg = e.reason().into();
                    if attempts >= opts.max_attempts {
                        self.x(&mut x, "UPDATE {p}outbox SET dead_at = ?, claimed_until = NULL, last_error = ? WHERE id = ?",
                            vec![self.now().into(), reason, id.into()]).await?;
                    } else {
                        self.x(&mut x, "UPDATE {p}outbox SET available_at = ?, claimed_until = NULL, last_error = ? WHERE id = ?",
                            vec![self.later(sd(backoff(attempts))).into(), reason, id.into()]).await?;
                    }
                }
            }
        }
        Ok(published)
    }

    /// The outbox counts.
    pub async fn outbox_stats(&self) -> Result<OutboxStats, Error> {
        let mut x = self.store.conn();
        let mut count = async |q: &str| -> Result<i64, Error> {
            let r = self.q(&mut x, q, vec![], &[Col::Int]).await?;
            Ok(r.first().map(|r| r[0].int()).unwrap_or(0))
        };
        Ok(OutboxStats {
            pending: count(
                "SELECT COUNT(*) FROM {p}outbox WHERE published_at IS NULL AND dead_at IS NULL",
            )
            .await?,
            dead: count("SELECT COUNT(*) FROM {p}outbox WHERE dead_at IS NOT NULL").await?,
            published: count("SELECT COUNT(*) FROM {p}outbox WHERE published_at IS NOT NULL")
                .await?,
        })
    }

    /// Makes dead rows pending again; returns how many.
    pub async fn retry_outbox(&self) -> Result<u64, Error> {
        self.x(&mut self.store.conn(), "UPDATE {p}outbox SET dead_at = NULL, attempts = 0, available_at = ? WHERE dead_at IS NOT NULL", vec![self.now().into()]).await
    }

    /// Deletes rows published more than `older_than` ago (default 24 h).
    pub async fn prune_outbox(&self, older_than: Option<Duration>) -> Result<u64, Error> {
        let d = older_than.unwrap_or(Duration::from_secs(86_400));
        let before = self
            .now()
            .saturating_sub(sd(d))
            .unwrap_or_else(|_| self.now());
        self.x(
            &mut self.store.conn(),
            "DELETE FROM {p}outbox WHERE published_at IS NOT NULL AND published_at < ?",
            vec![before.into()],
        )
        .await
    }
}

/// Publishes through the Hibira REST API.
#[cfg(feature = "client")]
impl Publisher for crate::Client {
    fn publish<'a>(
        &'a self,
        channel: &'a str,
        event: &'a str,
        data: &'a str,
    ) -> super::service::BoxFuture<'a, Result<(), super::service::PublishError>> {
        Box::pin(async move {
            let value: serde_json::Value = serde_json::from_str(data)
                .map_err(|_| super::service::PublishError::kind("invalid payload"))?;
            match self.trigger(&[channel], event, &value).await {
                Ok(_) => Ok(()),
                Err(crate::Error::Api { status, .. }) => {
                    Err(super::service::PublishError::status(status))
                }
                Err(crate::Error::Http(e)) => {
                    Err(super::service::PublishError::kind(if e.is_timeout() {
                        "timeout"
                    } else {
                        "network error"
                    }))
                }
                Err(_) => Err(super::service::PublishError::kind("error")),
            }
        })
    }
}

#[cfg(feature = "_localchat-sqlx")]
impl<S: Store> Service<S> {
    /// Publishes until `shutdown` resolves.
    pub async fn run_outbox(
        &self,
        opts: WorkerOptions,
        publisher: &dyn Publisher,
        shutdown: impl std::future::Future<Output = ()>,
    ) {
        let mut shutdown = std::pin::pin!(shutdown);
        loop {
            let n = self.publish_outbox(&opts, publisher).await;
            if matches!(n, Ok(0) | Err(_)) {
                tokio::select! {
                    _ = &mut shutdown => return,
                    _ = tokio::time::sleep(opts.interval) => {}
                }
            } else if futures_now(&mut shutdown) {
                return;
            }
        }
    }
}

#[cfg(feature = "_localchat-sqlx")]
fn futures_now(f: &mut std::pin::Pin<&mut impl std::future::Future<Output = ()>>) -> bool {
    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);
    f.as_mut().poll(&mut cx).is_ready()
}
