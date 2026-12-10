use sqlx::Error as SqlxError;

use crate::database::DbPool;

pub async fn exists(pool: &DbPool, did: &str, rkey: &str) -> Result<bool, SqlxError> {
    let row = sqlx::query_scalar!(
        "SELECT rkey FROM processed_reposts WHERE did = ? AND rkey = ?",
        did,
        rkey
    )
    .fetch_optional(pool)
    .await?;

    Ok(row.is_some())
}

pub async fn insert(pool: &DbPool, did: &str, rkey: &str) -> Result<(), SqlxError> {
    sqlx::query!(
        "INSERT INTO processed_reposts (did, rkey) VALUES (?, ?)",
        did,
        rkey
    )
    .execute(pool)
    .await?;

    Ok(())
}
