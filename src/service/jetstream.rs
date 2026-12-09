use std::sync::Arc;
use std::time::{Duration, Instant};

use atproto_jetstream::{
    Ack, CancellationToken, ConsumerConfig, ConsumerError, CursorStore, EventSink, Filters, Frame,
    JetstreamConsumer, Operation, PreUpgradeError,
};
use tokio::sync::{Mutex, Notify};
use tokio::time::sleep;
use tracing::{error, info, warn};

use crate::app_config::config::Config;
use crate::database::DbPool;
use crate::model::bluesky_types::build_at_proto_uri;
use crate::model::post_event::{PostCreateEvent, QueuedEventType, RepostCreateEvent};
use crate::repository::queued_event;
use crate::repository::system_state;
use crate::repository::user;
use crate::service::bluesky_client::{BlueskyClient, SelfThreadError};

/// Debounce interval for persisting the Jetstream cursor.
/// Replays within this window are masked by the duplicate-post check.
const CURSOR_SAVE_DEBOUNCE: Duration = Duration::from_secs(30);
const NO_DIDS_RETRY: Duration = Duration::from_secs(30);
const MAX_BACKOFF: Duration = Duration::from_secs(300);
/// Connections lasting at least this long are considered healthy, so the
/// reconnect backoff and cursor-reset counters reset.
const STABLE_CONNECTION: Duration = Duration::from_secs(60);

pub async fn start(
    endpoint: &str,
    initial_dids: &[String],
    initial_cursor: Option<i64>,
    pool: &DbPool,
    config: &Config,
    cancel_token: CancellationToken,
    notify: Arc<Notify>,
) -> anyhow::Result<()> {
    let mut backoff_attempt: u32 = 0;
    // Fall back to the startup snapshot until the first DB refresh succeeds.
    let mut dids = initial_dids.to_vec();
    let mut dids_loaded = false;
    let cursor_saver = Arc::new(CursorSaver::new(pool.clone(), initial_cursor));

    loop {
        if cancel_token.is_cancelled() {
            info!("Jetstream shutting down...");
            if let Err(e) = cursor_saver.flush().await {
                error!("Failed to flush Jetstream cursor on shutdown: {}", e);
            }
            return Ok(());
        }

        match user::get_all_dids(pool).await {
            Ok(fresh) => {
                dids = fresh;
                dids_loaded = true;
            }
            Err(e) => {
                error!("Failed to load DIDs for Jetstream: {}", e);
                if !dids_loaded {
                    // Keep the startup snapshot on first failure; otherwise reuse last known.
                }
            }
        }

        if dids.is_empty() {
            warn!("No DIDs to subscribe. Retrying...");
            tokio::select! {
                _ = cancel_token.cancelled() => {
                    if let Err(e) = cursor_saver.flush().await {
                        error!("Failed to flush Jetstream cursor on shutdown: {}", e);
                    }
                    return Ok(());
                }
                _ = sleep(NO_DIDS_RETRY) => {}
            }
            continue;
        }

        let bluesky_client = match BlueskyClient::new(config).await {
            Ok(c) => c,
            Err(e) => {
                backoff_attempt += 1;
                let backoff = calculate_backoff(backoff_attempt);
                error!(
                    "Failed to create Bluesky client for Jetstream: {}. Retrying in {:?}",
                    e, backoff
                );
                tokio::select! {
                    _ = cancel_token.cancelled() => {
                        if let Err(e) = cursor_saver.flush().await {
                            error!("Failed to flush Jetstream cursor on shutdown: {}", e);
                        }
                        return Ok(());
                    }
                    _ = sleep(backoff) => {}
                }
                continue;
            }
        };

        info!("Connecting to Jetstream endpoint: {}", endpoint);

        let filters = Filters::commits_in(vec![
            "app.bsky.feed.post".to_string(),
            "app.bsky.feed.repost".to_string(),
        ])
        .dids(dids.clone());

        let consumer_config = ConsumerConfig::new(endpoint)
            .filters(filters)
            .user_agent(format!("qonstellation/{}", env!("CARGO_PKG_VERSION")));

        let handler = Arc::new(JetstreamEventHandler {
            pool: pool.clone(),
            bluesky_client,
            notify: notify.clone(),
        });

        let mut cursor_reset_attempts: u8 = 0;

        let session_elapsed = loop {
            let connected_at = Instant::now();
            let consumer = JetstreamConsumer::new(
                consumer_config.clone(),
                handler.clone(),
                cursor_saver.clone(),
            );

            match consumer.run(cancel_token.clone()).await {
                Ok(()) if cancel_token.is_cancelled() => {
                    info!("Jetstream consumer exited gracefully");
                    if let Err(e) = cursor_saver.flush().await {
                        error!("Failed to flush Jetstream cursor on shutdown: {}", e);
                    }
                    return Ok(());
                }
                Ok(()) => {
                    warn!(
                        "Jetstream consumer for {} exited unexpectedly, restarting...",
                        endpoint
                    );
                    break connected_at.elapsed();
                }
                Err(ConsumerError::Refused {
                    source: PreUpgradeError::CursorTooOld { floor_seq, message },
                }) => {
                    if connected_at.elapsed() >= STABLE_CONNECTION {
                        cursor_reset_attempts = 0;
                    }
                    let next_cursor = if cursor_reset_attempts == 0 && floor_seq.is_some() {
                        cursor_reset_attempts = 1;
                        floor_seq
                    } else if cursor_reset_attempts < 2 {
                        cursor_reset_attempts = 2;
                        None
                    } else {
                        error!(
                            "Jetstream endpoint {} still refused cursor after resetting to live tip: {}",
                            endpoint, message
                        );
                        break connected_at.elapsed();
                    };
                    match next_cursor {
                        Some(floor) => {
                            warn!(
                                "Jetstream endpoint {} refused stale cursor ({}); resetting cursor to floor_seq {}",
                                endpoint, message, floor
                            );
                        }
                        None => {
                            warn!(
                                "Jetstream endpoint {} refused stale cursor ({}); resetting cursor to live tip",
                                endpoint, message
                            );
                        }
                    }
                    cursor_saver.reset(next_cursor).await;
                }
                Err(e) => {
                    error!("Jetstream endpoint {} failed: {}", endpoint, e);
                    break connected_at.elapsed();
                }
            }
        };

        // Save the debounced cursor so a reconnect replays as little as
        // possible.
        if let Err(e) = cursor_saver.flush().await {
            error!("Failed to flush Jetstream cursor before reconnect: {}", e);
        }
        if session_elapsed >= STABLE_CONNECTION {
            backoff_attempt = 0;
        }

        backoff_attempt += 1;
        let backoff = calculate_backoff(backoff_attempt);
        error!(
            "Jetstream consumer for {} stopped. Retrying in {:?}",
            endpoint, backoff
        );
        tokio::select! {
            _ = cancel_token.cancelled() => {
                if let Err(e) = cursor_saver.flush().await {
                    error!("Failed to flush Jetstream cursor on shutdown: {}", e);
                }
                return Ok(());
            }
            _ = sleep(backoff) => {}
        }
    }
}

fn calculate_backoff(attempt: u32) -> Duration {
    let secs = 2u64
        .saturating_pow(attempt.min(8))
        .min(MAX_BACKOFF.as_secs());
    Duration::from_secs(secs.max(1))
}

#[derive(Clone, Copy, Debug)]
enum CursorState {
    /// Not yet loaded from DB; carries the startup snapshot as a fallback.
    Initial(Option<i64>),
    /// Authoritative in-memory cursor (loaded from DB, updated by `store()`,
    /// or explicitly reset after `CursorTooOld`).
    Known(Option<i64>),
}

struct CursorSaver {
    pool: DbPool,
    last_write: Mutex<Option<Instant>>,
    state: Mutex<CursorState>,
}

impl CursorSaver {
    fn new(pool: DbPool, initial_cursor: Option<i64>) -> Self {
        Self {
            pool,
            last_write: Mutex::new(None),
            state: Mutex::new(CursorState::Initial(initial_cursor)),
        }
    }

    async fn reset(&self, cursor: Option<i64>) {
        *self.state.lock().await = CursorState::Known(cursor);
        match cursor {
            Some(seq) => match system_state::save_jetstream_cursor(&self.pool, seq).await {
                Ok(()) => {
                    *self.last_write.lock().await = Some(Instant::now());
                }
                Err(e) => {
                    error!("Failed to persist reset Jetstream cursor {}: {}", seq, e);
                }
            },
            None => {
                if let Err(e) = system_state::delete_jetstream_cursor(&self.pool).await {
                    error!("Failed to delete stale Jetstream cursor: {}", e);
                }
                // Force the next received live cursor to overwrite any stale DB
                // value immediately instead of waiting for the debounce window.
                *self.last_write.lock().await = None;
            }
        }
    }

    /// Persists the debounced cursor to the database so a restart or reconnect
    /// replays as little as possible.
    async fn flush(&self) -> anyhow::Result<()> {
        let cursor = match *self.state.lock().await {
            CursorState::Known(Some(cursor)) => Some(cursor),
            CursorState::Initial(_) | CursorState::Known(None) => None,
        };
        if let Some(cursor) = cursor {
            system_state::save_jetstream_cursor(&self.pool, cursor).await?;
            *self.last_write.lock().await = Some(Instant::now());
        }

        Ok(())
    }
}

#[async_trait::async_trait]
impl CursorStore for CursorSaver {
    async fn load(&self, _source: &str) -> Result<Option<i64>, String> {
        let fallback = match *self.state.lock().await {
            CursorState::Known(cursor) => return Ok(cursor),
            CursorState::Initial(fallback) => fallback,
        };

        match system_state::get_jetstream_cursor(&self.pool).await {
            Ok(fresh) => {
                *self.state.lock().await = CursorState::Known(fresh);
                Ok(fresh)
            }
            Err(e) => {
                error!("Failed to load Jetstream cursor: {}", e);
                Ok(fallback)
            }
        }
    }

    async fn store(&self, _source: &str, seq: i64) -> Result<(), String> {
        *self.state.lock().await = CursorState::Known(Some(seq));

        let should_write = match *self.last_write.lock().await {
            None => true,
            Some(t) => t.elapsed() >= CURSOR_SAVE_DEBOUNCE,
        };

        if should_write {
            system_state::save_jetstream_cursor(&self.pool, seq)
                .await
                .map_err(|e| e.to_string())?;
            *self.last_write.lock().await = Some(Instant::now());
        }

        Ok(())
    }
}

struct JetstreamEventHandler {
    pool: DbPool,
    bluesky_client: BlueskyClient,
    notify: Arc<Notify>,
}

#[async_trait::async_trait]
impl EventSink for JetstreamEventHandler {
    async fn deliver(&self, frame: Frame) -> Result<Ack, String> {
        let Frame::Commit(commit) = frame else {
            return Ok(Ack);
        };

        if commit.operation != Operation::Create {
            return Ok(Ack);
        }

        match commit.collection.as_str() {
            "app.bsky.feed.post" => {
                let post_event = match PostCreateEvent::from_commit(&commit) {
                    Ok(post_event) => post_event,
                    Err(e) => {
                        warn!("Invalid record: {}", e);
                        return Ok(Ack);
                    }
                };
                let at_proto_uri = build_at_proto_uri(&commit.did, &commit.rkey);

                match self
                    .bluesky_client
                    .is_self_thread(&post_event.record.reply, &commit.did)
                    .await
                {
                    Ok(true) => {}
                    Ok(false) => {
                        warn!(
                            "Skipping post {} because it is not a self thread",
                            at_proto_uri
                        );
                        return Ok(Ack);
                    }
                    Err(SelfThreadError::Permanent(e)) => {
                        warn!(
                            "Skipping post {} due to permanent error checking self thread: {}",
                            at_proto_uri, e
                        );
                        return Ok(Ack);
                    }
                    Err(SelfThreadError::Transient(e)) => {
                        // Transient Bluesky failure: refuse the frame so the
                        // consumer leaves the cursor put and re-delivers it
                        // after reconnecting.
                        error!("Error checking self thread: {}", e);
                        return Err(e.to_string());
                    }
                }

                self.enqueue_event(&QueuedEventType::Post(Box::new(post_event)))
                    .await
                    .map_err(|e| e.to_string())?;
            }
            "app.bsky.feed.repost" => {
                let repost_event = match RepostCreateEvent::from_commit(&commit) {
                    Ok(repost_event) => repost_event,
                    Err(e) => {
                        warn!("Invalid record: {}", e);
                        return Ok(Ack);
                    }
                };

                self.enqueue_event(&QueuedEventType::Repost(repost_event))
                    .await
                    .map_err(|e| e.to_string())?;
            }
            _ => {}
        }

        Ok(Ack)
    }
}

impl JetstreamEventHandler {
    async fn enqueue_event(&self, event: &QueuedEventType) -> anyhow::Result<()> {
        let json = serde_json::to_value(event).map_err(|e| {
            error!("Error handling Jetstream event: {}", e);
            anyhow::anyhow!("Failed to serialize event: {}", e)
        })?;
        queued_event::add_queued_event(&self.pool, &json)
            .await
            .map_err(|e| {
                error!("Error handling Jetstream event: {}", e);
                e
            })?;
        self.notify.notify_one();
        Ok(())
    }
}
