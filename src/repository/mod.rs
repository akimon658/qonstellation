pub mod post;
pub mod queued_event;
pub mod repost;
pub mod system_state;
pub mod user;

use sqlx::Error as SqlxError;
use thiserror::Error;
use uuid::Error as UuidError;

#[derive(Debug, Error)]
pub enum RepositoryError {
    #[error(transparent)]
    Database(#[from] SqlxError),
    #[error("Invalid UUID bytes in {column}: {source}")]
    InvalidUuid {
        column: &'static str,
        #[source]
        source: UuidError,
    },
}
