//! Official X API v2 (`GET /2/tweets/{id}` and `GET /2/tweets?ids=…`) → `model::Post`.
//!
//! Replaces the deprecated logged-out `x.com` SSR HTML scraping. Every X post
//! lookup goes to `https://api.x.com/2/tweets` with an `Authorization: Bearer`
//! token supplied by the caller (`Options::api_key`), requesting all fields and
//! expansions needed to populate [`Post`]:
//!
//! - `expansions`: `attachments.media_keys`, `attachments.media_source_tweet`,
//!   `attachments.poll_ids`, `author_id`, `in_reply_to_user_id`,
//!   `referenced_tweets.id`, `referenced_tweets.id.attachments.media_keys`,
//!   `referenced_tweets.id.author_id`.
//! - `tweet.fields`: `attachments`, `author_id`, `created_at`,
//!   `display_text_range`, `entities`, `in_reply_to_user_id`, `note_tweet`,
//!   `public_metrics`, `referenced_tweets`.
//! - `user.fields`: `affiliation`, `name`, `pinned_tweet_id`,
//!   `profile_image_url`, `protected`, `username`, `verified`, `verified_type`.
//! - `media.fields`: `alt_text`, `duration_ms`, `height`, `preview_image_url`,
//!   `type`, `url`, `width`.
//! - `poll.fields`: `duration_minutes`, `end_datetime`, `options`,
//!   `voting_status`.
//!
//! Key mapping details:
//!
//! - `display_text_range` and `entities` offsets are zero-based **code-point**
//!   indices in X API v2, and text is HTML-entity escaped (`&amp;`, `&lt;`,
//!   `&gt;`), so it is decoded once via [`well_formed`].
//! - Long posts (>280 chars) carry their full body in `note_tweet.text` while
//!   `text` holds the server's truncated preview (`long_post_body`).
//! - `reposts` is `retweet_count + quote_count` (X displays one combined number).
//! - X API v2 expands referenced posts one hop deep. For depth-2 nested quotes
//!   (`post.quote.quote`), missing `media_source_tweet` authors, or polls on
//!   quoted posts, [`build_post`] collects the missing tweet IDs so the resolver
//!   can fetch them in one batched `GET /2/tweets?ids=…` call in parallel with
//!   wave-1 media and link fetches.
//! - X API v2's `user.fields` does not expose `profile_image_shape` or photo
//!   user tags (`media_tags`); verified `business` organizations map to
//!   `square_avatar = true`.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use xeet_core::model::{
    Affiliate, Author, Counts, LinkMeta, Media, MediaKind, Poll, Post, Verified,
};

use crate::Slot;

/// Official X API v2 host. Auth headers are only ever sent to this origin.
pub const X_API_BASE: &str = "https://api.x.com";

pub const X_API_EXPANSIONS: &str = "attachments.media_keys,attachments.media_source_tweet,attachments.poll_ids,author_id,in_reply_to_user_id,referenced_tweets.id,referenced_tweets.id.attachments.media_keys,referenced_tweets.id.author_id";
pub const X_API_TWEET_FIELDS: &str = "attachments,author_id,created_at,display_text_range,entities,in_reply_to_user_id,note_tweet,public_metrics,referenced_tweets";
pub const X_API_USER_FIELDS: &str =
    "affiliation,name,pinned_tweet_id,profile_image_url,protected,username,verified,verified_type";
pub const X_API_MEDIA_FIELDS: &str = "alt_text,duration_ms,height,preview_image_url,type,url,width";
pub const X_API_POLL_FIELDS: &str = "duration_minutes,end_datetime,options,voting_status";

/// Query string shared by single and batched tweet lookups.
pub const X_API_QUERY: &str = concat!(
    "expansions=attachments.media_keys,attachments.media_source_tweet,attachments.poll_ids,author_id,in_reply_to_user_id,referenced_tweets.id,referenced_tweets.id.attachments.media_keys,referenced_tweets.id.author_id",
    "&tweet.fields=attachments,author_id,created_at,display_text_range,entities,in_reply_to_user_id,note_tweet,public_metrics,referenced_tweets",
    "&user.fields=affiliation,name,pinned_tweet_id,profile_image_url,protected,username,verified,verified_type",
    "&media.fields=alt_text,duration_ms,height,preview_image_url,type,url,width",
    "&poll.fields=duration_minutes,end_datetime,options,voting_status",
);

/// How many quote levels a post carries: `post.quote` and `post.quote.quote`.
///
/// Matches `xeet_core::limits::Limits::max_quote_depth` (2); a third level is
/// dropped rather than modeled.
pub const QUOTE_DEPTH: usize = 2;

/// Official X API v2 URL for a single post ID.
pub fn api_tweet_url(id: &str) -> String {
    format!("{X_API_BASE}/2/tweets/{id}?{X_API_QUERY}")
}

/// Official X API v2 URL for a batch of post IDs (up to 100).
pub fn api_tweets_url(ids: &[&str]) -> String {
    format!("{X_API_BASE}/2/tweets?ids={}&{X_API_QUERY}", ids.join(","))
}

// ---------------------------------------------------------------------------
// X API v2 wire types
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ApiResponse {
    pub data: Option<ApiTweet>,
    #[serde(default)]
    pub includes: Option<ApiIncludes>,
    #[serde(default)]
    pub errors: Vec<ApiError>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ApiBatchResponse {
    #[serde(default)]
    pub data: Vec<ApiTweet>,
    #[serde(default)]
    pub includes: Option<ApiIncludes>,
    #[serde(default)]
    pub errors: Vec<ApiError>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ApiIncludes {
    #[serde(default)]
    pub tweets: Vec<ApiTweet>,
    #[serde(default)]
    pub users: Vec<ApiUser>,
    #[serde(default)]
    pub media: Vec<ApiMedia>,
    #[serde(default)]
    pub polls: Vec<ApiPoll>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ApiError {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub detail: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default, rename = "type")]
    pub kind: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ApiTweet {
    pub id: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub author_id: Option<String>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub display_text_range: Option<Vec<i64>>,
    #[serde(default)]
    pub in_reply_to_user_id: Option<String>,
    #[serde(default)]
    pub attachments: Option<ApiAttachments>,
    #[serde(default)]
    pub referenced_tweets: Vec<ApiReferencedTweet>,
    #[serde(default)]
    pub entities: Option<ApiEntities>,
    #[serde(default)]
    pub note_tweet: Option<ApiNoteTweet>,
    #[serde(default)]
    pub public_metrics: Option<ApiPublicMetrics>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ApiAttachments {
    #[serde(default)]
    pub media_keys: Vec<String>,
    #[serde(default)]
    pub poll_ids: Vec<String>,
    #[serde(default)]
    pub media_source_tweet_id: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ApiReferencedTweet {
    #[serde(rename = "type")]
    pub kind: String,
    pub id: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ApiNoteTweet {
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub entities: Option<ApiEntities>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ApiEntities {
    #[serde(default)]
    pub urls: Vec<ApiUrlEntity>,
    #[serde(default)]
    pub mentions: Vec<ApiMentionEntity>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ApiUrlEntity {
    #[serde(default)]
    pub start: Option<usize>,
    #[serde(default)]
    pub end: Option<usize>,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub expanded_url: Option<String>,
    #[serde(default)]
    pub display_url: Option<String>,
    #[serde(default)]
    pub unwound_url: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub images: Vec<ApiUrlImage>,
    #[serde(default)]
    pub media_key: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ApiUrlImage {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ApiMentionEntity {
    #[serde(default)]
    pub start: Option<usize>,
    #[serde(default)]
    pub end: Option<usize>,
    #[serde(default)]
    pub username: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ApiPublicMetrics {
    #[serde(default)]
    pub reply_count: u64,
    #[serde(default)]
    pub retweet_count: u64,
    #[serde(default)]
    pub quote_count: u64,
    #[serde(default)]
    pub like_count: u64,
    #[serde(default)]
    pub impression_count: u64,
    #[serde(default)]
    pub bookmark_count: u64,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ApiUser {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub profile_image_url: Option<String>,
    #[serde(default)]
    pub protected: bool,
    #[serde(default)]
    pub verified: bool,
    #[serde(default)]
    pub verified_type: Option<String>,
    #[serde(default)]
    pub pinned_tweet_id: Option<String>,
    #[serde(default)]
    pub affiliation: Option<ApiAffiliation>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ApiAffiliation {
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub badge_url: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ApiMedia {
    pub media_key: String,
    #[serde(default, rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub preview_image_url: Option<String>,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    #[serde(default)]
    pub duration_ms: Option<f64>,
    #[serde(default)]
    pub alt_text: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ApiPoll {
    pub id: String,
    #[serde(default)]
    pub options: Vec<ApiPollOption>,
    #[serde(default)]
    pub duration_minutes: Option<u64>,
    #[serde(default)]
    pub end_datetime: Option<String>,
    #[serde(default)]
    pub voting_status: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ApiPollOption {
    #[serde(default)]
    pub position: u32,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub votes: u64,
}

/// Maps from one or more merged X API v2 responses, keyed by ID.
#[derive(Clone, Debug, Default)]
pub struct ApiStore {
    pub tweets: BTreeMap<String, ApiTweet>,
    pub users: BTreeMap<String, ApiUser>,
    pub media: BTreeMap<String, ApiMedia>,
    pub polls: BTreeMap<String, ApiPoll>,
}

impl ApiStore {
    pub fn insert_tweet(&mut self, tweet: ApiTweet) {
        self.tweets.insert(tweet.id.clone(), tweet);
    }

    pub fn merge_includes(&mut self, includes: ApiIncludes) {
        for tweet in includes.tweets {
            self.tweets.insert(tweet.id.clone(), tweet);
        }
        for user in includes.users {
            self.users.insert(user.id.clone(), user);
        }
        for item in includes.media {
            self.media.insert(item.media_key.clone(), item);
        }
        for poll in includes.polls {
            self.polls.insert(poll.id.clone(), poll);
        }
    }

    pub fn tweet(&self, id: &str) -> Option<&ApiTweet> {
        self.tweets.get(id)
    }

    pub fn user(&self, id: &str) -> Option<&ApiUser> {
        self.users.get(id)
    }

    pub fn media(&self, key: &str) -> Option<&ApiMedia> {
        self.media.get(key)
    }

    pub fn poll(&self, id: &str) -> Option<&ApiPoll> {
        self.polls.get(id)
    }
}

/// Classifies an X API v2 error array when `data` is absent.
pub fn api_error_status(errors: &[ApiError], id: &str) -> (&'static str, String) {
    for error in errors {
        let kind = error.kind.as_deref().unwrap_or("");
        let detail = error
            .detail
            .as_deref()
            .or(error.message.as_deref())
            .or(error.title.as_deref())
            .unwrap_or("post could not be retrieved")
            .to_string();
        if kind.ends_with("/resource-not-found") || kind.ends_with("/resource-unavailable") {
            return ("not_found", detail);
        }
        if kind.ends_with("/not-authorized-for-resource") {
            return ("forbidden", detail);
        }
        if kind.ends_with("/invalid-request") {
            return ("bad_request", detail);
        }
    }
    if let Some(first) = errors.first() {
        let detail = first
            .detail
            .as_deref()
            .or(first.message.as_deref())
            .or(first.title.as_deref())
            .unwrap_or("post not found")
            .to_string();
        return ("not_found", detail);
    }
    (
        "not_found",
        format!("post {id} was not returned by the X API (deleted or unavailable)"),
    )
}

// ---------------------------------------------------------------------------
// Conversion from ApiStore → Post + media descriptors + link metadata
// ---------------------------------------------------------------------------

/// Image URLs for one slot (`Post`, `Quote`, or `QuoteQuote`).
#[derive(Clone, Debug)]
pub(crate) struct SlotMedia {
    pub slot: Slot,
    /// Filtered media items (width > 0 && height > 0), matching `post.media` indices.
    pub items: Vec<MediaItemPlan>,
    pub avatar_url: Option<String>,
    pub badge_url: Option<String>,
}

/// One media item's base URL and optional source-author avatar URL.
#[derive(Clone, Debug)]
pub(crate) struct MediaItemPlan {
    pub base_url: Option<String>,
    pub source_avatar_url: Option<String>,
}

/// Extra URL metadata supplied directly by X API v2 `entities.urls`.
#[derive(Clone, Debug, Default)]
pub(crate) struct ApiLinkInfo {
    /// Preferred target to crawl (skips `t.co` redirect + `t.co/robots.txt`).
    pub target_url: String,
    pub display_url: Option<String>,
    pub image_url: Option<String>,
}

/// The post built from [`ApiStore`], along with its media descriptors, link
/// targets, and any referenced tweet IDs that need a batched follow-up fetch.
pub(crate) struct BuiltPost {
    pub post: Post,
    pub pinned: bool,
    pub media_slots: Vec<SlotMedia>,
    pub link_info: BTreeMap<String, ApiLinkInfo>,
    pub missing_tweet_ids: Vec<String>,
}

/// Result of extracting one `/status/<id>/video|photo/<N>` item from the API.
pub(crate) struct ApiMediaAttach {
    pub media: Media,
    pub base_url: Option<String>,
    pub source_avatar_url: Option<String>,
}

/// Builds a [`Post`] (up to `budget` quote levels deep) and plans its media
/// and any follow-up tweet IDs to fetch in a batch.
pub(crate) fn build_post(
    store: &ApiStore,
    id: &str,
    now: Option<&str>,
    now_ms: u64,
    budget: usize,
) -> Option<BuiltPost> {
    let mut media_slots = Vec::new();
    let mut link_info = BTreeMap::new();
    let mut missing = BTreeSet::new();
    let mut visited = BTreeSet::new();
    let (post, pinned) = build_post_at(
        store,
        id,
        now,
        now_ms,
        0,
        budget,
        &mut media_slots,
        &mut link_info,
        &mut missing,
        &mut visited,
    )?;
    Some(BuiltPost {
        post,
        pinned,
        media_slots,
        link_info,
        missing_tweet_ids: missing.into_iter().collect(),
    })
}

/// Converts a single tweet in `store` into a [`Post`] with the default depth
/// budget ([`QUOTE_DEPTH`]).
pub fn tweet_to_post(store: &ApiStore, id: &str, now: Option<&str>) -> Option<Post> {
    let now_ms = now.and_then(parse_iso_utc_ms).unwrap_or(0);
    build_post(store, id, now, now_ms, QUOTE_DEPTH).map(|built| built.post)
}

#[allow(clippy::too_many_arguments)]
fn build_post_at(
    store: &ApiStore,
    id: &str,
    now: Option<&str>,
    now_ms: u64,
    depth: usize,
    budget: usize,
    media_slots: &mut Vec<SlotMedia>,
    link_info: &mut BTreeMap<String, ApiLinkInfo>,
    missing: &mut BTreeSet<String>,
    visited: &mut BTreeSet<String>,
) -> Option<(Post, bool)> {
    let tweet = store.tweet(id)?;
    if !visited.insert(id.to_string()) {
        return None;
    }
    let body_shown = display_text(tweet);
    let note_text = tweet
        .note_tweet
        .as_ref()
        .and_then(|note| note.text.as_deref())
        .filter(|text| !text.is_empty());
    let note_decoded = note_text.map(well_formed);
    let is_long = match note_decoded.as_deref() {
        Some(note) => {
            let body_cp = body_shown.chars().count();
            let note_cp = note.chars().count();
            note_cp > body_cp.saturating_add(1) || (note_cp > body_cp && body_shown.ends_with('…'))
        }
        None => false,
    };
    let body = if is_long {
        note_decoded.clone().unwrap_or_default()
    } else {
        body_shown.clone()
    };

    let author_user = tweet.author_id.as_deref().and_then(|uid| store.user(uid));
    let author = author_user.map(author_from_user).unwrap_or_default();
    let pinned = author_user
        .and_then(|user| user.pinned_tweet_id.as_deref())
        .is_some_and(|pin| pin == tweet.id);

    let (media, media_plans) = media_of(tweet, &author.handle, store, missing);
    let poll = poll_of(tweet, store, now_ms, depth, missing);

    let mut post = Post {
        text: body,
        author,
        media,
        poll,
        ..Post::default()
    };

    if is_long {
        post.long_post = Some(true);
        // Strip a synthetic trailing ellipsis that X API v2's `text` truncation
        // appends when the note itself does not carry an ellipsis there.
        let cut = strip_synthetic_ellipsis(&body_shown, note_decoded.as_deref().unwrap_or(""));
        if !cut.is_empty() {
            post.long_post_body = Some(cut.to_string());
        }
    }

    let (links, targets) = display_links(tweet, is_long);
    if !links.is_empty() {
        post.links = links;
    }
    if depth == 0 {
        *link_info = targets;
    }

    let labels = entity_labels(tweet, is_long);
    if !labels.is_empty() {
        post.entity_labels = labels;
    }

    let reply_to = tweet
        .referenced_tweets
        .iter()
        .find(|r| r.kind == "replied_to")
        .map(|r| r.id.as_str());
    if let Some(reply_id) = reply_to {
        post.reply_to = Some(reply_id.to_string());
    }
    if let Some(handle) = tweet
        .in_reply_to_user_id
        .as_deref()
        .and_then(|uid| store.user(uid))
        .or_else(|| {
            reply_to
                .and_then(|rid| store.tweet(rid))
                .and_then(|rt| rt.author_id.as_deref())
                .and_then(|uid| store.user(uid))
        })
        .map(|user| user.username.as_str())
        .filter(|name| !name.is_empty())
    {
        post.reply_to_handle = Some(handle.to_string());
    }

    if let Some(created) = tweet.created_at.as_deref().filter(|s| !s.is_empty()) {
        post.created_at = Some(created.to_string());
    }
    if let Some(metrics) = &tweet.public_metrics {
        post.counts = Some(Counts {
            replies: metrics.reply_count,
            reposts: metrics.retweet_count.saturating_add(metrics.quote_count),
            likes: metrics.like_count,
            views: metrics.impression_count,
            bookmarks: metrics.bookmark_count,
        });
    }
    if let Some(now) = now {
        post.now = Some(now.to_string());
    }

    if let Some(slot) = match depth {
        0 => Some(Slot::Post),
        1 => Some(Slot::Quote),
        2 => Some(Slot::QuoteQuote),
        _ => None,
    } {
        media_slots.push(SlotMedia {
            slot,
            items: media_plans,
            avatar_url: author_user.and_then(|u| u.profile_image_url.clone()),
            badge_url: author_user
                .and_then(|u| u.affiliation.as_ref())
                .and_then(|a| a.badge_url.clone())
                .filter(|u| !u.is_empty()),
        });
    }

    if depth < budget {
        if let Some(quoted_ref) = tweet.referenced_tweets.iter().find(|r| r.kind == "quoted") {
            if let Some((quoted_post, _)) = build_post_at(
                store,
                &quoted_ref.id,
                now,
                now_ms,
                depth + 1,
                budget,
                media_slots,
                link_info,
                missing,
                visited,
            ) {
                post.quote = Some(Box::new(quoted_post));
            } else if !visited.contains(&quoted_ref.id) {
                missing.insert(quoted_ref.id.clone());
            }
        }
    }

    Some((post, pinned))
}

/// Extracts one media item for `/status/<id>/video/<N>` or `/photo/<N>`.
pub(crate) fn media_item_from_api(
    store: &ApiStore,
    tweet_id: &str,
    index: usize,
    own_handle: &str,
) -> Option<ApiMediaAttach> {
    let tweet = store.tweet(tweet_id)?;
    let attachments = tweet.attachments.as_ref()?;
    let valid: Vec<(usize, &ApiMedia)> = attachments
        .media_keys
        .iter()
        .enumerate()
        .filter_map(|(i, key)| store.media(key).map(|m| (i, m)))
        .filter(|(_, m)| m.width > 0 && m.height > 0)
        .collect();
    let &(orig_idx, entry) = valid.get(index).or_else(|| valid.first())?;
    let mut media = convert_media(entry);
    let base_url = media_base_url(entry).map(str::to_string);

    // Prefer the original media source tweet's author when embedded, else the
    // referenced tweet's own author. Never credit our own draft author.
    let source_user = attachments
        .media_source_tweet_id
        .get(orig_idx)
        .or_else(|| {
            (attachments.media_source_tweet_id.len() == 1 && attachments.media_keys.len() == 1)
                .then(|| &attachments.media_source_tweet_id[0])
        })
        .and_then(|sid| store.tweet(sid))
        .and_then(|st| st.author_id.as_deref())
        .and_then(|uid| store.user(uid))
        .or_else(|| tweet.author_id.as_deref().and_then(|uid| store.user(uid)));

    let mut source_avatar_url = None;
    if let Some(user) = source_user {
        let author = author_from_user(user);
        let own = own_handle.trim();
        if !author.handle.is_empty() && (own.is_empty() || !author.handle.eq_ignore_ascii_case(own))
        {
            source_avatar_url = user.profile_image_url.clone();
            media.source_author = Some(author);
        }
    }
    Some(ApiMediaAttach {
        media,
        base_url,
        source_avatar_url,
    })
}

fn strip_synthetic_ellipsis<'a>(body_shown: &'a str, note: &str) -> &'a str {
    let trimmed = body_shown.trim_end();
    if let Some(without) = trimmed.strip_suffix('…') {
        let prefix = without.trim_end();
        if note.starts_with(prefix) && !note[prefix.len()..].starts_with('…') {
            return prefix;
        }
    }
    trimmed
}

/// The displayed body: `text` cut to `display_text_range`, in code points.
pub fn display_text(tweet: &ApiTweet) -> String {
    let Some(range) = tweet.display_text_range.as_deref() else {
        return well_formed(&tweet.text);
    };
    let start = range.first().copied().unwrap_or(0).max(0) as usize;
    let end = range.get(1).copied().map(|v| v.max(0) as usize);
    well_formed(slice_chars(&tweet.text, start, end))
}

fn slice_chars(text: &str, start: usize, end: Option<usize>) -> &str {
    let mut byte_start = text.len();
    let mut byte_end = text.len();
    let end = end.unwrap_or(usize::MAX);
    if start >= end {
        return "";
    }
    for (idx, (byte_idx, _)) in text.char_indices().enumerate() {
        if idx == start {
            byte_start = byte_idx;
        }
        if idx == end {
            byte_end = byte_idx;
            break;
        }
    }
    if byte_start >= byte_end {
        ""
    } else {
        &text[byte_start..byte_end]
    }
}

/// An X API v2 user object as an [`Author`].
pub fn author_from_user(user: &ApiUser) -> Author {
    let verified = match user
        .verified_type
        .as_deref()
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("business") => Verified::Business,
        Some("government") => Verified::Government,
        Some("blue") => Verified::Blue,
        Some("none") => Verified::None,
        _ if user.verified => Verified::Blue,
        _ => Verified::None,
    };
    let affiliate = user
        .affiliation
        .as_ref()
        .and_then(|aff| aff.description.as_deref())
        .filter(|desc| !desc.is_empty())
        .map(|desc| Affiliate {
            name: well_formed(desc),
            badge: None,
        });
    Author {
        name: well_formed(&user.name),
        handle: user.username.clone(),
        verified,
        avatar: None,
        // X API v2 does not return `profile_image_shape`; verified business
        // organizations always use a square avatar on X.
        square_avatar: verified == Verified::Business,
        protected: user.protected,
        affiliate,
    }
}

fn convert_media(entry: &ApiMedia) -> Media {
    let kind = match entry.kind.as_str() {
        "video" => MediaKind::Video,
        "animated_gif" => MediaKind::Gif,
        _ => MediaKind::Image,
    };
    let alt = entry
        .alt_text
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(well_formed);
    let duration = entry
        .duration_ms
        .filter(|&ms| ms > 0.0)
        .map(|ms| (ms / 1000.0) as f32);
    Media {
        kind,
        width: entry.width,
        height: entry.height,
        alt,
        data: None,
        duration,
        source_author: None,
    }
}

fn media_base_url(entry: &ApiMedia) -> Option<&str> {
    match entry.kind.as_str() {
        "video" | "animated_gif" => entry.preview_image_url.as_deref().or(entry.url.as_deref()),
        _ => entry.url.as_deref().or(entry.preview_image_url.as_deref()),
    }
    .filter(|u| !u.is_empty())
}

fn media_of(
    tweet: &ApiTweet,
    own_handle: &str,
    store: &ApiStore,
    missing: &mut BTreeSet<String>,
) -> (Vec<Media>, Vec<MediaItemPlan>) {
    let mut out = Vec::new();
    let mut plans = Vec::new();
    let Some(attachments) = &tweet.attachments else {
        return (out, plans);
    };
    for (orig_idx, key) in attachments.media_keys.iter().enumerate() {
        let Some(entry) = store.media(key) else {
            continue;
        };
        if entry.width == 0 || entry.height == 0 {
            continue;
        }
        let mut media = convert_media(entry);
        let mut source_avatar_url = None;
        let source_id = attachments.media_source_tweet_id.get(orig_idx).or_else(|| {
            (attachments.media_source_tweet_id.len() == 1 && attachments.media_keys.len() == 1)
                .then(|| &attachments.media_source_tweet_id[0])
        });
        if let Some(sid) = source_id.filter(|sid| sid.as_str() != tweet.id.as_str()) {
            match store.tweet(sid) {
                Some(source_tweet) => {
                    if let Some(uid) = source_tweet.author_id.as_deref() {
                        match store.user(uid) {
                            Some(user) => {
                                let author = author_from_user(user);
                                if !author.handle.is_empty()
                                    && !author.handle.eq_ignore_ascii_case(own_handle)
                                {
                                    source_avatar_url = user.profile_image_url.clone();
                                    media.source_author = Some(author);
                                }
                            }
                            None => {
                                missing.insert(sid.clone());
                            }
                        }
                    }
                }
                None => {
                    missing.insert(sid.clone());
                }
            }
        }
        plans.push(MediaItemPlan {
            base_url: media_base_url(entry).map(str::to_string),
            source_avatar_url,
        });
        out.push(media);
    }
    (out, plans)
}

fn poll_of(
    tweet: &ApiTweet,
    store: &ApiStore,
    now_ms: u64,
    depth: usize,
    missing: &mut BTreeSet<String>,
) -> Option<Poll> {
    let poll_id = tweet
        .attachments
        .as_ref()
        .and_then(|a| a.poll_ids.first())?;
    let Some(poll) = store.poll(poll_id) else {
        // X API v2 expands `attachments.poll_ids` only on the primary tweet,
        // not on referenced tweets; queue the quoted tweet for the batch wave.
        if depth > 0 {
            missing.insert(tweet.id.clone());
        }
        return None;
    };
    let mut options: Vec<&ApiPollOption> = poll.options.iter().collect();
    options.sort_by_key(|o| o.position);
    let mut choices = Vec::with_capacity(options.len());
    let mut counts = Vec::with_capacity(options.len());
    for option in options {
        let label = well_formed(&option.label);
        if label.trim().is_empty() {
            continue;
        }
        choices.push(label);
        counts.push(option.votes);
    }
    if choices.len() < 2 {
        return None;
    }
    let closed = poll
        .voting_status
        .as_deref()
        .is_some_and(|s| s.eq_ignore_ascii_case("closed"));
    let has_votes = closed || counts.iter().any(|&c| c > 0);
    let seconds_left = if has_votes {
        None
    } else if let Some(end_ms) = poll.end_datetime.as_deref().and_then(parse_iso_utc_ms) {
        if now_ms > 0 {
            Some(end_ms.saturating_sub(now_ms) / 1000)
        } else {
            poll.duration_minutes
                .filter(|&m| m > 0)
                .map(|m| m.saturating_mul(60))
        }
    } else {
        poll.duration_minutes
            .filter(|&m| m > 0)
            .map(|m| m.saturating_mul(60))
    };
    Some(Poll {
        choices,
        votes: has_votes.then_some(counts),
        seconds_left,
    })
}

fn is_media_url_entity(url: &ApiUrlEntity) -> bool {
    if url.media_key.is_some() {
        return true;
    }
    url.display_url.as_deref().is_some_and(|d| {
        d.starts_with("pic.twitter.com/")
            || d.starts_with("pic.x.com/")
            || d.eq_ignore_ascii_case("pic.twitter.com")
            || d.eq_ignore_ascii_case("pic.x.com")
    })
}

/// The payload's display forms and unwound crawl targets, keyed by the token
/// written in the post text.
fn display_links(
    tweet: &ApiTweet,
    is_long: bool,
) -> (BTreeMap<String, LinkMeta>, BTreeMap<String, ApiLinkInfo>) {
    let mut links = BTreeMap::new();
    let mut targets = BTreeMap::new();
    let mut record = |written: &str, entity: &ApiUrlEntity| {
        if written.is_empty() || is_media_url_entity(entity) {
            return;
        }
        let display = entity
            .display_url
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(well_formed);
        if let Some(display) = &display {
            let entry = links
                .entry(written.to_string())
                .or_insert_with(LinkMeta::default);
            entry.display = Some(display.clone());
        } else if entity.expanded_url.is_some() || entity.unwound_url.is_some() {
            links
                .entry(written.to_string())
                .or_insert_with(LinkMeta::default);
        }
        let target_url = entity
            .unwound_url
            .as_deref()
            .or(entity.expanded_url.as_deref())
            .filter(|s| !s.is_empty())
            .unwrap_or(written)
            .to_string();
        let image_url = entity
            .images
            .iter()
            .find(|img| !img.url.is_empty())
            .map(|img| img.url.clone());
        targets.insert(
            written.to_string(),
            ApiLinkInfo {
                target_url,
                display_url: display,
                image_url,
            },
        );
    };

    if let Some(entities) = &tweet.entities {
        for url in &entities.urls {
            record(&url.url, url);
        }
    }
    if is_long {
        if let Some(note) = &tweet.note_tweet {
            let note_text = note.text.as_deref().unwrap_or_default();
            if let Some(entities) = &note.entities {
                for url in &entities.urls {
                    if let (Some(start), Some(end)) = (url.start, url.end) {
                        let written = slice_chars(note_text, start, Some(end));
                        if !written.is_empty() {
                            record(written, url);
                        }
                    }
                    if !url.url.is_empty() {
                        record(&url.url, url);
                    }
                }
            }
        }
    }
    (links, targets)
}

fn entity_labels(tweet: &ApiTweet, is_long: bool) -> BTreeMap<String, String> {
    let mut labels = BTreeMap::new();
    let mut collect = |source: &str, mentions: &[ApiMentionEntity]| {
        for mention in mentions {
            if mention.username.is_empty() {
                continue;
            }
            let (Some(start), Some(end)) = (mention.start, mention.end) else {
                continue;
            };
            let written = slice_chars(source, start, Some(end));
            if !written.is_empty() {
                labels.insert(written.to_string(), format!("@{}", mention.username));
            }
        }
    };
    if is_long {
        if let Some(note) = &tweet.note_tweet {
            if let (Some(text), Some(entities)) = (&note.text, &note.entities) {
                collect(text, &entities.mentions);
            }
        }
    } else if let Some(entities) = &tweet.entities {
        collect(&tweet.text, &entities.mentions);
    }
    labels
}

/// Parses an ISO-8601 UTC timestamp (`YYYY-MM-DDTHH:MM:SS[.sss]Z`) into epoch
/// milliseconds.
pub fn parse_iso_utc_ms(text: &str) -> Option<u64> {
    let text = text.trim().strip_suffix('Z')?;
    let (date, time) = text.split_once('T')?;
    let mut d = date.split('-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: u32 = d.next()?.parse().ok()?;
    let day: u32 = d.next()?.parse().ok()?;
    if d.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let (hms, frac) = match time.split_once('.') {
        Some((hms, frac)) => (hms, Some(frac)),
        None => (time, None),
    };
    let mut t = hms.split(':');
    let hour: u64 = t.next()?.parse().ok()?;
    let minute: u64 = t.next()?.parse().ok()?;
    let second: u64 = t.next()?.parse().ok()?;
    if t.next().is_some() || hour >= 24 || minute >= 60 || second >= 60 {
        return None;
    }
    let millis: u64 = match frac {
        Some(f) if !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()) => {
            let mut value = 0u64;
            let bytes = f.as_bytes();
            for i in 0..3 {
                let digit = bytes.get(i).map(|b| (b - b'0') as u64).unwrap_or(0);
                value = value * 10 + digit;
            }
            value
        }
        Some(_) => return None,
        None => 0,
    };
    // Howard Hinnant's `days_from_civil`.
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + u64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe as i64 - 719_468;
    if days < 0 {
        return None;
    }
    let secs = (days as u64)
        .checked_mul(86_400)?
        .checked_add(hour * 3600 + minute * 60 + second)?;
    secs.checked_mul(1000)?.checked_add(millis)
}

/// Decodes HTML entities once. X API v2 returns `&amp;`, `&lt;`, `&gt;` in
/// post text, notes, names, and poll labels.
pub fn well_formed(text: &str) -> String {
    crate::cards::decode_entities(text)
}

// ---------------------------------------------------------------------------
// Status URL parsing
// ---------------------------------------------------------------------------

/// The status id in an `x.com`/`twitter.com` URL, if there is one.
pub fn status_id(url: &str) -> Option<String> {
    status_ref(url).map(|reference| reference.id)
}

/// The screen name an `x.com/<handle>/status/<id>` URL names, if it is a valid
/// one (1–15 of `[A-Za-z0-9_]`, and not the `i` of `/i/status/<id>`).
pub fn status_handle(url: &str) -> Option<String> {
    let parsed = crate::urlsafety::Url::parse(url)?;
    if !crate::cards::is_x_host(&parsed.host) {
        return None;
    }
    let segments: Vec<&str> = parsed.path.split('/').filter(|s| !s.is_empty()).collect();
    if segments.first() == Some(&"i") {
        return None;
    }
    let at = segments
        .iter()
        .position(|s| *s == "status" || *s == "statuses")?;
    let handle = segments.get(at.checked_sub(1)?)?;
    let valid = (1..=15).contains(&handle.len())
        && handle
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
        && *handle != "i";
    valid.then(|| (*handle).to_string())
}

/// A status URL, and which of the post's media items it names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusRef {
    pub id: String,
    /// `Some((kind, index))` for `/video/<N>` or `/photo/<N>`; `index` is 0-based.
    pub media: Option<(MediaKind, usize)>,
}

/// The status URL in `url`, with its media suffix if it has one.
pub fn status_ref(url: &str) -> Option<StatusRef> {
    let parsed = crate::urlsafety::Url::parse(url)?;
    if !crate::cards::is_x_host(&parsed.host) {
        return None;
    }
    let segments: Vec<&str> = parsed.path.split('/').filter(|s| !s.is_empty()).collect();
    for (index, segment) in segments.iter().enumerate() {
        if (*segment == "status" || *segment == "statuses") && index + 1 < segments.len() {
            let id = segments[index + 1];
            if id.is_empty() || !id.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            let media = match (segments.get(index + 2), segments.get(index + 3)) {
                (Some(kind), Some(number)) => {
                    let kind = match kind.to_ascii_lowercase().as_str() {
                        "video" => Some(MediaKind::Video),
                        "photo" => Some(MediaKind::Image),
                        _ => None,
                    };
                    kind.and_then(|kind| {
                        number
                            .parse::<usize>()
                            .ok()
                            .filter(|number| *number >= 1)
                            .map(|number| (kind, number - 1))
                    })
                }
                _ => None,
            };
            return Some(StatusRef {
                id: id.to_string(),
                media,
            });
        }
    }
    None
}

/// `https://x.com/i/status/<id>`, the canonical public permalink for a post ID.
pub fn canonical_url(id: &str) -> String {
    format!("https://x.com/i/status/{id}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_store() -> ApiStore {
        let resp: ApiResponse = serde_json::from_value(serde_json::json!({
            "data": {
                "id": "20",
                "text": "just setting up my twttr https://t.co/abc",
                "display_text_range": [0, 24],
                "created_at": "2006-03-21T20:50:14.000Z",
                "author_id": "12",
                "entities": {
                    "urls": [{
                        "start": 25,
                        "end": 41,
                        "url": "https://t.co/abc",
                        "expanded_url": "https://example.com/a",
                        "display_url": "example.com/a",
                        "unwound_url": "https://example.com/final"
                    }]
                },
                "public_metrics": {
                    "reply_count": 1,
                    "retweet_count": 2,
                    "quote_count": 3,
                    "like_count": 4,
                    "bookmark_count": 5,
                    "impression_count": 6
                }
            },
            "includes": {
                "users": [{
                    "id": "12",
                    "name": "jack",
                    "username": "jack",
                    "verified": true,
                    "verified_type": "business",
                    "pinned_tweet_id": "20",
                    "affiliation": { "description": "Block" }
                }]
            }
        }))
        .unwrap();
        let mut store = ApiStore::default();
        store.insert_tweet(resp.data.unwrap());
        store.merge_includes(resp.includes.unwrap());
        store
    }

    #[test]
    fn converts_an_api_v2_response() {
        let store = sample_store();
        let built = build_post(&store, "20", Some("2026-11-10T00:00:00.000Z"), 0, 2).unwrap();
        assert!(built.pinned);
        let post = built.post;
        assert_eq!(post.text, "just setting up my twttr");
        assert_eq!(post.author.handle, "jack");
        assert_eq!(post.author.verified, Verified::Business);
        assert!(post.author.square_avatar);
        assert_eq!(
            post.author.affiliate.as_ref().map(|a| a.name.as_str()),
            Some("Block")
        );
        assert_eq!(
            post.links
                .get("https://t.co/abc")
                .unwrap()
                .display
                .as_deref(),
            Some("example.com/a")
        );
        assert_eq!(
            built.link_info["https://t.co/abc"].target_url,
            "https://example.com/final"
        );
        let counts = post.counts.unwrap();
        assert_eq!(counts.reposts, 5);
        assert_eq!(counts.likes, 4);
        assert_eq!(counts.views, 6);
        assert_eq!(counts.bookmarks, 5);
        assert_eq!(post.created_at.as_deref(), Some("2006-03-21T20:50:14.000Z"));
    }

    #[test]
    fn display_range_is_code_points() {
        let tweet = ApiTweet {
            id: "1".into(),
            text: "ESPN \u{1f440} tail".into(),
            display_text_range: Some(vec![0, 6]),
            ..Default::default()
        };
        assert_eq!(display_text(&tweet), "ESPN \u{1f440}");
    }

    #[test]
    fn decodes_markup_entities() {
        assert_eq!(
            well_formed("Peace &amp; Development"),
            "Peace & Development"
        );
        assert_eq!(well_formed("&#x1f440;"), "\u{1f440}");
    }

    #[test]
    fn parses_iso_utc_timestamps() {
        assert_eq!(
            parse_iso_utc_ms("2006-03-21T20:50:14.000Z"),
            Some(1_142_974_214_000)
        );
        assert_eq!(
            parse_iso_utc_ms("2024-02-29T23:59:59Z"),
            Some(1_709_251_199_000)
        );
    }

    #[test]
    fn status_handles() {
        assert_eq!(
            status_handle("https://x.com/rauchg/status/1").as_deref(),
            Some("rauchg")
        );
        assert_eq!(
            status_handle("https://twitter.com/NASA_Goddard/statuses/1?s=20").as_deref(),
            Some("NASA_Goddard")
        );
        assert_eq!(status_handle("https://x.com/i/status/1"), None);
        assert_eq!(status_handle("https://x.com/i/web/status/1"), None);
        assert_eq!(status_handle("https://x.com/not-a-handle!/status/1"), None);
        assert_eq!(status_handle("https://example.com/rauchg/status/1"), None);
    }

    #[test]
    fn status_ids_and_canonical_urls() {
        assert_eq!(
            status_id("https://x.com/jack/status/20").as_deref(),
            Some("20")
        );
        assert_eq!(
            status_id("https://twitter.com/i/web/status/123?s=20").as_deref(),
            Some("123")
        );
        assert_eq!(status_id("https://x.com/jack"), None);
        assert_eq!(status_id("https://example.com/status/20"), None);
        assert_eq!(canonical_url("20"), "https://x.com/i/status/20");
    }

    #[test]
    fn long_posts_take_the_note_body() {
        let mut store = sample_store();
        store.tweets.get_mut("20").unwrap().text = "short".into();
        store.tweets.get_mut("20").unwrap().display_text_range = None;
        store.tweets.get_mut("20").unwrap().note_tweet = Some(ApiNoteTweet {
            text: Some("short and a much longer body that was cut".into()),
            entities: None,
        });
        let post = tweet_to_post(&store, "20", None).unwrap();
        assert_eq!(post.text, "short and a much longer body that was cut");
        assert_eq!(post.long_post, Some(true));
        assert_eq!(post.long_post_body.as_deref(), Some("short"));
    }

    #[test]
    fn strips_synthetic_ellipsis_on_truncated_note() {
        let mut store = sample_store();
        store.tweets.get_mut("20").unwrap().text = "hello world…".into();
        store.tweets.get_mut("20").unwrap().display_text_range = None;
        store.tweets.get_mut("20").unwrap().note_tweet = Some(ApiNoteTweet {
            text: Some("hello world and more text here".into()),
            entities: None,
        });
        let post = tweet_to_post(&store, "20", None).unwrap();
        assert_eq!(post.long_post, Some(true));
        assert_eq!(post.long_post_body.as_deref(), Some("hello world"));
    }

    #[test]
    fn collects_missing_level2_quote_ids() {
        let resp: ApiResponse = serde_json::from_value(serde_json::json!({
            "data": {
                "id": "1",
                "text": "outer",
                "referenced_tweets": [{ "type": "quoted", "id": "2" }]
            },
            "includes": {
                "tweets": [{
                    "id": "2",
                    "text": "middle",
                    "referenced_tweets": [{ "type": "quoted", "id": "3" }]
                }]
            }
        }))
        .unwrap();
        let mut store = ApiStore::default();
        store.insert_tweet(resp.data.unwrap());
        store.merge_includes(resp.includes.unwrap());
        let built = build_post(&store, "1", None, 0, 2).unwrap();
        assert_eq!(built.missing_tweet_ids, vec!["3".to_string()]);
        // Budget 1 stops before level 2, so "3" is not requested.
        let shallow = build_post(&store, "1", None, 0, 1).unwrap();
        assert!(shallow.missing_tweet_ids.is_empty());
    }
}
