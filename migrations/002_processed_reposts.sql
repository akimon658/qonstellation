-- Deduplication markers for Bluesky reposts (app.bsky.feed.repost) that have
-- already been forwarded to traQ. A pure repost is uniquely identified by the
-- tuple (reposter DID, record key), which is stored decomposed instead of as an
-- AT-URI. Length limits follow the AT Protocol specs: DID <= 2048 chars
-- (https://atproto.com/specs/did) and rkey <= 512 chars
-- (https://atproto.com/specs/record-key). Both are ASCII-only, so the columns
-- use the ascii charset to keep the composite primary key within InnoDB's
-- index size limit.
CREATE TABLE `processed_reposts` (
  `did` VARCHAR(2048) CHARACTER SET ascii COLLATE ascii_bin NOT NULL,
  `rkey` VARCHAR(512) CHARACTER SET ascii COLLATE ascii_bin NOT NULL,
  PRIMARY KEY (`did`, `rkey`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
