use base64::{DecodeError, Engine, engine::general_purpose};
use std::env;
use std::num::ParseIntError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("Missing or invalid environment variable {name}: {source}")]
    EnvVar {
        name: &'static str,
        #[source]
        source: env::VarError,
    },
    #[error("QONSTELLATION_JWT_SECRET is not valid base64: {0}")]
    InvalidJwtSecret(#[source] DecodeError),
    #[error("DB_PORT is not a valid port number: {0}")]
    InvalidDbPort(#[source] ParseIntError),
}

fn required_env(name: &'static str) -> Result<String, ConfigError> {
    env::var(name).map_err(|source| ConfigError::EnvVar { name, source })
}

#[derive(Clone)]
pub struct Config {
    pub bluesky_account_identifier: String,
    pub bluesky_app_password: String,
    pub bluesky_hosting_provider: String,
    pub db_host: String,
    pub db_port: u16,
    pub db_user: String,
    pub db_password: String,
    pub db_name: String,
    pub jwt_secret: Vec<u8>,
    pub traq_base_url: String,
    pub traq_client_id: String,
    pub traq_client_secret: String,
}

impl Config {
    pub fn from_env() -> Result<Self, ConfigError> {
        let jwt_secret_b64 = required_env("QONSTELLATION_JWT_SECRET")?;
        let jwt_secret = general_purpose::STANDARD
            .decode(&jwt_secret_b64)
            .map_err(ConfigError::InvalidJwtSecret)?;

        Ok(Self {
            bluesky_account_identifier: required_env("BLUESKY_ACCOUNT_IDENTIFIER")?,
            bluesky_app_password: required_env("BLUESKY_APP_PASSWORD")?,
            bluesky_hosting_provider: env::var("BLUESKY_HOSTING_PROVIDER")
                .unwrap_or_else(|_| "https://bsky.social".to_string()),
            db_host: env::var("DB_HOST").unwrap_or_else(|_| "localhost".to_string()),
            db_port: env::var("DB_PORT")
                .unwrap_or_else(|_| "3306".to_string())
                .parse()
                .map_err(ConfigError::InvalidDbPort)?,
            db_user: env::var("DB_USER").unwrap_or_else(|_| "root".to_string()),
            db_password: env::var("DB_PASSWORD").unwrap_or_else(|_| "password".to_string()),
            db_name: env::var("DB_NAME").unwrap_or_else(|_| "qonstellation".to_string()),
            jwt_secret,
            traq_base_url: env::var("TRAQ_BASE_URL")
                .unwrap_or_else(|_| "http://localhost:3000".to_string()),
            traq_client_id: required_env("TRAQ_CLIENT_ID")?,
            traq_client_secret: required_env("TRAQ_CLIENT_SECRET")?,
        })
    }
}
