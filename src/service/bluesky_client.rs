use crate::app_config::config::Config;
use crate::model::post_event::ReplyRef;
use atrium_api::agent::Configure;
use atrium_api::app::bsky::feed::defs::{ThreadViewPost, ThreadViewPostParentRefs};
use atrium_api::app::bsky::feed::get_post_thread::{
    Error as GetPostThreadError, OutputThreadRefs, ParametersData as GetPostThreadParams,
};
use atrium_api::com::atproto::sync::get_blob::ParametersData as GetBlobParams;
use atrium_api::types::Union;
use atrium_api::xrpc::error::{Error as XrpcError, XrpcErrorKind};
use bsky_sdk::BskyAgent;
use http::StatusCode;

const MAX_PARENT_HEIGHT: u16 = 1000;

#[derive(Debug)]
pub enum SelfThreadError {
    /// Permanent failure for this post (e.g. parent deleted or malformed URI);
    /// retrying would never succeed.
    Permanent(anyhow::Error),
    /// Transient failure (network, 5xx, rate limit, auth) worth retrying.
    Transient(anyhow::Error),
}

#[derive(Clone)]
pub struct BlueskyClient {
    agent: BskyAgent,
}

impl BlueskyClient {
    pub async fn new(config: &Config) -> anyhow::Result<Self> {
        let agent = BskyAgent::builder()
            .build()
            .await
            .map_err(|e| anyhow::anyhow!("Failed to build agent: {}", e))?;

        agent.configure_endpoint(config.bluesky_hosting_provider.clone());

        agent
            .login(
                &config.bluesky_account_identifier,
                &config.bluesky_app_password,
            )
            .await
            .map_err(|e| anyhow::anyhow!("Failed to login: {}", e))?;

        Ok(Self { agent })
    }

    pub async fn get_blob(&self, did: &str, cid: &str) -> anyhow::Result<Vec<u8>> {
        let cid = cid.parse().map_err(|_| anyhow::anyhow!("Invalid CID"))?;
        let did = did.parse().map_err(|_| anyhow::anyhow!("Invalid DID"))?;

        let params = GetBlobParams { cid, did };

        let response = self
            .agent
            .api
            .com
            .atproto
            .sync
            .get_blob(params.into())
            .await
            .map_err(|e| anyhow::anyhow!("Failed to get blob: {}", e))?;

        Ok(response)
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
            depth: Some(0u16.try_into().map_err(|e| {
                SelfThreadError::Permanent(anyhow::anyhow!("Invalid depth: {}", e))
            })?),
            parent_height: Some(MAX_PARENT_HEIGHT.try_into().map_err(|e| {
                SelfThreadError::Permanent(anyhow::anyhow!("Invalid parent_height: {}", e))
            })?),
        };

        let output = self
            .agent
            .api
            .app
            .bsky
            .feed
            .get_post_thread(params.into())
            .await
            .map_err(classify_get_post_thread_error)?;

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

fn is_permanent_get_post_thread_error(err: &XrpcError<GetPostThreadError>) -> bool {
    match err {
        XrpcError::XrpcResponse(resp) => {
            if let Some(XrpcErrorKind::Custom(GetPostThreadError::NotFound(_))) = &resp.error {
                return true;
            }
            if let Some(XrpcErrorKind::Undefined(body)) = &resp.error
                && body.error.as_deref() == Some("ExpiredToken")
            {
                return false;
            }
            resp.status.is_client_error()
                && !matches!(
                    resp.status,
                    StatusCode::UNAUTHORIZED
                        | StatusCode::REQUEST_TIMEOUT
                        | StatusCode::TOO_MANY_REQUESTS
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
    let wrapped = anyhow::anyhow!("Failed to get post thread: {}", err);
    if permanent {
        SelfThreadError::Permanent(wrapped)
    } else {
        SelfThreadError::Transient(wrapped)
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
    fn expired_token_auth_rate_limit_and_5xx_are_transient() {
        let expired_token = xrpc_response(
            StatusCode::BAD_REQUEST,
            Some(XrpcErrorKind::Undefined(ErrorResponseBody {
                error: Some("ExpiredToken".to_string()),
                message: Some("Token has expired".to_string()),
            })),
        );
        assert!(!is_permanent_get_post_thread_error(&expired_token));
        assert!(!is_permanent_get_post_thread_error(&xrpc_response(
            StatusCode::UNAUTHORIZED,
            None,
        )));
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
        assert!(!is_permanent_get_post_thread_error(&http_err));

        let auth_err: XrpcError<GetPostThreadError> =
            XrpcError::Authentication(HeaderValue::from_static("Bearer"));
        assert!(!is_permanent_get_post_thread_error(&auth_err));

        let unexpected: XrpcError<GetPostThreadError> = XrpcError::UnexpectedResponseType;
        assert!(!is_permanent_get_post_thread_error(&unexpected));
    }
}
