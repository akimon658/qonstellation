use std::error::Error as StdError;
use std::fmt::Debug;
use std::sync::Arc;

use crate::app_config::config::Config;
use crate::model::post_event::ReplyRef;
use atrium_api::agent::atp_agent::{AtpAgent, store::MemorySessionStore};
use atrium_api::app::bsky::feed::defs::{ThreadViewPost, ThreadViewPostParentRefs};
use atrium_api::app::bsky::feed::get_post_thread::{
    Error as GetPostThreadError, OutputThreadRefs, ParametersData as GetPostThreadParams,
};
use atrium_api::com::atproto::server::create_session::Error as CreateSessionError;
use atrium_api::com::atproto::sync::get_blob::{
    Error as GetBlobError, ParametersData as GetBlobParams,
};
use atrium_api::types::Union;
use atrium_api::xrpc::error::{Error as XrpcError, XrpcErrorKind};
use atrium_api::xrpc::{HttpClient, XrpcClient};
use http::{Request, Response, StatusCode};
use reqwest::Client as ReqwestClient;
use reqwest::Error as ReqwestError;
use thiserror::Error;
use tokio::sync::{Mutex, RwLock};
use tracing::warn;

const MAX_PARENT_HEIGHT: u16 = 1000;

type BlueskyAgent = AtpAgent<MemorySessionStore, ReqwestXrpcClient>;

struct ReqwestXrpcClient {
    base_uri: String,
    client: ReqwestClient,
}

impl ReqwestXrpcClient {
    fn new(base_uri: String) -> Result<Self, ReqwestError> {
        let client = ReqwestClient::builder().build()?;
        Ok(Self { base_uri, client })
    }
}

impl HttpClient for ReqwestXrpcClient {
    async fn send_http(
        &self,
        request: Request<Vec<u8>>,
    ) -> Result<Response<Vec<u8>>, Box<dyn StdError + Send + Sync + 'static>> {
        let response = self.client.execute(request.try_into()?).await?;
        let mut builder = Response::builder().status(response.status());
        for (name, value) in response.headers() {
            builder = builder.header(name, value);
        }
        builder
            .body(response.bytes().await?.to_vec())
            .map_err(Into::into)
    }
}

impl XrpcClient for ReqwestXrpcClient {
    fn base_uri(&self) -> String {
        self.base_uri.clone()
    }
}

#[derive(Debug, Error)]
pub enum BlueskyClientError {
    #[error("Failed to build HTTP client: {0}")]
    BuildHttpClient(#[source] ReqwestError),
    #[error("Failed to login: {0}")]
    Login(#[source] Box<XrpcError<CreateSessionError>>),
    #[error("Invalid CID: {0}")]
    InvalidCid(String),
    #[error("Invalid DID: {0}")]
    InvalidDid(String),
    #[error("Failed to get blob: {0}")]
    GetBlob(#[source] Box<XrpcError<GetBlobError>>),
}

#[derive(Debug, Error)]
pub enum SelfThreadFailure {
    #[error("Invalid depth: {0}")]
    InvalidDepth(String),
    #[error("Invalid parent_height: {0}")]
    InvalidParentHeight(String),
    #[error(transparent)]
    Relogin(BlueskyClientError),
    #[error("Failed to get post thread: {0}")]
    GetPostThread(#[source] Box<XrpcError<GetPostThreadError>>),
}

#[derive(Debug, Error)]
pub enum SelfThreadError {
    /// Permanent failure for this post (e.g. parent deleted or malformed URI);
    /// retrying would never succeed.
    #[error(transparent)]
    Permanent(SelfThreadFailure),
    /// Transient failure (network, 5xx, rate limit, auth) worth retrying.
    #[error(transparent)]
    Transient(SelfThreadFailure),
}

struct BlueskyCredentials {
    hosting_provider: String,
    identifier: String,
    app_password: String,
}

#[derive(Clone)]
pub struct BlueskyClient {
    credentials: Arc<BlueskyCredentials>,
    state: Arc<RwLock<(u64, Arc<BlueskyAgent>)>>,
    relogin_lock: Arc<Mutex<()>>,
}

impl BlueskyClient {
    pub async fn new(config: &Config) -> Result<Self, BlueskyClientError> {
        let credentials = Arc::new(BlueskyCredentials {
            hosting_provider: config.bluesky_hosting_provider.clone(),
            identifier: config.bluesky_account_identifier.clone(),
            app_password: config.bluesky_app_password.clone(),
        });
        let agent = Self::build_agent(&credentials).await?;

        Ok(Self {
            credentials,
            state: Arc::new(RwLock::new((0, agent))),
            relogin_lock: Arc::new(Mutex::new(())),
        })
    }

    async fn build_agent(
        credentials: &BlueskyCredentials,
    ) -> Result<Arc<BlueskyAgent>, BlueskyClientError> {
        let xrpc_client = ReqwestXrpcClient::new(credentials.hosting_provider.clone())
            .map_err(BlueskyClientError::BuildHttpClient)?;
        let agent = AtpAgent::new(xrpc_client, MemorySessionStore::default());

        agent
            .login(&credentials.identifier, &credentials.app_password)
            .await
            .map_err(|e| BlueskyClientError::Login(Box::new(e)))?;

        Ok(Arc::new(agent))
    }

    async fn current_agent(&self) -> (u64, Arc<BlueskyAgent>) {
        let guard = self.state.read().await;
        (guard.0, Arc::clone(&guard.1))
    }

    async fn relogin(
        &self,
        failed_generation: u64,
    ) -> Result<Arc<BlueskyAgent>, BlueskyClientError> {
        let _guard = self.relogin_lock.lock().await;
        {
            let state = self.state.read().await;
            if state.0 != failed_generation {
                return Ok(Arc::clone(&state.1));
            }
        }

        warn!("Bluesky session authentication failed; re-logging in");
        let agent = Self::build_agent(&self.credentials).await?;
        let mut state = self.state.write().await;
        state.0 = state.0.wrapping_add(1);
        state.1 = Arc::clone(&agent);
        Ok(agent)
    }

    pub async fn get_blob(&self, did: &str, cid: &str) -> Result<Vec<u8>, BlueskyClientError> {
        let cid = cid
            .parse()
            .map_err(|_| BlueskyClientError::InvalidCid(cid.to_string()))?;
        let did = did
            .parse()
            .map_err(|_| BlueskyClientError::InvalidDid(did.to_string()))?;

        let params = GetBlobParams { cid, did };
        let (generation, agent) = self.current_agent().await;

        match agent
            .api
            .com
            .atproto
            .sync
            .get_blob(params.clone().into())
            .await
        {
            Ok(response) => Ok(response),
            Err(err) if is_auth_error(&err) => {
                let agent = self.relogin(generation).await?;
                agent
                    .api
                    .com
                    .atproto
                    .sync
                    .get_blob(params.into())
                    .await
                    .map_err(|e| BlueskyClientError::GetBlob(Box::new(e)))
            }
            Err(err) => Err(BlueskyClientError::GetBlob(Box::new(err))),
        }
    }

    /// Returns true if the post is a root post or all ancestors up to the root
    /// are authored by `author_did`.
    pub async fn is_self_thread(
        &self,
        reply: &Option<ReplyRef>,
        author_did: &str,
    ) -> Result<bool, SelfThreadError> {
        let parent_uri = match reply {
            None => return Ok(true),
            Some(reply) => &reply.parent.uri,
        };

        let params = GetPostThreadParams {
            uri: parent_uri.clone(),
            depth: Some(
                0u16.try_into()
                    .map_err(|e| SelfThreadError::Permanent(SelfThreadFailure::InvalidDepth(e)))?,
            ),
            parent_height: Some(MAX_PARENT_HEIGHT.try_into().map_err(|e| {
                SelfThreadError::Permanent(SelfThreadFailure::InvalidParentHeight(e))
            })?),
        };

        let (generation, agent) = self.current_agent().await;
        let output = match agent
            .api
            .app
            .bsky
            .feed
            .get_post_thread(params.clone().into())
            .await
        {
            Ok(output) => output,
            Err(err) if is_auth_error(&err) => {
                let agent = self
                    .relogin(generation)
                    .await
                    .map_err(|e| SelfThreadError::Transient(SelfThreadFailure::Relogin(e)))?;
                agent
                    .api
                    .app
                    .bsky
                    .feed
                    .get_post_thread(params.into())
                    .await
                    .map_err(classify_get_post_thread_error)?
            }
            Err(err) => return Err(classify_get_post_thread_error(err)),
        };

        let mut current: Option<ThreadViewPost> = match &output.thread {
            Union::Refs(OutputThreadRefs::AppBskyFeedDefsThreadViewPost(thread_view)) => {
                Some((**thread_view).clone())
            }
            // NotFoundPost or BlockedPost — can't confirm all parents are self
            _ => None,
        };

        while let Some(thread_view) = current {
            if thread_view.post.author.did.as_str() != author_did {
                return Ok(false);
            }

            current = match &thread_view.parent {
                None => return Ok(true),
                Some(Union::Refs(ThreadViewPostParentRefs::ThreadViewPost(parent))) => {
                    Some((**parent).clone())
                }
                // NotFoundPost or BlockedPost — can't confirm all parents are self
                _ => return Ok(false),
            };
        }

        // Initial thread was NotFoundPost or BlockedPost.
        Ok(false)
    }
}

fn is_auth_error<E: Debug>(err: &XrpcError<E>) -> bool {
    match err {
        XrpcError::XrpcResponse(resp) => {
            if resp.status == StatusCode::UNAUTHORIZED {
                return true;
            }
            // Bluesky PDS returns ExpiredToken/InvalidToken with HTTP 400 and
            // endpoints like getPostThread/getBlob do not declare them in their
            // Lexicon error enums, so atrium-xrpc surfaces them as untyped
            // Undefined error names.
            matches!(
                &resp.error,
                Some(XrpcErrorKind::Undefined(body))
                    if matches!(body.error.as_deref(), Some("ExpiredToken" | "InvalidToken"))
            )
        }
        XrpcError::Authentication(_) => true,
        _ => false,
    }
}

fn is_permanent_get_post_thread_error(err: &XrpcError<GetPostThreadError>) -> bool {
    if is_auth_error(err) {
        return false;
    }
    match err {
        XrpcError::XrpcResponse(resp) => {
            if let Some(XrpcErrorKind::Custom(GetPostThreadError::NotFound(_))) = &resp.error {
                return true;
            }
            resp.status.is_client_error()
                && !matches!(
                    resp.status,
                    StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
                )
        }
        XrpcError::HttpRequest(_) | XrpcError::SerdeHtmlForm(_) => true,
        XrpcError::Authentication(_)
        | XrpcError::HttpClient(_)
        | XrpcError::SerdeJson(_)
        | XrpcError::UnexpectedResponseType => false,
    }
}

fn classify_get_post_thread_error(err: XrpcError<GetPostThreadError>) -> SelfThreadError {
    let permanent = is_permanent_get_post_thread_error(&err);
    let failure = SelfThreadFailure::GetPostThread(Box::new(err));
    if permanent {
        SelfThreadError::Permanent(failure)
    } else {
        SelfThreadError::Transient(failure)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use atrium_api::xrpc::error::{ErrorResponseBody, XrpcError as XrpcResponseError};
    use http::HeaderValue;
    use std::io;

    fn xrpc_response(
        status: StatusCode,
        error: Option<XrpcErrorKind<GetPostThreadError>>,
    ) -> XrpcError<GetPostThreadError> {
        XrpcError::XrpcResponse(XrpcResponseError { status, error })
    }

    #[test]
    fn not_found_xrpc_error_is_permanent() {
        let err = xrpc_response(
            StatusCode::BAD_REQUEST,
            Some(XrpcErrorKind::Custom(GetPostThreadError::NotFound(Some(
                "Post not found".to_string(),
            )))),
        );
        assert!(is_permanent_get_post_thread_error(&err));
        assert!(!is_auth_error(&err));
    }

    #[test]
    fn invalid_request_and_other_4xx_are_permanent() {
        let invalid_req = xrpc_response(
            StatusCode::BAD_REQUEST,
            Some(XrpcErrorKind::Undefined(ErrorResponseBody {
                error: Some("InvalidRequest".to_string()),
                message: Some("invalid uri".to_string()),
            })),
        );
        assert!(is_permanent_get_post_thread_error(&invalid_req));
        assert!(!is_auth_error(&invalid_req));
        assert!(is_permanent_get_post_thread_error(&xrpc_response(
            StatusCode::FORBIDDEN,
            None,
        )));
        assert!(is_permanent_get_post_thread_error(&xrpc_response(
            StatusCode::NOT_FOUND,
            None,
        )));
        assert!(is_permanent_get_post_thread_error(&xrpc_response(
            StatusCode::GONE,
            None,
        )));
    }

    #[test]
    fn expired_or_invalid_token_auth_rate_limit_and_5xx_are_transient() {
        let expired_token = xrpc_response(
            StatusCode::BAD_REQUEST,
            Some(XrpcErrorKind::Undefined(ErrorResponseBody {
                error: Some("ExpiredToken".to_string()),
                message: Some("Token has expired".to_string()),
            })),
        );
        assert!(is_auth_error(&expired_token));
        assert!(!is_permanent_get_post_thread_error(&expired_token));

        let invalid_token = xrpc_response(
            StatusCode::BAD_REQUEST,
            Some(XrpcErrorKind::Undefined(ErrorResponseBody {
                error: Some("InvalidToken".to_string()),
                message: Some("Token could not be verified".to_string()),
            })),
        );
        assert!(is_auth_error(&invalid_token));
        assert!(!is_permanent_get_post_thread_error(&invalid_token));

        let unauthorized = xrpc_response(StatusCode::UNAUTHORIZED, None);
        assert!(is_auth_error(&unauthorized));
        assert!(!is_permanent_get_post_thread_error(&unauthorized));

        assert!(!is_permanent_get_post_thread_error(&xrpc_response(
            StatusCode::REQUEST_TIMEOUT,
            None,
        )));
        assert!(!is_permanent_get_post_thread_error(&xrpc_response(
            StatusCode::TOO_MANY_REQUESTS,
            None,
        )));
        assert!(!is_permanent_get_post_thread_error(&xrpc_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            None,
        )));
        assert!(!is_permanent_get_post_thread_error(&xrpc_response(
            StatusCode::SERVICE_UNAVAILABLE,
            None,
        )));
    }

    #[test]
    fn transport_and_auth_header_errors_are_transient() {
        let http_err: XrpcError<GetPostThreadError> =
            XrpcError::HttpClient(Box::new(io::Error::new(io::ErrorKind::TimedOut, "timeout")));
        assert!(!is_auth_error(&http_err));
        assert!(!is_permanent_get_post_thread_error(&http_err));

        let auth_err: XrpcError<GetPostThreadError> =
            XrpcError::Authentication(HeaderValue::from_static("Bearer"));
        assert!(is_auth_error(&auth_err));
        assert!(!is_permanent_get_post_thread_error(&auth_err));

        let unexpected: XrpcError<GetPostThreadError> = XrpcError::UnexpectedResponseType;
        assert!(!is_auth_error(&unexpected));
        assert!(!is_permanent_get_post_thread_error(&unexpected));
    }
}
