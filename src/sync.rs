use crate::{
    preview::Warmup,
    stable::Stable,
    store::{PENDING_SCAN_BATCH, PendingScan, Store},
};
use std::{collections::HashSet, time::Duration};
use tokio::time::Instant;

#[derive(Debug)]
pub struct SyncFailure {
    pub code: &'static str,
    pub retry_after: Option<u64>,
}
impl From<crate::stable::ProviderError> for SyncFailure {
    fn from(error: crate::stable::ProviderError) -> Self {
        Self {
            code: error.code,
            retry_after: error
                .retry_after
                .or((error.code == "provider_rate_limited").then_some(60)),
        }
    }
}
impl From<&'static str> for SyncFailure {
    fn from(code: &'static str) -> Self {
        Self {
            code,
            retry_after: None,
        }
    }
}
pub async fn sweep(store: &Store, stable: &Stable) -> Result<(), SyncFailure> {
    let binding = store
        .binding()
        .await
        .map_err(|_| "storage_unavailable")?
        .ok_or("location_required")?;
    let (mut archived, mut cursor) = store
        .checkpoint()
        .await
        .map_err(|_| "storage_unavailable")?;
    let mut cursors = HashSet::new();
    loop {
        let page = stable
            .page(&binding.location_id, archived, cursor.as_deref())
            .await
            .map_err(SyncFailure::from)?;
        let mut items = Vec::new();
        for edge in page.edges {
            if edge.node.location.id != binding.location_id {
                return Err("provider_location_mismatch".into());
            }
            items.push(
                edge.node
                    .snapshot(time::OffsetDateTime::now_utc().unix_timestamp())
                    .map_err(SyncFailure::from)?,
            );
        }
        let next = if page.page_info.has_next_page {
            let next = page
                .page_info
                .end_cursor
                .filter(|s| !s.is_empty() && s.len() <= 4096)
                .ok_or("invalid_provider_cursor")?;
            if Some(&next) == cursor.as_ref() || !cursors.insert((archived, next.clone())) {
                return Err("repeated_provider_cursor".into());
            }
            Some(next)
        } else {
            None
        };
        let complete = archived && next.is_none();
        let next_phase = archived || next.is_none();
        store
            .ingest_page(
                &binding.location_id,
                &items,
                next_phase,
                next.as_deref(),
                complete,
            )
            .await
            .map_err(|_| "storage_unavailable")?;
        if complete {
            return Ok(());
        }
        archived = next_phase;
        cursor = next;
    }
}

const FIRST_SCAN_CHECK_SECONDS: u64 = 15;
const PREVIEW_WARM_INTERVAL: Duration = Duration::from_secs(30);
const PREVIEW_WARM_BUDGET: Duration = Duration::from_secs(5);

struct PendingBatch {
    next: Option<PendingScan>,
    still_waiting: bool,
}

/// A targeted read has no authority over the full sweep's checkpoint or
/// success time. Rotate through active pending items without fetching assets.
async fn refresh_pending(
    store: &Store,
    stable: &Stable,
    location: &str,
    cursor: Option<&PendingScan>,
) -> Result<PendingBatch, SyncFailure> {
    let mut pending = store
        .pending_scans(cursor)
        .await
        .map_err(|_| "storage_unavailable")?;
    if pending.is_empty() {
        return Ok(PendingBatch {
            next: None,
            still_waiting: false,
        });
    }
    let ids: Vec<_> = pending.iter().map(|item| item.id.as_str()).collect();
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let updates = stable
        .pending_items(location, &ids)
        .await?
        .into_iter()
        .map(|item| item.snapshot(now))
        .collect::<Result<Vec<_>, _>>()?;
    store
        .update_pending_items(location, &updates)
        .await
        .map_err(|_| "storage_unavailable")?;
    let still_waiting = updates.iter().all(|item| item.scan_status == "processing");
    let next = if pending.len() == usize::from(PENDING_SCAN_BATCH) {
        pending.pop()
    } else {
        None
    };
    Ok(PendingBatch {
        next,
        still_waiting,
    })
}

pub async fn worker(
    store: Store,
    stable: Stable,
    interval: u64,
    mut stopped: tokio::sync::watch::Receiver<bool>,
) -> Result<(), crate::error::Error> {
    let mut ticker = tokio::time::interval(std::time::Duration::from_secs(2));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut next_poll = Instant::now();
    let mut provider_not_before = next_poll;
    let mut next_scan_check = next_poll;
    let mut pending_cursor = None;
    let mut scan_delay = FIRST_SCAN_CHECK_SECONDS;
    let mut warmup = Warmup::default();
    let mut next_warm = next_poll;
    let mut may_warm = false;
    loop {
        tokio::select! { _ = stopped.changed() => break, _ = ticker.tick() => {} }
        if *stopped.borrow() {
            break;
        }
        let Some(binding) = store.binding().await? else {
            continue;
        };
        // Manual requests bypass the normal poll interval, never provider backoff.
        // Leave them queued until a request can actually start.
        if Instant::now() < provider_not_before || store.previews().available_at().await.is_some() {
            continue;
        }
        let operation = store.claim().await?;
        if operation.is_none() && tokio::time::Instant::now() < next_poll {
            if tokio::time::Instant::now() >= next_scan_check {
                let refreshed = tokio::select! {
                    _ = stopped.changed() => break,
                    result = refresh_pending(&store, &stable, &binding.location_id, pending_cursor.as_ref()) => result,
                };
                let now = tokio::time::Instant::now();
                let delay = match refreshed {
                    Ok(batch) => {
                        pending_cursor = batch.next;
                        scan_delay = if batch.still_waiting {
                            scan_delay.saturating_mul(2).min(interval.max(60))
                        } else {
                            FIRST_SCAN_CHECK_SECONDS
                        };
                        scan_delay
                    }
                    Err(error) => {
                        if error.code == "provider_rate_limited"
                            && let Some(seconds) = error.retry_after
                        {
                            store.previews().defer_provider(seconds).await;
                        }
                        provider_not_before =
                            now + std::time::Duration::from_secs(error.retry_after.unwrap_or(0));
                        interval.max(60)
                    }
                };
                next_scan_check = now + Duration::from_secs(delay);
            } else if may_warm && Instant::now() >= next_warm {
                // Polling, requested syncs, and pending scan refresh all have
                // first claim. Spend at most one short slot on recent previews.
                tokio::select! {
                    _ = stopped.changed() => break,
                    _ = tokio::time::timeout(
                        PREVIEW_WARM_BUDGET,
                        store.previews().warm_recent(&store, &stable, &binding, &mut warmup),
                    ) => {}
                }
                next_warm = Instant::now() + PREVIEW_WARM_INTERVAL;
            }
            continue;
        }
        let result = tokio::select! { _ = stopped.changed() => break, result = sweep(&store, &stable) => result };
        may_warm = result.is_ok();
        if let Err(error) = &result {
            if error.code == "provider_rate_limited"
                && let Some(seconds) = error.retry_after
            {
                store.previews().defer_provider(seconds).await;
            }
            store.failed(error.code).await?;
        }
        if let Some(operation) = operation {
            store
                .finish(operation.id, result.as_ref().err().map(|error| error.code))
                .await?;
        }
        let now = tokio::time::Instant::now();
        next_poll = now + std::time::Duration::from_secs(interval.max(60));
        next_scan_check = if result.is_ok() {
            now + std::time::Duration::from_secs(FIRST_SCAN_CHECK_SECONDS)
        } else {
            next_poll
        };
        pending_cursor = None;
        provider_not_before = now
            + std::time::Duration::from_secs(
                result
                    .as_ref()
                    .err()
                    .and_then(|error| error.retry_after)
                    .unwrap_or(0),
            );
    }
    Ok(())
}
