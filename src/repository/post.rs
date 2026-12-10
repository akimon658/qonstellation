use crate::database::DbPool;
use crate::repository::RepositoryError;
use sqlx::Error as SqlxError;
use uuid::Uuid;

pub async fn get_traq_message_id_by_at_proto_uri(
    pool: &DbPool,
    at_proto_uri: &str,
) -> Result<Option<Uuid>, RepositoryError> {
    let row = sqlx::query_scalar!(
        "SELECT traq_message_id FROM posts WHERE at_proto_uri = ?",
        at_proto_uri
    )
    .fetch_optional(pool)
    .await?;

    let Some(bytes) = row else {
        return Ok(None);
    };
    let id = Uuid::from_slice(&bytes).map_err(|source| RepositoryError::InvalidUuid {
        column: "traq_message_id",
        source,
    })?;
    Ok(Some(id))
}

pub async fn save_post_metadata(
    pool: &DbPool,
    at_proto_uri: &str,
    traq_message_id: Uuid,
) -> Result<(), SqlxError> {
    sqlx::query!(
        "INSERT INTO posts (at_proto_uri, traq_message_id) VALUES (?, ?) ON DUPLICATE KEY UPDATE traq_message_id = ?",
        at_proto_uri, traq_message_id, traq_message_id
    )
    .execute(pool)
    .await?;

    Ok(())
}
