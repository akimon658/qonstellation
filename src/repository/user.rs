use sqlx::Error as SqlxError;
use uuid::Uuid;

use crate::database::DbPool;
use crate::repository::RepositoryError;

pub async fn get_all_dids(pool: &DbPool) -> Result<Vec<String>, SqlxError> {
    let rows = sqlx::query_scalar!("SELECT did FROM user_settings")
        .fetch_all(pool)
        .await?;

    Ok(rows)
}

pub async fn get_user_setting_by_did(
    pool: &DbPool,
    did: &str,
) -> Result<Option<(Uuid, Uuid)>, RepositoryError> {
    let row = sqlx::query!(
        "SELECT user_id, target_channel_id FROM user_settings WHERE did = ?",
        did
    )
    .fetch_optional(pool)
    .await?;

    let Some(row) = row else {
        return Ok(None);
    };
    let user_id =
        Uuid::from_slice(&row.user_id).map_err(|source| RepositoryError::InvalidUuid {
            column: "user_id",
            source,
        })?;
    let target_channel_id = Uuid::from_slice(&row.target_channel_id).map_err(|source| {
        RepositoryError::InvalidUuid {
            column: "target_channel_id",
            source,
        }
    })?;
    Ok(Some((user_id, target_channel_id)))
}

pub async fn get_user_setting_by_user_id(
    pool: &DbPool,
    user_id: Uuid,
) -> Result<Option<(String, Uuid)>, RepositoryError> {
    let row = sqlx::query!(
        "SELECT did, target_channel_id FROM user_settings WHERE user_id = ?",
        user_id
    )
    .fetch_optional(pool)
    .await?;

    let Some(r) = row else {
        return Ok(None);
    };
    let target_channel_id =
        Uuid::from_slice(&r.target_channel_id).map_err(|source| RepositoryError::InvalidUuid {
            column: "target_channel_id",
            source,
        })?;
    Ok(Some((r.did, target_channel_id)))
}

pub async fn save_user_settings(
    pool: &DbPool,
    user_id: Uuid,
    did: &str,
    target_channel_id: Uuid,
) -> Result<(), SqlxError> {
    sqlx::query!(
        "INSERT INTO user_settings (user_id, did, target_channel_id) VALUES (?, ?, ?) ON DUPLICATE KEY UPDATE did = ?, target_channel_id = ?",
        user_id, did, target_channel_id, did, target_channel_id
    )
    .execute(pool)
    .await?;

    Ok(())
}

pub async fn get_user_access_token(pool: &DbPool, user_id: Uuid) -> Result<String, SqlxError> {
    let token = sqlx::query_scalar!(
        "SELECT access_token FROM user_tokens WHERE user_id = ?",
        user_id
    )
    .fetch_one(pool)
    .await?;

    Ok(token)
}

pub async fn save_user(pool: &DbPool, user_id: Uuid) -> Result<(), SqlxError> {
    sqlx::query!(
        "INSERT INTO users (id) VALUES (?) ON DUPLICATE KEY UPDATE id = id",
        user_id
    )
    .execute(pool)
    .await?;

    Ok(())
}

pub async fn save_user_tokens(
    pool: &DbPool,
    user_id: Uuid,
    access_token: &str,
) -> Result<(), SqlxError> {
    sqlx::query!(
        "INSERT INTO user_tokens (user_id, access_token) VALUES (?, ?) ON DUPLICATE KEY UPDATE access_token = ?",
        user_id, access_token, access_token
    )
    .execute(pool)
    .await?;

    Ok(())
}
