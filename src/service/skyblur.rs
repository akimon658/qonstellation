//! Skyblur (`uk.skyblur.post`) integration.
//!
//! Skyblur stores the original post text — with spoiler ranges enclosed in
//! `[...]` — in a separate `uk.skyblur.post` record
//! (see `lexicon/uk/skyblur/post/record.json` in
//! <https://github.com/usounds/Skyblur>), while the `app.bsky.feed.post`
//! record only contains the masked text (e.g. `○○○○`).
//!
//! For `public` posts the sidecar record is world-readable, so it can be
//! fetched with the standard `com.atproto.repo.getRecord` XRPC (whose
//! `value` is `unknown`, hence no atrium codegen is needed — a hand-written
//! serde struct matching the lexicon suffices). Other visibilities require
//! authentication or a password and are intentionally not fetched.

use std::time::Duration;

use atproto_identity::{
    errors::{PLCDIDError, WebDIDError},
    plc,
    reqwest::{Client as IdentityHttpClient, Error as IdentityHttpError, redirect::Policy},
    web,
};
use reqwest::Error as ReqwestError;
use thiserror::Error;
use tokio::sync::OnceCell;

use crate::model::post_event::{SKYBLUR_COLLECTION, SkyblurMeta};

const SKYBLUR_POST_PAGE_BASE: &str = "https://skyblur.uk/post";

static IDENTITY_HTTP_CLIENT: OnceCell<IdentityHttpClient> = OnceCell::const_new();

#[derive(Debug, Error)]
pub enum SkyblurError {
    #[error("Failed to build DID resolution HTTP client: {0}")]
    BuildHttpClient(#[source] IdentityHttpError),
    #[error("Failed to resolve DID {did}: {source}")]
    ResolvePlcDid {
        did: String,
        #[source]
        source: PLCDIDError,
    },
    #[error("Failed to resolve DID {did}: {source}")]
    ResolveWebDid {
        did: String,
        #[source]
        source: WebDIDError,
    },
    #[error("Unsupported DID method: {0}")]
    UnsupportedDidMethod(String),
    #[error("No PDS endpoint found for {0}")]
    MissingPdsEndpoint(String),
    #[error("Failed to fetch Skyblur record {uri}: {source}")]
    FetchRecord {
        uri: String,
        #[source]
        source: ReqwestError,
    },
    #[error("Failed to parse Skyblur record {uri}: {source}")]
    ParseRecord {
        uri: String,
        #[source]
        source: ReqwestError,
    },
}

/// Subset of the `uk.skyblur.post` record value we care about.
///
/// Full lexicon (`record.json`): `uri`, `text`, `createdAt`, `visibility`,
/// plus optional `additional`, `encryptBody`, `listUri`.
#[derive(serde::Deserialize, Debug)]
struct SkyblurPostRecordValue {
    text: String,
}

#[derive(serde::Deserialize, Debug)]
struct GetRecordOutput {
    value: SkyblurPostRecordValue,
}

/// Builds the human-readable Skyblur page URL for a post.
///
/// Used for non-`public` posts (and as a fallback) instead of restoring the
/// spoiler text.
pub fn skyblur_page_url(meta: &SkyblurMeta) -> String {
    format!("{SKYBLUR_POST_PAGE_BASE}/{}/{}", meta.repo, meta.rkey)
}

/// Converts Skyblur spoiler markup (`[hidden]`) to traQ spoiler (`!!hidden!!`).
///
/// traQ spoilers may span multiple lines, so bracketed ranges containing
/// newlines are wrapped as a whole. Unclosed brackets and nested brackets
/// are left untouched. Empty `[]` is removed entirely: converting it to
/// `!!!!` would just render as literal exclamation marks in traQ.
///
/// Literal `!!` in the original text is escaped as `\!!` beforehand so that
/// traQ does not misinterpret it as spoiler markup.
pub fn convert_brackets_to_traq_spoiler(text: &str) -> String {
    let text = text.replace("!!", "\\!!");
    let mut output = String::with_capacity(text.len());
    let mut rest = &text[..];

    while let Some(open) = rest.find('[') {
        let after_open = &rest[open + 1..];

        // Find the matching `]` with depth counting. A nested `[` means the
        // markup is invalid (Skyblur validation forbids nesting); leave such
        // segments untouched.
        let mut depth = 1_usize;
        let mut nested = false;
        let mut close_at: Option<usize> = None;
        for (i, ch) in after_open.char_indices() {
            if ch == '[' {
                depth += 1;
                nested = true;
            } else if ch == ']' {
                depth -= 1;
                if depth == 0 {
                    close_at = Some(i);
                    break;
                }
            }
        }

        match close_at {
            // `]` is ASCII so `end + 1` is a char boundary.
            Some(end) if !nested && !after_open[..end].is_empty() => {
                output.push_str(&rest[..open]);
                output.push_str("!!");
                output.push_str(&after_open[..end]);
                output.push_str("!!");
                rest = &after_open[end + 1..];
            }
            Some(end) if !nested && after_open[..end].is_empty() => {
                // Empty `[]`: remove it entirely (traQ renders `!!!!` as
                // literal exclamation marks, so there is nothing to wrap).
                output.push_str(&rest[..open]);
                rest = &after_open[end + 1..];
            }
            Some(end) => {
                // Nested brackets: emit the whole segment literally.
                let seg_end = open + 1 + end + 1;
                output.push_str(&rest[..seg_end]);
                rest = &rest[seg_end..];
            }
            // Unclosed `[`: leave the remainder untouched.
            None => break,
        }
    }

    output.push_str(rest);
    output
}

async fn identity_http_client() -> Result<&'static IdentityHttpClient, SkyblurError> {
    IDENTITY_HTTP_CLIENT
        .get_or_try_init(|| async {
            IdentityHttpClient::builder()
                .redirect(Policy::none())
                .timeout(Duration::from_secs(10))
                .build()
                .map_err(SkyblurError::BuildHttpClient)
        })
        .await
}

async fn resolve_pds_endpoint(did: &str) -> Result<String, SkyblurError> {
    let http_client = identity_http_client().await?;

    let doc = if did.starts_with("did:plc:") {
        plc::query(http_client, "plc.directory", did)
            .await
            .map_err(|source| SkyblurError::ResolvePlcDid {
                did: did.to_string(),
                source,
            })?
    } else if did.starts_with("did:web:") {
        web::query(http_client, did)
            .await
            .map_err(|source| SkyblurError::ResolveWebDid {
                did: did.to_string(),
                source,
            })?
    } else {
        return Err(SkyblurError::UnsupportedDidMethod(did.to_string()));
    };

    doc.pds_endpoints()
        .first()
        .copied()
        .map(String::from)
        .ok_or_else(|| SkyblurError::MissingPdsEndpoint(did.to_string()))
}

/// Fetches the original (unmasked, `[...]`-annotated) text of a `public`
/// Skyblur post via `com.atproto.repo.getRecord` on the author's PDS.
pub async fn fetch_public_original_text(
    http_client: &reqwest::Client,
    meta: &SkyblurMeta,
) -> Result<String, SkyblurError> {
    let pds = resolve_pds_endpoint(&meta.repo).await?;

    let output: GetRecordOutput = http_client
        .get(format!("{pds}/xrpc/com.atproto.repo.getRecord"))
        .query(&[
            ("repo", meta.repo.as_str()),
            ("collection", SKYBLUR_COLLECTION),
            ("rkey", meta.rkey.as_str()),
        ])
        .send()
        .await
        .map_err(|source| SkyblurError::FetchRecord {
            uri: meta.uri(),
            source,
        })?
        .error_for_status()
        .map_err(|source| SkyblurError::FetchRecord {
            uri: meta.uri(),
            source,
        })?
        .json()
        .await
        .map_err(|source| SkyblurError::ParseRecord {
            uri: meta.uri(),
            source,
        })?;

    Ok(output.value.text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::post_event::SkyblurVisibility;

    fn test_meta(repo: &str, rkey: &str, visibility: SkyblurVisibility) -> SkyblurMeta {
        SkyblurMeta {
            repo: repo.to_string(),
            rkey: rkey.to_string(),
            visibility,
        }
    }

    #[test]
    fn converts_bracketed_ranges_to_traq_spoiler() {
        assert_eq!(
            convert_brackets_to_traq_spoiler(
                "ワルプルギスの廻天、[ほげほげ]好きなんだけど、[ふがふが]"
            ),
            "ワルプルギスの廻天、!!ほげほげ!!好きなんだけど、!!ふがふが!!"
        );
    }

    #[test]
    fn converts_multiline_bracketed_range_as_a_whole() {
        assert_eq!(
            convert_brackets_to_traq_spoiler("見出し\n[秘密の本文\n続き]"),
            "見出し\n!!秘密の本文\n続き!!"
        );
    }

    #[test]
    fn leaves_unclosed_and_nested_brackets_untouched() {
        assert_eq!(
            convert_brackets_to_traq_spoiler("これは[秘密です"),
            "これは[秘密です"
        );
        assert_eq!(
            convert_brackets_to_traq_spoiler("これは[秘密[です]]"),
            "これは[秘密[です]]"
        );
        assert_eq!(
            convert_brackets_to_traq_spoiler("括弧なしです"),
            "括弧なしです"
        );
    }

    #[test]
    fn escapes_literal_exclamation_marks() {
        assert_eq!(
            convert_brackets_to_traq_spoiler("これは!!テストです"),
            "これは\\!!テストです"
        );
        assert_eq!(
            convert_brackets_to_traq_spoiler("[秘密!!です]"),
            "!!秘密\\!!です!!"
        );
        assert_eq!(convert_brackets_to_traq_spoiler("!![秘密]"), "\\!!!!秘密!!");
    }

    #[test]
    fn removes_empty_brackets() {
        assert_eq!(convert_brackets_to_traq_spoiler("空[]です"), "空です");
        assert_eq!(convert_brackets_to_traq_spoiler("[]"), "");
        assert_eq!(convert_brackets_to_traq_spoiler("[]空[]です"), "空です");
    }

    #[test]
    fn builds_skyblur_page_url() {
        let meta = test_meta(
            "did:plc:iba6craltg5onugrgwcwfizi",
            "3much6qlnokok",
            SkyblurVisibility::Public,
        );

        assert_eq!(
            skyblur_page_url(&meta),
            "https://skyblur.uk/post/did:plc:iba6craltg5onugrgwcwfizi/3much6qlnokok".to_string()
        );
    }
}
