use std::str::FromStr;

use atproto_record::aturi::ATURI;
use atproto_record::errors::AturiError;

pub fn build_at_proto_uri(user_did: &str, record_key: &str) -> String {
    format!("at://{user_did}/app.bsky.feed.post/{record_key}")
}

pub fn get_bluesky_post_url(uri: &ATURI) -> String {
    format!(
        "https://bsky.app/profile/{}/post/{}",
        uri.authority, uri.record_key
    )
}

pub fn get_bluesky_post_url_from_str(resource_uri: &str) -> Result<String, AturiError> {
    let uri = ATURI::from_str(resource_uri)?;

    Ok(get_bluesky_post_url(&uri))
}
