use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use atproto_record::aturi::ATURI;
use image::ImageError;
use reqwest::Error as ReqwestError;
use sqlx::Error as SqlxError;
use thiserror::Error;
use tokio::sync::{Mutex, Notify};
use tokio::time::sleep;
use tracing::{error, info, warn};
use uuid::{Error as UuidError, Uuid};

use crate::app_config::config::Config;
use crate::database::DbPool;
use crate::model::bluesky_types::{build_at_proto_uri, get_bluesky_post_url};
use crate::model::post_event::{
    MediaEmbed, PostCreateEvent, PostEmbed, QueuedEventType, RepostCreateEvent,
};
use crate::repository::{self, RepositoryError};
use crate::service::bluesky_client::BlueskyClientError;
use crate::service::file_uploader::FileUploadError;
use crate::service::message_builder::MessageBuildError;
use crate::service::{bluesky_client, file_uploader, message_builder};

const MAX_RETRY: usize = 25;
const MAX_TIMEOUT_MS: u64 = 60 * 60 * 1000;

#[derive(Debug, Error)]
enum WorkerError {
    #[error(transparent)]
    Database(#[from] SqlxError),
    #[error("Failed to parse queued event: {0}")]
    ParseQueuedEvent(#[source] serde_json::Error),
    #[error("Failed to load user setting for {did}: {source}")]
    LoadUserSetting {
        did: String,
        #[source]
        source: RepositoryError,
    },
    #[error("Failed to download {media_kind} blob {cid}: {source}")]
    DownloadBlob {
        media_kind: &'static str,
        cid: String,
        #[source]
        source: BlueskyClientError,
    },
    #[error("Failed to resize image {cid}: {source}")]
    ResizeImage {
        cid: String,
        #[source]
        source: ImageError,
    },
    #[error("Failed to upload {media_kind} {cid}: {source}")]
    UploadMedia {
        media_kind: &'static str,
        cid: String,
        #[source]
        source: FileUploadError,
    },
    #[error(transparent)]
    BuildMessage(#[from] MessageBuildError),
    #[error(transparent)]
    PostHttp(#[from] ReqwestError),
    #[error("Failed to post message: {0}")]
    PostApiError(String),
    #[error("Missing message ID in response")]
    MissingMessageId,
    #[error("Invalid message ID format '{message_id}': {source}")]
    InvalidMessageId {
        message_id: String,
        #[source]
        source: UuidError,
    },
}

#[derive(Clone)]
pub struct Worker {
    pool: DbPool,
    config: Config,
    http_client: reqwest::Client,
    notify: Arc<Notify>,
    running: Arc<Mutex<bool>>,
}

impl Worker {
    pub fn new(pool: DbPool, config: Config, http_client: reqwest::Client) -> Self {
        Self {
            pool,
            config,
            http_client,
            notify: Arc::new(Notify::new()),
            running: Arc::new(Mutex::new(true)),
        }
    }

    pub async fn shutdown(&self) {
        *self.running.lock().await = false;
        self.notify.notify_one();
    }

    pub fn notify_handle(&self) -> Arc<Notify> {
        self.notify.clone()
    }

    pub async fn run(&self) {
        let mut attempt = 0;
        let mut bluesky_client: Option<bluesky_client::BlueskyClient> = None;

        loop {
            let is_running: bool = *self.running.lock().await;
            if !is_running {
                break;
            }

            // Lazily (re)create the shared Bluesky client so we log in once
            // instead of on every queued event.
            if bluesky_client.is_none() {
                match bluesky_client::BlueskyClient::new(&self.config).await {
                    Ok(client) => {
                        bluesky_client = Some(client);
                    }
                    Err(e) => {
                        attempt += 1;
                        let timeout = calculate_backoff(attempt);
                        error!(
                            "Bluesky client creation failed (attempt {}): {}. Retrying in {:?}",
                            attempt, e, timeout
                        );
                        sleep(timeout).await;
                        if attempt >= MAX_RETRY {
                            error!(
                                "Max retry ({}) exceeded for client creation, resetting counter",
                                MAX_RETRY
                            );
                            attempt = 0;
                        }
                        continue;
                    }
                }
            }
            let client = match bluesky_client.clone() {
                Some(c) => c,
                None => continue,
            };

            match self.process_next_event(&client).await {
                Ok(true) => {
                    attempt = 0;
                }
                Ok(false) => {
                    attempt = 0;
                    tokio::select! {
                        _ = self.notify.notified() => {}
                        _ = sleep(Duration::from_secs(5)) => {}
                    }
                }
                Err(e) => {
                    attempt += 1;
                    // Drop the cached client so the next attempt re-logins.
                    // This avoids reusing a client with an expired/broken session.
                    bluesky_client = None;
                    let timeout = calculate_backoff(attempt);
                    error!(
                        "Event processing failed (attempt {}): {}. Retrying in {:?}",
                        attempt, e, timeout
                    );
                    sleep(timeout).await;

                    if attempt >= MAX_RETRY {
                        // DLQ: skip the poison event so one persistent failure
                        // doesn't block the queue for all users.
                        error!("Max retry ({}) exceeded, skipping oldest event", MAX_RETRY);
                        match repository::queued_event::get_oldest_queued_event(&self.pool).await {
                            Ok(Some(ev)) => {
                                if let Err(del_err) =
                                    repository::queued_event::delete_queued_event(&self.pool, ev.id)
                                        .await
                                {
                                    error!("Failed to delete poison event {}: {}", ev.id, del_err);
                                } else {
                                    warn!("Skipped poison event id={}", ev.id);
                                }
                            }
                            Ok(None) => {}
                            Err(db_err) => {
                                error!("Failed to fetch oldest event for skip: {}", db_err);
                            }
                        }
                        attempt = 0;
                    }
                }
            }
        }

        info!("Event queue worker shutting down...");
    }

    async fn process_next_event(
        &self,
        bluesky_client: &bluesky_client::BlueskyClient,
    ) -> Result<bool, WorkerError> {
        let event = match repository::queued_event::get_oldest_queued_event(&self.pool).await? {
            Some(e) => e,
            None => return Ok(false),
        };

        info!("Processing queued event id={}", event.id);

        let event_type: QueuedEventType = serde_json::from_value(event.event_json.clone())
            .map_err(WorkerError::ParseQueuedEvent)?;

        match event_type {
            QueuedEventType::Post(post_event) => {
                self.process_post_event(&post_event, event.id, bluesky_client)
                    .await
            }
            QueuedEventType::Repost(repost_event) => {
                self.process_repost_event(&repost_event, event.id).await
            }
        }
    }

    async fn process_post_event(
        &self,
        post_event: &PostCreateEvent,
        event_id: i64,
        bluesky_client: &bluesky_client::BlueskyClient,
    ) -> Result<bool, WorkerError> {
        let did = &post_event.did;
        let rkey = &post_event.rkey;
        let record = &post_event.record;

        let (user_id, target_channel_id) =
            match repository::user::get_user_setting_by_did(&self.pool, did).await {
                Ok(setting) => setting,
                Err(RepositoryError::Database(SqlxError::RowNotFound)) => {
                    warn!(
                        "No user setting found for DID {}, dropping event {}",
                        did, event_id
                    );
                    repository::queued_event::delete_queued_event(&self.pool, event_id).await?;
                    return Ok(true);
                }
                Err(source) => {
                    // Transient DB error: retry without deleting.
                    return Err(WorkerError::LoadUserSetting {
                        did: did.clone(),
                        source,
                    });
                }
            };

        let at_proto_uri = build_at_proto_uri(did, rkey);

        if let Ok(Some(_)) =
            repository::post::get_traq_message_id_by_at_proto_uri(&self.pool, &at_proto_uri).await
        {
            warn!("Post already exists: {}", at_proto_uri);
            repository::queued_event::delete_queued_event(&self.pool, event_id).await?;
            return Ok(true);
        }

        let access_token = repository::user::get_user_access_token(&self.pool, user_id).await?;

        let mut file_ids = Vec::new();
        if let Some(ref embed) = record.embed {
            match embed {
                PostEmbed::Images { images } => {
                    for image in images {
                        let file_id = self
                            .fetch_and_upload_image(
                                bluesky_client,
                                did,
                                &image.image.cid,
                                &target_channel_id.to_string(),
                                &access_token,
                            )
                            .await?;
                        file_ids.push(file_id);
                    }
                }
                PostEmbed::Video { video } => {
                    let file_id = self
                        .fetch_and_upload_video(
                            bluesky_client,
                            did,
                            &video.video.cid,
                            &target_channel_id.to_string(),
                            &access_token,
                        )
                        .await?;
                    file_ids.push(file_id);
                }
                PostEmbed::RecordWithMedia { media, .. } => match media {
                    MediaEmbed::Images { images } => {
                        for image in images {
                            let file_id = self
                                .fetch_and_upload_image(
                                    bluesky_client,
                                    did,
                                    &image.image.cid,
                                    &target_channel_id.to_string(),
                                    &access_token,
                                )
                                .await?;
                            file_ids.push(file_id);
                        }
                    }
                    MediaEmbed::Video { video } => {
                        let file_id = self
                            .fetch_and_upload_video(
                                bluesky_client,
                                did,
                                &video.video.cid,
                                &target_channel_id.to_string(),
                                &access_token,
                            )
                            .await?;
                        file_ids.push(file_id);
                    }
                },
                PostEmbed::Record { .. } => {
                    // No media to upload for record-only embeds
                }
            }
        }

        let builder = message_builder::MessageBuilder::new(
            target_channel_id.to_string(),
            access_token.clone(),
        );
        let message = builder
            .build(
                &self.pool,
                &self.config,
                &self.http_client,
                record,
                Some(&file_ids),
            )
            .await?;

        let traq_message_id = post_to_traq(
            &self.http_client,
            &self.config,
            &target_channel_id.to_string(),
            &message,
            &access_token,
        )
        .await?;

        repository::post::save_post_metadata(&self.pool, &at_proto_uri, traq_message_id).await?;

        info!("Posted to traQ: message_id={}", traq_message_id);

        repository::queued_event::delete_queued_event(&self.pool, event_id).await?;
        Ok(true)
    }

    async fn process_repost_event(
        &self,
        repost_event: &RepostCreateEvent,
        event_id: i64,
    ) -> Result<bool, WorkerError> {
        let did = &repost_event.did;
        let rkey = &repost_event.rkey;

        let (user_id, target_channel_id) =
            match repository::user::get_user_setting_by_did(&self.pool, did).await {
                Ok(setting) => setting,
                Err(RepositoryError::Database(SqlxError::RowNotFound)) => {
                    warn!(
                        "No user setting found for DID {}, dropping event {}",
                        did, event_id
                    );
                    repository::queued_event::delete_queued_event(&self.pool, event_id).await?;
                    return Ok(true);
                }
                Err(source) => {
                    // Transient DB error: retry without deleting.
                    return Err(WorkerError::LoadUserSetting {
                        did: did.clone(),
                        source,
                    });
                }
            };

        if repository::repost::exists(&self.pool, did, rkey).await? {
            warn!("Repost already processed: {}/{}", did, rkey);
            repository::queued_event::delete_queued_event(&self.pool, event_id).await?;
            return Ok(true);
        }

        let subject_uri = match ATURI::from_str(&repost_event.subject_uri) {
            Ok(uri) if uri.collection == "app.bsky.feed.post" => uri,
            Ok(uri) => {
                warn!(
                    "Skipping repost {}: unsupported subject collection {}",
                    repost_event.subject_uri, uri.collection
                );
                repository::queued_event::delete_queued_event(&self.pool, event_id).await?;
                return Ok(true);
            }
            Err(e) => {
                warn!(
                    "Skipping repost with invalid subject URI {}: {}",
                    repost_event.subject_uri, e
                );
                repository::queued_event::delete_queued_event(&self.pool, event_id).await?;
                return Ok(true);
            }
        };

        let access_token = repository::user::get_user_access_token(&self.pool, user_id).await?;
        let url = get_bluesky_post_url(&subject_uri);

        let traq_message_id = post_to_traq(
            &self.http_client,
            &self.config,
            &target_channel_id.to_string(),
            &url,
            &access_token,
        )
        .await?;

        repository::repost::insert(&self.pool, did, rkey).await?;

        info!("Posted repost to traQ: message_id={}", traq_message_id);

        repository::queued_event::delete_queued_event(&self.pool, event_id).await?;
        Ok(true)
    }

    async fn fetch_and_upload_image(
        &self,
        bluesky_client: &bluesky_client::BlueskyClient,
        did: &str,
        cid: &str,
        channel_id: &str,
        access_token: &str,
    ) -> Result<String, WorkerError> {
        let data = bluesky_client.get_blob(did, cid).await.map_err(|source| {
            WorkerError::DownloadBlob {
                media_kind: "image",
                cid: cid.to_string(),
                source,
            }
        })?;
        let (resized, filename, content_type) =
            file_uploader::resize_image(&data).map_err(|source| WorkerError::ResizeImage {
                cid: cid.to_string(),
                source,
            })?;
        file_uploader::upload_file(
            &self.http_client,
            &self.config,
            channel_id,
            &resized,
            filename,
            content_type,
            access_token,
        )
        .await
        .map_err(|source| WorkerError::UploadMedia {
            media_kind: "image",
            cid: cid.to_string(),
            source,
        })
    }

    async fn fetch_and_upload_video(
        &self,
        bluesky_client: &bluesky_client::BlueskyClient,
        did: &str,
        cid: &str,
        channel_id: &str,
        access_token: &str,
    ) -> Result<String, WorkerError> {
        let data = bluesky_client.get_blob(did, cid).await.map_err(|source| {
            WorkerError::DownloadBlob {
                media_kind: "video",
                cid: cid.to_string(),
                source,
            }
        })?;
        file_uploader::upload_file(
            &self.http_client,
            &self.config,
            channel_id,
            &data,
            "video.mp4",
            "video/mp4",
            access_token,
        )
        .await
        .map_err(|source| WorkerError::UploadMedia {
            media_kind: "video",
            cid: cid.to_string(),
            source,
        })
    }
}

async fn post_to_traq(
    http_client: &reqwest::Client,
    config: &Config,
    channel_id: &str,
    content: &str,
    access_token: &str,
) -> Result<Uuid, WorkerError> {
    let url = format!(
        "{}/api/v3/channels/{}/messages",
        config.traq_base_url, channel_id
    );

    let body = serde_json::json!({
        "content": content,
    });

    let response = http_client
        .post(&url)
        .bearer_auth(access_token)
        .json(&body)
        .send()
        .await?;

    if !response.status().is_success() {
        let text = response.text().await?;
        return Err(WorkerError::PostApiError(text));
    }

    let json: serde_json::Value = response.json().await?;
    let message_id = json["id"].as_str().ok_or(WorkerError::MissingMessageId)?;

    Uuid::parse_str(message_id).map_err(|source| WorkerError::InvalidMessageId {
        message_id: message_id.to_string(),
        source,
    })
}

fn calculate_backoff(attempt: usize) -> Duration {
    let timeout_ms = (2u64.pow(attempt.min(31) as u32).saturating_mul(100)).min(MAX_TIMEOUT_MS);
    Duration::from_millis(timeout_ms)
}
