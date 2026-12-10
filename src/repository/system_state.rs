use sqlx::Error as SqlxError;

use crate::database::DbPool;
use crate::model::jetstream::JETSTREAM_CURSOR_KEY;

pub async fn get_jetstream_cursor(pool: &DbPool) -> Result<Option<i64>, SqlxError> {
    let row = sqlx::query_scalar!(
        "SELECT value FROM system_states WHERE `key` = ?",
        JETSTREAM_CURSOR_KEY
    )
    .fetch_optional(pool)
    .await?;

    Ok(row)
}

pub async fn save_jetstream_cursor(pool: &DbPool, cursor: i64) -> Result<(), SqlxError> {
    sqlx::query!(
        "INSERT INTO system_states (`key`, value) VALUES (?, ?) ON DUPLICATE KEY UPDATE value = ?",
        JETSTREAM_CURSOR_KEY,
        cursor,
        cursor
    )
    .execute(pool)
    .await?;

    Ok(())
}

pub async fn delete_jetstream_cursor(pool: &DbPool) -> Result<(), SqlxError> {
    sqlx::query!(
        "DELETE FROM system_states WHERE `key` = ?",
        JETSTREAM_CURSOR_KEY
    )
    .execute(pool)
    .await?;

    Ok(())
}
