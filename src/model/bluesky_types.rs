use std::str::FromStr;

use atproto_record::aturi::ATURI;

pub fn build_at_proto_uri(user_did: &str, record_key: &str) -> String {
    format!("at://{user_did}/app.bsky.feed.post/{record_key}")
}

pub fn get_bluesky_post_url(uri: &ATURI) -> String {
    format!(
        "https://bsky.app/profile/{}/post/{}",
        uri.authority, uri.record_key
    )
}

pub fn get_bluesky_post_url_from_str(resource_uri: &str) -> anyhow::Result<String> {
    let uri =
        ATURI::from_str(resource_uri).map_err(|e| anyhow::anyhow!("Invalid post URI: {e}"))?;

    Ok(get_bluesky_post_url(&uri))
}
