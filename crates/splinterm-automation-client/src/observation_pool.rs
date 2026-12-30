//! Pooled multi-pane observation subscriptions over one [`Connection`].
//!
//! A single trusted-UI or remote-interactive connection can hold up to
//! `connection.max_subscriptions()` concurrent terminal observation
//! subscriptions (`Attach`/`Detach`), keeping 32-tab multi-pane Windows well
//! below local `CONNECTION_LIMIT` and remote `MAX_LOGICAL_CHANNELS` while
//! keeping per-Splint controller leases on isolated connections.

use std::collections::HashMap;

use anyhow::{Context, Result, anyhow, bail};
use splinterm_core::SplintId;
use splinterm_protocol::{
    Request, Response, ServerFrame, SubscriptionEvent, TerminalProvenance, TerminalSnapshot,
};

use crate::Connection;

/// Identity and monotonic sequence state of one pooled observation subscription.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PooledSubscriptionEntry {
    pub subscription_id: u64,
    pub splint_id: SplintId,
    pub incarnation: u64,
    pub last_sequence: u64,
}

/// One validated subscription event routed to its owning `(splint_id, incarnation)`.
#[derive(Debug, Clone, PartialEq)]
pub struct PooledObservationEvent {
    pub subscription_id: u64,
    pub splint_id: SplintId,
    pub incarnation: u64,
    pub sequence: u64,
    pub event: SubscriptionEvent,
}

/// Tracks multiple concurrent terminal observation subscriptions sharing one
/// [`Connection`], enforcing the daemon's negotiated subscription cap and
/// per-subscription monotonic sequence ordering.
#[derive(Debug, Default)]
pub struct PooledObservation {
    by_subscription: HashMap<u64, PooledSubscriptionEntry>,
    by_splint: HashMap<(SplintId, u64), u64>,
}

impl PooledObservation {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.by_subscription.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.by_subscription.is_empty()
    }

    #[must_use]
    pub fn contains_subscription(&self, subscription_id: u64) -> bool {
        self.by_subscription.contains_key(&subscription_id)
    }

    #[must_use]
    pub fn subscription_for(&self, splint_id: SplintId, incarnation: u64) -> Option<u64> {
        self.by_splint.get(&(splint_id, incarnation)).copied()
    }

    #[must_use]
    pub fn get(&self, subscription_id: u64) -> Option<PooledSubscriptionEntry> {
        self.by_subscription.get(&subscription_id).copied()
    }

    /// Attaches to one Splint on the shared `connection`, enforcing the
    /// negotiated `maximum_subscriptions` bound and deduplicating by
    /// `(splint_id, incarnation)`.
    pub async fn attach(
        &mut self,
        connection: &mut Connection,
        splint_id: SplintId,
        incarnation: Option<u64>,
        scrollback_rows: usize,
    ) -> Result<(u64, TerminalProvenance, TerminalSnapshot)> {
        let limit = connection.max_subscriptions();
        if self.by_subscription.len() >= limit {
            bail!(
                "pooled observation connection reached its negotiated subscription limit ({limit})"
            );
        }
        if let Some(incarnation) = incarnation
            && self.by_splint.contains_key(&(splint_id, incarnation))
        {
            bail!("Splint incarnation is already subscribed in this observation pool");
        }
        let Response::Attached {
            subscription_id,
            provenance,
            snapshot,
        } = connection
            .request(Request::Attach {
                splint_id,
                incarnation,
                scrollback_rows,
                omit_images: false,
            })
            .await?
        else {
            bail!("splinterd returned an unexpected response to pooled Attach");
        };
        if subscription_id == 0
            || provenance.splint_id != splint_id
            || snapshot.splint_id != splint_id
            || provenance.incarnation != snapshot.incarnation
            || incarnation.is_some_and(|expected| expected != provenance.incarnation)
        {
            bail!("splinterd returned inconsistent pooled Attach identity");
        }
        snapshot
            .validate()
            .map_err(|error| anyhow::anyhow!(error.message))?;
        let key = (splint_id, provenance.incarnation);
        if self.by_subscription.contains_key(&subscription_id) || self.by_splint.contains_key(&key)
        {
            bail!("splinterd returned a duplicate pooled subscription identity");
        }
        self.by_subscription.insert(
            subscription_id,
            PooledSubscriptionEntry {
                subscription_id,
                splint_id,
                incarnation: provenance.incarnation,
                last_sequence: 0,
            },
        );
        self.by_splint.insert(key, subscription_id);
        Ok((subscription_id, provenance, snapshot))
    }

    /// Detaches one pooled subscription from `connection` and removes it from
    /// local tracking.
    pub async fn detach(
        &mut self,
        connection: &mut Connection,
        subscription_id: u64,
    ) -> Result<()> {
        let entry = self
            .by_subscription
            .get(&subscription_id)
            .copied()
            .context("unknown pooled observation subscription ID")?;
        let response = connection
            .request(Request::Detach { subscription_id })
            .await?;
        if !matches!(response, Response::Acknowledged) {
            bail!("splinterd did not acknowledge pooled Detach");
        }
        self.remove_entry(entry);
        Ok(())
    }

    /// Routes one [`ServerFrame::Event`] to its tracked subscription, verifying
    /// consecutive data sequences. Final control frames can overtake queued
    /// data in the daemon writer. Only those frames may skip ahead.
    ///
    /// Callers routing frames manually must also detach ended subscriptions.
    /// Use [`Self::route_and_release`] to do both in one step.
    pub fn route_frame(&mut self, frame: ServerFrame) -> Result<PooledObservationEvent> {
        let ServerFrame::Event {
            subscription_id,
            sequence,
            event,
        } = frame
        else {
            bail!("pooled observation expected a server event frame");
        };
        let entry = self
            .by_subscription
            .get_mut(&subscription_id)
            .context("received event for unknown pooled observation subscription")?;
        let expected_sequence = entry
            .last_sequence
            .checked_add(1)
            .context("pooled observation sequence overflowed")?;
        let overtook_data = sequence > expected_sequence
            && matches!(
                event,
                SubscriptionEvent::AccessRevoked { .. } | SubscriptionEvent::ResyncRequired { .. }
            );
        if sequence != expected_sequence && !overtook_data {
            bail!(
                "pooled observation subscription {subscription_id} received out-of-order sequence {sequence} (expected {expected_sequence})"
            );
        }
        validate_pooled_event(*entry, &event)?;
        entry.last_sequence = sequence;
        let snapshot_entry = *entry;
        Ok(PooledObservationEvent {
            subscription_id,
            splint_id: snapshot_entry.splint_id,
            incarnation: snapshot_entry.incarnation,
            sequence,
            event,
        })
    }

    /// Routes a received event, releasing the daemon's slot before retiring
    /// the local ID. Complete this operation outside any cancellable select.
    pub async fn route_and_release(
        &mut self,
        connection: &mut Connection,
        frame: ServerFrame,
    ) -> Result<PooledObservationEvent> {
        let routed = self.route_frame(frame)?;
        if matches!(
            routed.event,
            SubscriptionEvent::Exited { .. }
                | SubscriptionEvent::AccessRevoked { .. }
                | SubscriptionEvent::ResyncRequired { .. }
        ) {
            self.detach(connection, routed.subscription_id).await?;
        }
        Ok(routed)
    }

    /// Reads and routes an event. This can send Detach. For cancellable reads,
    /// select on [`Connection::next_server_frame`] and then call [`Self::route_and_release`].
    pub async fn next_event(
        &mut self,
        connection: &mut Connection,
    ) -> Result<PooledObservationEvent> {
        let frame = connection.next_server_frame().await?;
        self.route_and_release(connection, frame).await
    }

    fn remove_entry(&mut self, entry: PooledSubscriptionEntry) {
        self.by_subscription.remove(&entry.subscription_id);
        self.by_splint.remove(&(entry.splint_id, entry.incarnation));
    }
}

fn validate_pooled_event(entry: PooledSubscriptionEntry, event: &SubscriptionEvent) -> Result<()> {
    match event {
        SubscriptionEvent::TerminalNotification {
            splint_id,
            incarnation,
            notification,
        } => {
            if *splint_id != entry.splint_id || *incarnation != entry.incarnation {
                bail!(
                    "pooled observation subscription {} received notification for mismatched Splint/incarnation",
                    entry.subscription_id
                );
            }
            notification.validate().map_err(|error| {
                anyhow!("invalid pooled terminal notification: {}", error.message)
            })?;
        }
        SubscriptionEvent::Snapshot { snapshot } => {
            if snapshot.splint_id != entry.splint_id || snapshot.incarnation != entry.incarnation {
                bail!(
                    "pooled observation subscription {} received snapshot for mismatched Splint/incarnation",
                    entry.subscription_id
                );
            }
            snapshot
                .validate()
                .map_err(|error| anyhow!("invalid pooled terminal snapshot: {}", error.message))?;
        }
        _ => {}
    }
    Ok(())
}
