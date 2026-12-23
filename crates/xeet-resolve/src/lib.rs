//! `xeet-resolve`: post text or an X post URL → a complete `model::Post`.
//!
//! The renderer is a pure function; everything a preview needs from the network
//! has to arrive as input (PLAN.md §6). This crate is that step, and it is the
//! same step for every target — the playground, the HTTP function, the CLI, the
//! browser — because the *rules* live here and only the I/O is injected.
//!
//! ```text
//!   text ──┐                     ┌─→ links: {url: LinkMeta}   (cards, display)
//!   x.com ─┼─→ resolve(…, F, L, C) ─→ media: {url: MediaAsset}  (bytes + variant)
//!   JSON ──┘                     └─→ warnings, source
//! ```
//!
//! # The interface
//!
//! ```no_run
//! # async fn demo(host: impl xeet_resolve::Fetch) {
//! use xeet_resolve::{resolve, Options};
//! let resolved = resolve(
//!     "daemons: https://t.co/jO01BMGwXr",
//!     Options::default(),
//!     &host,                       // impl Fetch
//!     None::<&NoLookup>,           // optional impl Lookup
//!     None::<&NoCache>,            // optional impl Cache
//!     None::<&NoClock>,            // optional impl Clock
//! )
//! .await;
//! # }
//! # struct NoLookup; impl xeet_resolve::Lookup for NoLookup {
//! #   async fn lookup(&self, _host: &str) -> Result<Vec<std::net::IpAddr>, xeet_resolve::LookupError> { Ok(vec![]) }
//! # }
//! # struct NoCache; impl xeet_resolve::Cache for NoCache {
//! #   async fn get(&self, _key: &str) -> Option<xeet_resolve::CacheEntry> { None }
//! #   async fn set(&self, _key: &str, _entry: xeet_resolve::CacheEntry) {}
//! # }
//! # struct NoClock; impl xeet_resolve::Clock for NoClock { fn now_ms(&self) -> u64 { 0 } }
//! ```
//!
//! Nothing here depends on a runtime: the futures are plain `core::future`
//! futures the host drives (an `await` in Node, `wasm_bindgen_futures::spawn_local`
//! in a browser, or a `futures` executor in the CLI). Nothing here opens a socket:
//! see [`Fetch`], [`Lookup`] and [`Cache`].
//!
//! # What it does, and where the rules come from
//!
//! Every rule below was derived from live evidence and lives in the docs, which
//! are the reference for this port:
//!
//! - `docs/LINK-CARDS.md` — the crawler: `Twitterbot/1.0` (which is what makes
//!   `t.co` answer 301 rather than an interstitial), ≤10 hops plus
//!   `<meta http-equiv=refresh>`, `robots.txt` for the Twitterbot group, the
//!   `twitter:*` → `og:*` fallbacks, OG-only → `summary`, an X self-link having
//!   no card, X's text maxima, image type/size limits, and the display form.
//! - `docs/MEDIA.md` — the pixels: X's `srcset` variants (`small` 680, `medium`
//!   1200, `large` 2048 device px) chosen by slot × dpr, avatar sizes
//!   (`_normal`/`_x96`/`_reasonably_small`), video/GIF posters as `Media::data`,
//!   and never the original.
//! - `docs/E2E.md` — an X post is fetched from the official X API v2
//!   (`GET https://api.x.com/2/tweets/{id}` / `GET /2/tweets?ids=…`) using a
//!   caller-supplied bearer token (`Options::api_key`); `longPostBody`,
//!   `reposts = retweets + quotes`, reply-ness and `pinned` come from the API.
//!
//! # Safety
//!
//! This runs server-side on user input (a paste), so:
//!
//! - `http`/`https` only, and **default ports only**;
//! - every hop's host is checked: an IP literal is classified here, and when a
//!   [`Lookup`] is provided every address it resolves to must be public
//!   (loopback, private, CGNAT, link-local — including `169.254.169.254` —,
//!   multicast, reserved, unique-local and the IPv4-mapped/6to4/NAT64 forms of
//!   those are refused). Without a `Lookup` — a browser has no DNS — the
//!   literal check still applies, and the host's `fetch` is responsible for the
//!   rest (see [`Lookup`]);
//! - redirects are followed by this library, never by the host, so the guard runs
//!   on every hop;
//! - 5 s per URL, 10 hops, 1 MB of HTML, 5 MB per image, content-type checked
//!   before a body is parsed;
//! - no cookies and no request bodies; `Authorization: Bearer` is sent only to
//!   `https://api.x.com` and never forwarded across redirects.
//!
//! # Errors
//!
//! [`Error`] carries a stable `code`, a message and — for a rejected post — the
//! `fields` an editor underlines, the same shape the renderer's errors have.

#![forbid(unsafe_code)]

mod attach;
pub mod cards;
pub mod fetch;
pub mod image;
pub mod media;
pub mod post;
pub mod urlsafety;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::{pin, Pin};
use std::task::{Poll, Waker};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use xeet_core::limits::Limits;
use xeet_core::model::{LinkMeta, Post};

pub use fetch::{
    Cache, CacheEntry, Clock, Fetch, FetchError, Lookup, LookupError, Method, Redirect, Request,
    Response,
};
pub use media::{avatar_url, slot_width, variant_for, variant_url, Layout, AVATAR_CSS};
pub use post::{canonical_url, status_id, status_ref, StatusRef};
pub use urlsafety::Url;

// The image slots the resolver fills, and how X draws each one. Written as a
// plan per slot so the inliner reads as data rather than as branches.
//
// The sizes are the renderer's (`crates/xeet-core/src/cards/quote.rs`): a quoted
// post's avatar is 24 px full-width or 16 px in the compact form, its thumbnail
// 96 px; X's nested quote preview — one level further in, the part the renderer
// does not draw itself — is a 16 px avatar and a single 64×64 square
// (`nested-quote-preview-SIs_tkfq`). Nothing here picks an original: the variant
// is chosen from X's own `srcset` widths.

/// Which post of the resolved tree a set of images belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Slot {
    /// The post's own media, laid out in the cell's grid.
    Post,
    /// The quoted post: full-width when the cell has no media of its own, a
    /// 96 px thumbnail beside the text when it does.
    Quote,
    /// The quoted post's own quote: one thumbnail, one small avatar.
    QuoteQuote,
}

/// How one slot is fetched.
///
/// `Copy` because the plans are handed around by value (`POST_PLAN`, …) and a
/// batch of payloads keeps them in a list while it plans its fetches.
#[derive(Clone, Copy)]
pub(crate) struct MediaPlan {
    slot: Slot,
    layout: Layout,
    /// `""`, `"quoted "` or `"quoted quoted "`: the role prefix `source.media`
    /// keys carry (`quoted quoted media:0`, `quoted quoted avatar`, …).
    prefix: &'static str,
    /// A nested quote draws its first media item only.
    only_first: bool,
    /// A nested quote's thumbnail is 64×64, so `small` (680w) covers dpr 1–3;
    /// `None` means derive the variant from the slot width (the grid and quote
    /// tables).
    variant: Option<&'static str>,
    /// The avatar's CSS size, which picks X's `srcset` step.
    avatar_css: f32,
}

/// The post's own images: the full-width cell.
pub(crate) const POST_PLAN: MediaPlan = MediaPlan {
    slot: Slot::Post,
    layout: Layout::Grid,
    prefix: "",
    only_first: false,
    variant: None,
    avatar_css: media::AVATAR_CSS,
};

/// The quoted post: `Layout::Quote` reproduces the quote card's own `sizes`.
pub(crate) const QUOTE_PLAN: MediaPlan = MediaPlan {
    slot: Slot::Quote,
    layout: Layout::Quote,
    prefix: "quoted ",
    only_first: false,
    variant: None,
    avatar_css: media::AVATAR_CSS,
};

/// The quoted post's quote, as X's nested preview draws it: a 16 px avatar and
/// at most one thumbnail. Small on purpose — it is never bigger than 64 px.
pub(crate) const NESTED_PLAN: MediaPlan = MediaPlan {
    slot: Slot::QuoteQuote,
    layout: Layout::Quote,
    prefix: "quoted quoted ",
    only_first: true,
    variant: Some("small"),
    avatar_css: media::AVATAR_COMPACT_CSS,
};

// ---------------------------------------------------------------------------
// Options and the result
// ---------------------------------------------------------------------------

/// How the caller wants the post resolved.
///
/// `Serialize`/`Deserialize` are here for the wrappers: the wasm export takes
/// this struct as JSON, and a recorded test can replay the options it used.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Options {
    /// Official X API v2 bearer token (`Authorization: Bearer <api_key>`).
    /// Required when resolving `x.com`/`twitter.com` status URLs, trailing quote
    /// links, or `/status/<id>/video|photo/<N>` attachments. Plain text, link
    /// cards, direct `twimg` URLs, and post JSON without status URLs need none.
    ///
    /// Never serialized back out and only ever sent to `https://api.x.com`
    /// without following redirects.
    #[serde(default, skip_serializing)]
    pub api_key: Option<String>,
    /// Inline image bytes (`Media::data`, `Author::avatar`, card images). Off
    /// means the post still gets the *descriptions* (sizes, cards, display) but
    /// no pixels: that is the cheap path a typist needs.
    pub media: bool,
    /// The viewport the post will be rendered at, which picks the image variant
    /// exactly as X's `srcset` would.
    pub width: f32,
    pub dpr: f32,
    /// `web-timeline` or `web-detail`. The variant table does not use it today;
    /// it is here because the render options are the honest input.
    pub surface: String,
    /// How many of the post's URLs to resolve (X cards one; four is a draft).
    pub max_links: usize,
    /// The render limits (image bytes, per-image pixels). Defaults to
    /// `Limits::standard()`; not part of the wire form (a caller that wants
    /// other limits passes them to the renderer, which owns validation).
    #[serde(skip)]
    pub limits: Limits,
    /// The reference time for relative timestamps, as ISO 8601. The crate has no
    /// clock; a caller that wants "3h" passes it.
    pub now: Option<String>,
    /// Wall-clock milliseconds, used to stamp cache entries when no [`Clock`] is
    /// given.
    pub now_ms: u64,
    /// Seconds of network budget per URL.
    pub timeout_ms: u64,
    /// `usr`-level overrides, for tests and for a host with its own policy.
    pub hops: usize,
    pub html_bytes: usize,
    pub image_bytes: usize,
    pub cache_ttl_ms: u64,
    pub error_ttl_ms: u64,
    /// Origins exempt from the address guard (the offline fixtures). Never set
    /// by the shipped wrappers.
    pub allow_hosts: Vec<String>,
    /// Ignore the cache and fetch everything again (`?refresh=1`).
    pub refresh: bool,
}

impl std::fmt::Debug for Options {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Options")
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("media", &self.media)
            .field("width", &self.width)
            .field("dpr", &self.dpr)
            .field("surface", &self.surface)
            .field("max_links", &self.max_links)
            .field("now", &self.now)
            .field("now_ms", &self.now_ms)
            .field("timeout_ms", &self.timeout_ms)
            .field("hops", &self.hops)
            .field("html_bytes", &self.html_bytes)
            .field("image_bytes", &self.image_bytes)
            .field("cache_ttl_ms", &self.cache_ttl_ms)
            .field("error_ttl_ms", &self.error_ttl_ms)
            .field("allow_hosts", &self.allow_hosts)
            .field("refresh", &self.refresh)
            .finish()
    }
}

impl Default for Options {
    fn default() -> Options {
        Options {
            api_key: None,
            media: false,
            width: 600.0,
            dpr: 2.0,
            surface: "web-timeline".to_string(),
            max_links: 4,
            limits: Limits::standard(),
            now: None,
            now_ms: 0,
            timeout_ms: 5000,
            hops: 10,
            html_bytes: 1024 * 1024,
            image_bytes: 5 * 1024 * 1024,
            cache_ttl_ms: 60 * 60 * 1000,
            error_ttl_ms: 10 * 60 * 1000,
            allow_hosts: Vec::new(),
            refresh: false,
        }
    }
}

/// One resolved link: the renderer's `LinkMeta` plus what it took to get there.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedLink {
    pub meta: LinkMeta,
    /// `[{url, status}]`, in order. The last entry is the page that was parsed.
    pub chain: Vec<Hop>,
    pub final_url: String,
    /// The card-relevant `<meta>` tags, as the page wrote them.
    pub tags: BTreeMap<String, String>,
    /// The card image URL, before any bytes were fetched.
    pub image_url: Option<String>,
    /// The card image itself, when `Options::media` was on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<MediaAsset>,
    pub notes: Vec<String>,
    pub cached: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Hop {
    pub url: String,
    pub status: u16,
}

/// One inlined asset. Bytes are base64 in the JSON the wrappers return; the
/// `bytes` field here is the encoded length, so a caller can budget without
/// decoding.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaAsset {
    /// `small`/`medium`/`large` for post media, `_normal`/`_x96`/
    /// `_reasonably_small` for an avatar, `bigger` for a badge, `card` for a
    /// card image, `original` for the payload URL.
    pub variant: String,
    pub bytes: usize,
    pub width: u32,
    pub height: u32,
    /// Which slot it fills: `media:0`, `avatar`, `badge`, `card`,
    /// `quoted media:0`, `quoted avatar`, …
    pub role: String,
    /// The bytes, base64. `None` when `Options::media` was false.
    pub data: Option<String>,
}

/// Where a URL-resolved post came from.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Source {
    pub url: Option<String>,
    pub id: Option<String>,
    pub app_version: Option<String>,
    /// The page the payload came from. The host decides whether to keep it (the
    /// playground writes it for Chrome's page mode).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page_html: Option<String>,
    pub pinned: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Resolved {
    pub post: Post,
    /// Keyed by the URL **as written in the text**, which is what `rules` looks
    /// up; the payload's own `display` wins when there is one.
    pub links: BTreeMap<String, ResolvedLink>,
    /// Keyed by the URL that was fetched (the variant, for post media).
    pub media: BTreeMap<String, MediaAsset>,
    pub source: Source,
    pub warnings: Vec<String>,
}

/// A failure with the code the wrappers surface.
#[derive(Clone, Debug)]
pub enum Error {
    /// The input is not a post (bad JSON, wrong shape).
    Input(String),
    /// The input is a post but the renderer's limits reject it: `(path, message)`.
    Invalid(Vec<(String, String)>),
    /// The URL could not be resolved (blocked, 404, no payload, …).
    Unresolved { code: &'static str, message: String },
    /// The host refused the destination (its own policy, CORS, DNS).
    Blocked(String),
    /// The address guard refused it: a private or reserved address, a
    /// non-default port, or a name that resolves to one of those.
    Address(String),
    /// The host's fetch failed.
    Transport(String),
}

impl Error {
    pub fn code(&self) -> &'static str {
        match self {
            Error::Input(_) => "invalid_json",
            Error::Invalid(_) => "invalid_post",
            Error::Unresolved { code, .. } => code,
            Error::Blocked(_) => "blocked",
            Error::Address(_) => "private_address",
            Error::Transport(_) => "network_error",
        }
    }

    pub fn status(&self) -> u16 {
        match self {
            Error::Input(_) | Error::Invalid(_) => 400,
            Error::Unresolved { code, .. } => match *code {
                "bad_request" | "invalid_url" => 400,
                "missing_api_key" | "unauthorized" => 401,
                "forbidden" => 403,
                "not_found" => 404,
                "rate_limited" => 429,
                "timeout" => 504,
                _ => 502,
            },
            Error::Blocked(_) | Error::Address(_) => 400,
            Error::Transport(_) => 502,
        }
    }

    pub fn message(&self) -> String {
        match self {
            Error::Input(message)
            | Error::Blocked(message)
            | Error::Address(message)
            | Error::Transport(message) => message.clone(),
            Error::Invalid(problems) => problems
                .iter()
                .map(|(path, message)| format!("{path}: {message}"))
                .collect::<Vec<_>>()
                .join("; "),
            Error::Unresolved { message, .. } => message.clone(),
        }
    }

    /// `{code, status, message, fields?}`, the wrappers' error body.
    pub fn to_json(&self) -> serde_json::Value {
        let mut value = serde_json::json!({
            "code": self.code(),
            "status": self.status(),
            "message": self.message(),
        });
        if let Error::Invalid(problems) = self {
            value["fields"] = problems
                .iter()
                .map(|(path, message)| serde_json::json!({ "path": path, "message": message }))
                .collect();
        }
        value
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code(), self.message())
    }
}

impl std::error::Error for Error {}

// ---------------------------------------------------------------------------
// resolve
// ---------------------------------------------------------------------------

/// Resolves **one link** the way X's crawler would: robots.txt, redirects,
/// card tags, the display form, and (with `Options::media`) the card image.
///
/// This is the entry the HTTP function's `POST /resolve-links` uses: a caller
/// with URLs of its own does not need a post.
pub async fn resolve_link<F, L, C, K>(
    url: &str,
    opts: Options,
    fetch: &F,
    lookup: Option<&L>,
    cache: Option<&C>,
    clock: Option<&K>,
) -> Result<ResolvedLink, Error>
where
    F: Fetch,
    L: Lookup,
    C: Cache,
    K: Clock,
{
    let ctx = Ctx::new(opts, fetch, lookup, cache, clock);
    run_link(&ctx, url).await
}

/// Resolves `input` (draft text, an X post URL, or post JSON) into a
/// [`Resolved`]. See the module docs for the injection points.
pub async fn resolve<F, L, C, K>(
    input: &str,
    opts: Options,
    fetch: &F,
    lookup: Option<&L>,
    cache: Option<&C>,
    clock: Option<&K>,
) -> Result<Resolved, Error>
where
    F: Fetch,
    L: Lookup,
    C: Cache,
    K: Clock,
{
    let ctx = Ctx::new(opts, fetch, lookup, cache, clock);
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(Error::Input("the input is empty".to_string()));
    }
    if trimmed.starts_with('{') {
        return resolve_json(&ctx, trimmed).await;
    }
    if let Some(id) = status_id(trimmed) {
        return resolve_post_url(&ctx, trimmed, &id).await;
    }
    let post = Post {
        text: input.to_string(),
        now: ctx.now_iso(),
        ..Post::default()
    };
    let mut resolved = Resolved {
        post,
        links: BTreeMap::new(),
        media: BTreeMap::new(),
        source: Source::default(),
        warnings: Vec::new(),
    };
    let link_urls = select_link_urls(&ctx, &resolved, None);
    let attach_plan = if resolved.post.media.is_empty() && resolved.post.poll.is_none() {
        attach::plan_from_text(&resolved.post.text, ctx.opts.limits.max_media)
    } else {
        attach::TextAttach::None
    };
    let has_attach = !matches!(attach_plan, attach::TextAttach::None);
    // "Post video"/"Post photo" and direct `twimg` URLs become the post's media;
    // otherwise a draft ending with a plain status URL is a quote. Run link
    // crawls concurrently with whichever attachment path applies.
    let trailing_quote = if !has_attach && resolved.post.quote.is_none() {
        trailing_quote_id(&resolved.post.text)
    } else {
        None
    };
    let own_handle = resolved.post.author.handle.clone();
    let (link_results, (attached, quoted)) = join2(
        crawl_selected_links(&ctx, &link_urls),
        join2(
            async {
                if has_attach {
                    Some(attach::resolve_plan(&ctx, attach_plan, &own_handle).await)
                } else {
                    None
                }
            },
            async {
                match trailing_quote.as_deref() {
                    Some(id) => Some(fetch_quote_post(&ctx, id).await),
                    None => None,
                }
            },
        ),
    )
    .await;
    apply_link_results(&ctx, &mut resolved, link_urls, link_results);
    if let Some(outcome) = attached {
        outcome.apply(&mut resolved);
    }
    if let Some(outcome) = quoted {
        outcome.apply(&ctx, &mut resolved);
    }
    Ok(resolved)
}

/// Memoized image outcome inside one `resolve` call, keyed by concrete URL.
#[derive(Clone)]
enum MemoImage {
    Ok {
        data: String,
        bytes: usize,
        width: u32,
        height: u32,
    },
    Err(String),
}

struct Ctx<'a, F, L, C, K> {
    opts: Options,
    fetch: &'a F,
    lookup: Option<&'a L>,
    cache: Option<&'a C>,
    clock: Option<&'a K>,
    /// The compiled `robots.txt` of every origin reached, so the second hop (or
    /// the second link) does not ask for it again. `RefCell` because the futures
    /// share `&Ctx` and the resolver is single-threaded by construction (see
    /// `join_all`). (DNS is *not* memoized here: `Lookup` promises a fresh
    /// answer on every hop.)
    robots: RefCell<BTreeMap<String, urlsafety::Robots>>,
    /// Waiters for in-flight `robots.txt` fetches so concurrent links to the
    /// same origin only fetch `/robots.txt` once.
    robots_inflight: RefCell<BTreeMap<String, Vec<Waker>>>,
    /// Per-resolve image memoization so duplicate URLs (e.g. a self-quote's
    /// avatar) are fetched and base64-encoded only once.
    images_memo: RefCell<BTreeMap<String, MemoImage>>,
    /// Waiters for in-flight image fetches so duplicate concurrent requests
    /// coalesce onto a single network call.
    images_inflight: RefCell<BTreeMap<String, Vec<Waker>>>,
}

impl<'a, F, L, C, K> Ctx<'a, F, L, C, K>
where
    F: Fetch,
    L: Lookup,
    C: Cache,
    K: Clock,
{
    fn new(
        opts: Options,
        fetch: &'a F,
        lookup: Option<&'a L>,
        cache: Option<&'a C>,
        clock: Option<&'a K>,
    ) -> Self {
        Ctx {
            opts,
            fetch,
            lookup,
            cache,
            clock,
            robots: RefCell::new(BTreeMap::new()),
            robots_inflight: RefCell::new(BTreeMap::new()),
            images_memo: RefCell::new(BTreeMap::new()),
            images_inflight: RefCell::new(BTreeMap::new()),
        }
    }
    fn now_ms(&self) -> u64 {
        match self.clock {
            Some(clock) => clock.now_ms(),
            None => self.opts.now_ms,
        }
    }

    /// Reference ISO-8601 timestamp for `Post::now`: explicit `Options::now`
    /// wins, then a non-zero [`Clock`] / `Options::now_ms` instant formatted as
    /// UTC (`YYYY-MM-DDTHH:MM:SS.sssZ`). Returns `None` when neither is given.
    fn now_iso(&self) -> Option<String> {
        if let Some(now) = &self.opts.now {
            return Some(now.clone());
        }
        let ms = self.now_ms();
        (ms > 0).then(|| format_iso_utc(ms))
    }

    fn allow_private(&self, url: &Url) -> bool {
        self.opts.allow_hosts.iter().any(|host| {
            host.eq_ignore_ascii_case(&url.host)
                || host.eq_ignore_ascii_case(&format!("{}:{}", url.host, url.effective_port()))
        })
    }
}

async fn resolve_json<F, L, C, K>(ctx: &Ctx<'_, F, L, C, K>, text: &str) -> Result<Resolved, Error>
where
    F: Fetch,
    L: Lookup,
    C: Cache,
    K: Clock,
{
    let value: serde_json::Value = serde_json::from_str(text)
        .map_err(|error| Error::Input(format!("the JSON does not parse: {error}")))?;
    if !value.is_object() {
        return Err(Error::Input("expected a post object".to_string()));
    }
    // `{post, options}` is the shape the MCP tools and the fixtures use.
    let (post_value, options_value) = match value.get("post").filter(|post| post.is_object()) {
        Some(post) => (post.clone(), value.get("options").cloned()),
        None => (value, None),
    };
    let opts = match options_value {
        Some(options) if !options.is_null() => xeet_core::limits::options_from_value(options)
            .map_err(|error| Error::Input(error.to_string()))?,
        _ => xeet_core::model::RenderOptions::default(),
    };
    // `post_from_value` is the renderer's own strict parser: a typo comes back
    // with the path it is about (`auther` → `did you mean author`), which the
    // editor underlines.
    let mut post = xeet_core::limits::post_from_value(post_value)
        .map_err(|error| Error::Invalid(vec![(error.what.to_string(), error.message.clone())]))?;
    if post.now.is_none() {
        post.now = ctx.now_iso();
    }
    // The renderer's own validation, so a caller learns about every problem at
    // once (and a resolved post is always renderable).
    if let Err(problems) = xeet_core::limits::validate(&post, &opts, &ctx.opts.limits) {
        return Err(Error::Invalid(
            problems
                .iter()
                .map(|problem| (problem.path.clone(), problem.message.clone()))
                .collect(),
        ));
    }
    let mut resolved = Resolved {
        post,
        links: BTreeMap::new(),
        media: BTreeMap::new(),
        source: Source::default(),
        warnings: Vec::new(),
    };
    let link_urls = select_link_urls(ctx, &resolved, None);
    let trailing_quote = if resolved.post.quote.is_none() {
        trailing_quote_id(&resolved.post.text)
    } else {
        None
    };
    let (link_results, quoted) = join2(crawl_selected_links(ctx, &link_urls), async {
        match trailing_quote.as_deref() {
            Some(id) => Some(fetch_quote_post(ctx, id).await),
            None => None,
        }
    })
    .await;
    apply_link_results(ctx, &mut resolved, link_urls, link_results);
    if let Some(outcome) = quoted {
        outcome.apply(ctx, &mut resolved);
    }
    Ok(resolved)
}

/// X's crawler identifies itself; this is what makes `t.co` redirect
/// (docs/LINK-CARDS.md §"What X's crawler does").
pub const CRAWLER_USER_AGENT: &str = "Twitterbot/1.0";
const API_USER_AGENT: &str = concat!("xeet-resolve/", env!("CARGO_PKG_VERSION"));
const API_MAX_BYTES: usize = 2 * 1024 * 1024;
const API_BATCH_MAX: usize = 100;

/// Returns the trimmed X API v2 bearer token from `Options::api_key`.
///
/// Strips an accidental leading `"Bearer "` prefix and rejects header-injection
/// characters. Plain text and external link crawls never call this.
pub(crate) fn x_api_token<F, L, C, K>(ctx: &Ctx<'_, F, L, C, K>) -> Result<String, Error>
where
    F: Fetch,
    L: Lookup,
    C: Cache,
    K: Clock,
{
    let raw = ctx.opts.api_key.as_deref().unwrap_or("").trim();
    let stripped = if raw.len() >= 7 && raw[..7].eq_ignore_ascii_case("bearer ") {
        raw[7..].trim()
    } else {
        raw
    };
    if stripped.is_empty() {
        return Err(Error::Unresolved {
            code: "missing_api_key",
            message: "an X API bearer token is required to resolve X posts (pass apiKey / --api-key, or set X_API_KEY)".to_string(),
        });
    }
    if stripped
        .bytes()
        .any(|b| b == b'\r' || b == b'\n' || b == b'\0')
    {
        return Err(Error::Input(
            "api_key contains invalid header characters".to_string(),
        ));
    }
    Ok(stripped.to_string())
}

/// Issues a single authenticated GET to `https://api.x.com/...`.
///
/// Never follows redirects and refuses any URL whose host is not `api.x.com`,
/// so the `Authorization: Bearer` header can never be leaked elsewhere.
async fn fetch_x_api<F, L, C, K>(
    ctx: &Ctx<'_, F, L, C, K>,
    url: &str,
    token: &str,
) -> Result<Vec<u8>, Error>
where
    F: Fetch,
    L: Lookup,
    C: Cache,
    K: Clock,
{
    let parsed =
        Url::parse(url).ok_or_else(|| Error::Blocked(format!("{url} is not an http(s) URL")))?;
    if parsed.scheme != "https" || parsed.host != "api.x.com" || parsed.port.is_some() {
        return Err(Error::Blocked(
            "refusing to send X API credentials outside https://api.x.com".to_string(),
        ));
    }
    assert_fetchable(ctx, &parsed).await?;
    let request = Request {
        url: parsed.href(),
        method: Method::Get,
        headers: vec![
            ("authorization".to_string(), format!("Bearer {token}")),
            ("user-agent".to_string(), API_USER_AGENT.to_string()),
            ("accept".to_string(), "application/json".to_string()),
        ],
        redirect: Redirect::Manual,
        max_bytes: API_MAX_BYTES,
        timeout: Duration::from_millis(ctx.opts.timeout_ms),
        allow_private: ctx.allow_private(&parsed),
    };
    let mut response = None;
    let mut last_error = None;
    for attempt in 0..2 {
        match ctx.fetch.fetch(request.clone()).await {
            Ok(resp) => {
                response = Some(resp);
                break;
            }
            Err(FetchError::Timeout) => {
                return Err(Error::Unresolved {
                    code: "timeout",
                    message: "the X API did not answer in time".to_string(),
                });
            }
            Err(FetchError::Blocked(reason)) => return Err(Error::Blocked(reason)),
            Err(FetchError::Transport(reason)) => {
                last_error = Some(Error::Transport(reason));
                if attempt == 1 {
                    break;
                }
            }
        }
    }
    let response = response
        .ok_or_else(|| last_error.unwrap_or_else(|| Error::Transport("fetch failed".into())))?;
    if !(200..300).contains(&response.status) {
        return Err(map_api_http_error(response.status, &response.body));
    }
    if response.truncated {
        return Err(Error::Unresolved {
            code: "invalid_response",
            message: format!("the X API response exceeded {API_MAX_BYTES} bytes"),
        });
    }
    Ok(response.body)
}

fn map_api_http_error(status: u16, body: &[u8]) -> Error {
    let detail = serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("detail")
                .or_else(|| value.get("message"))
                .or_else(|| value.get("title"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
                .or_else(|| {
                    value
                        .get("errors")
                        .and_then(serde_json::Value::as_array)
                        .and_then(|errors| errors.first())
                        .and_then(|e| {
                            e.get("message")
                                .or_else(|| e.get("detail"))
                                .or_else(|| e.get("title"))
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_string)
                        })
                })
        });
    let suffix = detail.map(|d| format!(": {d}")).unwrap_or_default();
    let (code, message) = match status {
        400 => (
            "bad_request",
            format!("X API rejected the request (400){suffix}"),
        ),
        401 => (
            "unauthorized",
            format!("X API rejected the bearer token (401){suffix}"),
        ),
        403 => (
            "forbidden",
            format!("X API denied access to this resource (403){suffix}"),
        ),
        404 => ("not_found", format!("post not found (404){suffix}")),
        429 => (
            "rate_limited",
            format!("X API rate limit exceeded (429){suffix}"),
        ),
        other => ("http_status", format!("X API answered {other}{suffix}")),
    };
    Error::Unresolved { code, message }
}

/// Fetches a single post by ID from `GET https://api.x.com/2/tweets/{id}`.
pub(crate) async fn fetch_tweet<F, L, C, K>(
    ctx: &Ctx<'_, F, L, C, K>,
    id: &str,
    token: &str,
) -> Result<(post::ApiTweet, post::ApiStore), Error>
where
    F: Fetch,
    L: Lookup,
    C: Cache,
    K: Clock,
{
    let url = post::api_tweet_url(id);
    let body = fetch_x_api(ctx, &url, token).await?;
    let parsed: post::ApiResponse =
        serde_json::from_slice(&body).map_err(|error| Error::Unresolved {
            code: "invalid_response",
            message: format!("could not parse X API response for post {id}: {error}"),
        })?;
    let Some(tweet) = parsed.data else {
        let (code, message) = post::api_error_status(&parsed.errors, id);
        return Err(Error::Unresolved { code, message });
    };
    let mut store = post::ApiStore::default();
    store.insert_tweet(tweet.clone());
    if let Some(includes) = parsed.includes {
        store.merge_includes(includes);
    }
    Ok((tweet, store))
}

/// Fetches one or more posts from the official X API v2, using the single
/// endpoint for 1 ID and chunked parallel `GET /2/tweets?ids=…` calls for more.
pub(crate) async fn fetch_tweets_batch<F, L, C, K>(
    ctx: &Ctx<'_, F, L, C, K>,
    ids: &[&str],
    token: &str,
) -> Result<post::ApiBatchResponse, Error>
where
    F: Fetch,
    L: Lookup,
    C: Cache,
    K: Clock,
{
    if ids.is_empty() {
        return Ok(post::ApiBatchResponse::default());
    }
    if ids.len() == 1 {
        let url = post::api_tweet_url(ids[0]);
        let body = fetch_x_api(ctx, &url, token).await?;
        let parsed: post::ApiResponse =
            serde_json::from_slice(&body).map_err(|error| Error::Unresolved {
                code: "invalid_response",
                message: format!("could not parse X API response: {error}"),
            })?;
        return Ok(post::ApiBatchResponse {
            data: parsed.data.into_iter().collect(),
            includes: parsed.includes,
            errors: parsed.errors,
        });
    }
    type BoxedBatch<'a> = Pin<Box<dyn Future<Output = Result<post::ApiBatchResponse, Error>> + 'a>>;
    let fetches: Vec<BoxedBatch<'_>> = ids
        .chunks(API_BATCH_MAX)
        .map(|chunk| {
            let url = post::api_tweets_url(chunk);
            let fut: BoxedBatch<'_> = Box::pin(async move {
                let body = fetch_x_api(ctx, &url, token).await?;
                serde_json::from_slice::<post::ApiBatchResponse>(&body).map_err(|error| {
                    Error::Unresolved {
                        code: "invalid_response",
                        message: format!("could not parse X API batch response: {error}"),
                    }
                })
            });
            fut
        })
        .collect();
    let mut combined = post::ApiBatchResponse::default();
    let mut includes = post::ApiIncludes::default();
    let mut any_includes = false;
    for result in join_all(fetches).await {
        let part = result?;
        combined.data.extend(part.data);
        combined.errors.extend(part.errors);
        if let Some(inc) = part.includes {
            any_includes = true;
            includes.tweets.extend(inc.tweets);
            includes.users.extend(inc.users);
            includes.media.extend(inc.media);
            includes.polls.extend(inc.polls);
        }
    }
    if any_includes {
        combined.includes = Some(includes);
    }
    Ok(combined)
}

fn plan_for_mapped_slot(raw: Slot, root_slot: Slot) -> Option<MediaPlan> {
    match (root_slot, raw) {
        (Slot::Post, Slot::Post) => Some(POST_PLAN),
        (Slot::Post, Slot::Quote) => Some(QUOTE_PLAN),
        (Slot::Post, Slot::QuoteQuote) => Some(NESTED_PLAN),
        (Slot::Quote, Slot::Post) => Some(QUOTE_PLAN),
        (Slot::Quote, Slot::Quote) => Some(NESTED_PLAN),
        _ => None,
    }
}

fn slot_has_affiliate(post: &Post, slot: Slot) -> bool {
    match slot {
        Slot::Post => post.author.affiliate.is_some(),
        Slot::Quote => post
            .quote
            .as_deref()
            .is_some_and(|q| q.author.affiliate.is_some()),
        Slot::QuoteQuote => post
            .quote
            .as_deref()
            .and_then(|q| q.quote.as_deref())
            .is_some_and(|n| n.author.affiliate.is_some()),
    }
}

fn collect_planned_jobs(
    ctx: &Ctx<'_, impl Fetch, impl Lookup, impl Cache, impl Clock>,
    built: &post::BuiltPost,
    root_slot: Slot,
    seen: &mut BTreeSet<(Slot, JobSlot)>,
) -> Vec<(Slot, Vec<Job>)> {
    if !ctx.opts.media {
        return Vec::new();
    }
    let content_width = (ctx.opts.width.clamp(100.0, 600.0) - 32.0).max(1.0);
    let dpr = if ctx.opts.dpr.is_finite() && ctx.opts.dpr > 0.0 {
        ctx.opts.dpr
    } else {
        2.0
    };
    let mut batches = Vec::with_capacity(built.media_slots.len());
    for entry in &built.media_slots {
        let Some(plan) = plan_for_mapped_slot(entry.slot, root_slot) else {
            continue;
        };
        let affiliate = slot_has_affiliate(&built.post, entry.slot);
        let jobs: Vec<Job> = media_jobs(entry, plan, dpr, content_width, affiliate)
            .into_iter()
            .filter(|job| seen.insert((plan.slot, job.slot)))
            .collect();
        if !jobs.is_empty() {
            batches.push((plan.slot, jobs));
        }
    }
    batches
}

struct FollowupOutcome {
    post: Option<Post>,
    batches: Vec<(Slot, Vec<Job>)>,
    results: Vec<(Option<MediaAsset>, String, Vec<String>)>,
    warnings: Vec<String>,
}

/// Fetches missing level-2 quoted tweets, media source tweets, or quoted-tweet
/// polls in one batch and immediately downloads any newly discovered images.
#[allow(clippy::too_many_arguments)]
async fn resolve_followup<F, L, C, K>(
    ctx: &Ctx<'_, F, L, C, K>,
    id: &str,
    token: &str,
    base_store: post::ApiStore,
    missing_ids: &[String],
    now: Option<&str>,
    now_ms: u64,
    budget: usize,
    root_slot: Slot,
    mut seen_jobs: BTreeSet<(Slot, JobSlot)>,
) -> FollowupOutcome
where
    F: Fetch,
    L: Lookup,
    C: Cache,
    K: Clock,
{
    let mut outcome = FollowupOutcome {
        post: None,
        batches: Vec::new(),
        results: Vec::new(),
        warnings: Vec::new(),
    };
    if missing_ids.is_empty() {
        return outcome;
    }
    let refs: Vec<&str> = missing_ids.iter().map(String::as_str).collect();
    let batch = match fetch_tweets_batch(ctx, &refs, token).await {
        Ok(batch) => batch,
        Err(error) => {
            outcome.warnings.push(format!(
                "could not resolve referenced post(s) {}: {}",
                refs.join(", "),
                error.message()
            ));
            return outcome;
        }
    };
    let mut store = base_store;
    for tweet in batch.data {
        store.insert_tweet(tweet);
    }
    if let Some(includes) = batch.includes {
        store.merge_includes(includes);
    }
    if let Some(rebuilt) = post::build_post(&store, id, now, now_ms, budget) {
        let batches = collect_planned_jobs(ctx, &rebuilt, root_slot, &mut seen_jobs);
        let results = fetch_job_batches(ctx, &batches).await;
        outcome.post = Some(rebuilt.post);
        outcome.batches = batches;
        outcome.results = results;
    }
    outcome
}

async fn resolve_post_url<F, L, C, K>(
    ctx: &Ctx<'_, F, L, C, K>,
    input: &str,
    id: &str,
) -> Result<Resolved, Error>
where
    F: Fetch,
    L: Lookup,
    C: Cache,
    K: Clock,
{
    let token = x_api_token(ctx)?;
    let (tweet, store) = fetch_tweet(ctx, id, &token).await?;
    let now = ctx.now_iso();
    let now_ms = ctx.now_ms();
    let budget = ctx.opts.limits.max_quote_depth;
    let built = post::build_post(&store, id, now.as_deref(), now_ms, budget).ok_or_else(|| {
        Error::Unresolved {
            code: "not_found",
            message: format!("post {id} was not returned by the X API"),
        }
    })?;

    let mut post = built.post.clone();
    if built.pinned {
        post.social_context = Some(xeet_core::model::SocialContext::Pinned);
    }
    let mut resolved = Resolved {
        post,
        links: BTreeMap::new(),
        media: BTreeMap::new(),
        source: Source {
            url: Some(input.to_string()),
            id: Some(id.to_string()),
            app_version: None,
            page_html: None,
            pinned: built.pinned,
        },
        warnings: Vec::new(),
    };

    let mut seen_jobs = BTreeSet::new();
    let wave1_batches = collect_planned_jobs(ctx, &built, Slot::Post, &mut seen_jobs);
    let has_quote_ref = budget > 0 && tweet.referenced_tweets.iter().any(|r| r.kind == "quoted");
    // X's precedence rule: media, a quote, or a poll always beats a link card,
    // so skip crawling external pages (and downloading unused card images) when
    // the post already carries one — keeping `display` URLs from the X API.
    let has_attachment = !resolved.post.media.is_empty()
        || resolved.post.quote.is_some()
        || resolved.post.poll.is_some()
        || has_quote_ref;
    let link_urls = select_link_urls(ctx, &resolved, Some(&built.link_info));

    let (wave1_results, followup, link_results) = join3(
        fetch_job_batches(ctx, &wave1_batches),
        resolve_followup(
            ctx,
            id,
            &token,
            store,
            &built.missing_tweet_ids,
            now.as_deref(),
            now_ms,
            budget,
            Slot::Post,
            seen_jobs,
        ),
        async {
            if has_attachment {
                Vec::new()
            } else {
                crawl_selected_links(ctx, &link_urls).await
            }
        },
    )
    .await;

    if let Some(mut updated) = followup.post {
        if built.pinned {
            updated.social_context = Some(xeet_core::model::SocialContext::Pinned);
        }
        resolved.post = updated;
    }
    apply_job_batches(ctx, &mut resolved, &wave1_batches, wave1_results);
    apply_job_batches(ctx, &mut resolved, &followup.batches, followup.results);
    resolved.warnings.extend(followup.warnings);

    if has_attachment {
        populate_skipped_api_links(&mut resolved, link_urls, &built.link_info);
    } else {
        apply_link_results(ctx, &mut resolved, link_urls, link_results);
    }
    Ok(resolved)
}

/// The trailing `x.com`/`twitter.com` status ID of a draft, if any.
fn trailing_quote_id(text: &str) -> Option<String> {
    let parsed = xeet_text::parse(text);
    let chars: Vec<char> = text.chars().collect();
    for entity in parsed.entities.iter().rev() {
        let xeet_text::EntityKind::Url { expanded, .. } = &entity.kind else {
            continue;
        };
        if chars[entity.end.min(chars.len())..]
            .iter()
            .any(|c| !c.is_whitespace())
        {
            break;
        }
        if attach::is_media_url(expanded) {
            return None;
        }
        if let Some(id) = status_id(expanded) {
            return Some(id);
        }
    }
    None
}

struct QuoteOutcome {
    quote: Option<Post>,
    wave1_batches: Vec<(Slot, Vec<Job>)>,
    wave1_results: Vec<(Option<MediaAsset>, String, Vec<String>)>,
    wave2_batches: Vec<(Slot, Vec<Job>)>,
    wave2_results: Vec<(Option<MediaAsset>, String, Vec<String>)>,
    warnings: Vec<String>,
}

impl QuoteOutcome {
    fn apply<F, L, C, K>(self, ctx: &Ctx<'_, F, L, C, K>, resolved: &mut Resolved)
    where
        F: Fetch,
        L: Lookup,
        C: Cache,
        K: Clock,
    {
        if let Some(mut post) = self.quote {
            post.social_context = None;
            resolved.post.quote = Some(Box::new(post));
            apply_job_batches(ctx, resolved, &self.wave1_batches, self.wave1_results);
            apply_job_batches(ctx, resolved, &self.wave2_batches, self.wave2_results);
        }
        resolved.warnings.extend(self.warnings);
    }
}

/// Resolves a draft's trailing quote URL (and its own quote up to
/// `max_quote_depth - 1`) without mutating [`Resolved`], so it can run
/// concurrently with link crawls.
async fn fetch_quote_post<F, L, C, K>(ctx: &Ctx<'_, F, L, C, K>, id: &str) -> QuoteOutcome
where
    F: Fetch,
    L: Lookup,
    C: Cache,
    K: Clock,
{
    let empty_err = |message: String| QuoteOutcome {
        quote: None,
        wave1_batches: Vec::new(),
        wave1_results: Vec::new(),
        wave2_batches: Vec::new(),
        wave2_results: Vec::new(),
        warnings: vec![format!(
            "the quoted post {id} could not be resolved: {message}"
        )],
    };
    let token = match x_api_token(ctx) {
        Ok(token) => token,
        Err(error) => return empty_err(error.message()),
    };
    let (_, store) = match fetch_tweet(ctx, id, &token).await {
        Ok(pair) => pair,
        Err(error) => return empty_err(error.message()),
    };
    let now = ctx.now_iso();
    let now_ms = ctx.now_ms();
    let budget = ctx.opts.limits.max_quote_depth.saturating_sub(1);
    let Some(built) = post::build_post(&store, id, now.as_deref(), now_ms, budget) else {
        return empty_err(format!("post {id} was not returned by the X API"));
    };
    let mut seen_jobs = BTreeSet::new();
    let wave1_batches = collect_planned_jobs(ctx, &built, Slot::Quote, &mut seen_jobs);
    let (wave1_results, followup) = join2(
        fetch_job_batches(ctx, &wave1_batches),
        resolve_followup(
            ctx,
            id,
            &token,
            store,
            &built.missing_tweet_ids,
            now.as_deref(),
            now_ms,
            budget,
            Slot::Quote,
            seen_jobs,
        ),
    )
    .await;
    QuoteOutcome {
        quote: Some(followup.post.unwrap_or(built.post)),
        wave1_batches,
        wave1_results,
        wave2_batches: followup.batches,
        wave2_results: followup.results,
        warnings: followup.warnings,
    }
}

// ---------------------------------------------------------------------------
// Media
// ---------------------------------------------------------------------------

/// Where one fetched image goes.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum JobSlot {
    /// Post media at this index.
    Media(usize),
    /// The post's own author picture.
    Avatar,
    /// The attribution chip of the media at this index ("Post video"/"Post
    /// photo").
    Source(usize),
    /// The affiliation badge.
    Badge,
}

/// One image a slot needs: the variant URL, the payload URL it came from,
/// and the slot it fills.
struct Job {
    slot: JobSlot,
    url: String,
    variant: &'static str,
    role: String,
    /// The payload's own URL, when the variant URL differs: the last resort when
    /// the variant (and the smaller names after it) have no bytes.
    fallback: Option<String>,
}

/// Every image `entry` fills for `plan`, in the order their roles are applied.
fn media_jobs(
    entry: &post::SlotMedia,
    plan: MediaPlan,
    dpr: f32,
    content_width: f32,
    affiliate: bool,
) -> Vec<Job> {
    let items = if plan.only_first && entry.items.len() > 1 {
        &entry.items[..1]
    } else {
        entry.items.as_slice()
    };
    let count = items.len();
    let variant = plan.variant.unwrap_or_else(|| {
        media::variant_for(media::slot_width(count, content_width, plan.layout), dpr)
    });

    let mut jobs: Vec<Job> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let Some(base) = item.base_url.as_deref() else {
            continue;
        };
        let Some(url) = media::variant_url(base, variant) else {
            continue;
        };
        jobs.push(Job {
            slot: JobSlot::Media(index),
            fallback: (url != base).then(|| base.to_string()),
            url,
            variant,
            role: format!("{}media:{index}", plan.prefix),
        });
    }
    if let Some(base) = entry.avatar_url.as_deref() {
        let avatar_variant = media::avatar_variant_for(plan.avatar_css, dpr);
        if let Some(url) = media::avatar_url_for(base, avatar_variant) {
            jobs.push(Job {
                slot: JobSlot::Avatar,
                url,
                variant: avatar_variant,
                role: format!("{}avatar", plan.prefix),
                fallback: None,
            });
        }
    }
    let source_variant = media::avatar_variant_for(media::AVATAR_COMPACT_CSS, dpr);
    for (index, item) in items.iter().enumerate() {
        let Some(avatar) = item.source_avatar_url.as_deref() else {
            continue;
        };
        let Some(href) = media::avatar_url_for(avatar, source_variant) else {
            continue;
        };
        jobs.push(Job {
            slot: JobSlot::Source(index),
            url: href,
            variant: source_variant,
            role: format!("{}media:{index} source avatar", plan.prefix),
            fallback: None,
        });
    }
    if affiliate {
        if let Some(base) = entry.badge_url.as_deref() {
            jobs.push(Job {
                slot: JobSlot::Badge,
                url: base.to_string(),
                variant: "bigger",
                role: format!("{}badge", plan.prefix),
                fallback: None,
            });
        }
    }
    jobs
}

/// Fetches every planned image job in one concurrent wave.
async fn fetch_job_batches<F, L, C, K>(
    ctx: &Ctx<'_, F, L, C, K>,
    batches: &[(Slot, Vec<Job>)],
) -> Vec<(Option<MediaAsset>, String, Vec<String>)>
where
    F: Fetch,
    L: Lookup,
    C: Cache,
    K: Clock,
{
    let fetches: Vec<BoxedFetch<'_>> = batches
        .iter()
        .flat_map(|(_, jobs)| jobs.iter())
        .map(|job| {
            let fut: BoxedFetch<'_> = Box::pin(async move {
                let mut warnings = Vec::new();
                let (asset, url) = match &job.fallback {
                    Some(base) => {
                        fetch_image_fallback(
                            ctx,
                            base,
                            &job.url,
                            job.variant,
                            &job.role,
                            &mut warnings,
                        )
                        .await
                    }
                    None => (
                        fetch_image(ctx, &job.url, job.variant, &job.role, &mut warnings).await,
                        job.url.clone(),
                    ),
                };
                (asset, url, warnings)
            });
            fut
        })
        .collect();
    if fetches.is_empty() {
        return Vec::new();
    }
    join_all(fetches).await
}

/// Applies fetched image results to `resolved` in deterministic slot order.
fn apply_job_batches<F, L, C, K>(
    ctx: &Ctx<'_, F, L, C, K>,
    resolved: &mut Resolved,
    batches: &[(Slot, Vec<Job>)],
    results: Vec<(Option<MediaAsset>, String, Vec<String>)>,
) where
    F: Fetch,
    L: Lookup,
    C: Cache,
    K: Clock,
{
    let mut results = results.into_iter();
    let mut warnings: Vec<String> = Vec::new();
    for (slot, jobs) in batches {
        for (job, (asset, url, job_warnings)) in jobs.iter().zip(results.by_ref()) {
            warnings.extend(job_warnings);
            let Some(asset) = asset else {
                if let JobSlot::Media(_) = job.slot {
                    warnings.push(format!(
                        "{}: no bytes, the renderer draws its placeholder",
                        job.role
                    ));
                }
                continue;
            };
            let target = match slot {
                Slot::Post => &mut resolved.post,
                Slot::Quote => match resolved.post.quote.as_mut() {
                    Some(quote) => quote,
                    None => continue,
                },
                Slot::QuoteQuote => match resolved
                    .post
                    .quote
                    .as_mut()
                    .and_then(|quote| quote.quote.as_mut())
                {
                    Some(nested) => nested,
                    None => continue,
                },
            };
            match job.slot {
                JobSlot::Media(index) => {
                    if let Some(item) = target.media.get_mut(index) {
                        item.data = asset.data.clone();
                    }
                    if ctx.opts.media {
                        resolved.media.insert(job.url.clone(), asset);
                    }
                    continue;
                }
                JobSlot::Avatar => target.author.avatar = asset.data.clone(),
                JobSlot::Source(index) => {
                    if let Some(author) = target
                        .media
                        .get_mut(index)
                        .and_then(|item| item.source_author.as_mut())
                    {
                        author.avatar = asset.data.clone();
                    }
                }
                JobSlot::Badge => {
                    if let Some(affiliate) = target.author.affiliate.as_mut() {
                        affiliate.badge = asset.data.clone();
                    }
                }
            }
            if ctx.opts.media {
                resolved.media.insert(url, asset);
            }
        }
        resolved.warnings.append(&mut warnings);
    }
}

/// One image fetch in flight: the asset (if any), the URL its bytes came from,
/// and the warnings it produced.
type BoxedFetch<'a> = Pin<Box<dyn Future<Output = (Option<MediaAsset>, String, Vec<String>)> + 'a>>;

/// Drives two futures concurrently on the stack without boxing.
async fn join2<F1, F2>(f1: F1, f2: F2) -> (F1::Output, F2::Output)
where
    F1: Future,
    F2: Future,
{
    let mut f1 = pin!(f1);
    let mut f2 = pin!(f2);
    let mut o1 = None;
    let mut o2 = None;
    core::future::poll_fn(|cx| {
        if o1.is_none() {
            if let Poll::Ready(v) = f1.as_mut().poll(cx) {
                o1 = Some(v);
            }
        }
        if o2.is_none() {
            if let Poll::Ready(v) = f2.as_mut().poll(cx) {
                o2 = Some(v);
            }
        }
        if o1.is_some() && o2.is_some() {
            Poll::Ready((o1.take().unwrap(), o2.take().unwrap()))
        } else {
            Poll::Pending
        }
    })
    .await
}

/// Drives three futures concurrently on the stack without boxing.
async fn join3<F1, F2, F3>(f1: F1, f2: F2, f3: F3) -> (F1::Output, F2::Output, F3::Output)
where
    F1: Future,
    F2: Future,
    F3: Future,
{
    let (a, (b, c)) = join2(f1, join2(f2, f3)).await;
    (a, b, c)
}

/// Removes an in-flight key and wakes every waiter if the leader completes or is
/// dropped (cancelled).
struct WakeOnDrop<'a> {
    map: &'a RefCell<BTreeMap<String, Vec<Waker>>>,
    key: Option<String>,
}

impl Drop for WakeOnDrop<'_> {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            let waiters = self.map.borrow_mut().remove(&key).unwrap_or_default();
            for waker in waiters {
                waker.wake();
            }
        }
    }
}

/// Waits until `key` is no longer present in `inflight`.
async fn wait_inflight(inflight: &RefCell<BTreeMap<String, Vec<Waker>>>, key: &str) {
    core::future::poll_fn(|cx| {
        let mut map = inflight.borrow_mut();
        match map.get_mut(key) {
            Some(waiters) => {
                if !waiters.iter().any(|w| w.will_wake(cx.waker())) {
                    waiters.push(cx.waker().clone());
                }
                Poll::Pending
            }
            None => Poll::Ready(()),
        }
    })
    .await;
}

/// Drives every future to completion together and returns their outputs in
/// order. The resolver has no runtime of its own, so this is the whole of its
/// concurrency: one poll per wake-up over the futures still pending. With an
/// async host (Node, browser, or `xeet-resolve-net`'s thread-pool host) every
/// request runs in parallel.
async fn join_all<'a, T>(futures: Vec<Pin<Box<dyn Future<Output = T> + 'a>>>) -> Vec<T> {
    let mut pending: Vec<Option<Pin<Box<dyn Future<Output = T> + 'a>>>> =
        futures.into_iter().map(Some).collect();
    let mut done: Vec<Option<T>> = pending.iter().map(|_| None).collect();
    core::future::poll_fn(move |cx| {
        let mut waiting = false;
        for (slot, out) in pending.iter_mut().zip(done.iter_mut()) {
            if let Some(future) = slot {
                match future.as_mut().poll(cx) {
                    Poll::Ready(value) => {
                        *out = Some(value);
                        *slot = None;
                    }
                    Poll::Pending => waiting = true,
                }
            }
        }
        if waiting {
            Poll::Pending
        } else {
            Poll::Ready(
                done.iter_mut()
                    .map(|v| v.take().expect("every future finished"))
                    .collect(),
            )
        }
    })
    .await
}

async fn fetch_image<F, L, C, K>(
    ctx: &Ctx<'_, F, L, C, K>,
    url: &str,
    variant: &str,
    role: &str,
    warnings: &mut Vec<String>,
) -> Option<MediaAsset>
where
    F: Fetch,
    L: Lookup,
    C: Cache,
    K: Clock,
{
    let outcome = loop {
        if let Some(memo) = ctx.images_memo.borrow().get(url).cloned() {
            break memo;
        }
        if ctx.images_inflight.borrow().contains_key(url) {
            wait_inflight(&ctx.images_inflight, url).await;
            continue;
        }
        ctx.images_inflight
            .borrow_mut()
            .insert(url.to_string(), Vec::new());
        let _guard = WakeOnDrop {
            map: &ctx.images_inflight,
            key: Some(url.to_string()),
        };
        let fetched = load_image_uncached_memo(ctx, url).await;
        ctx.images_memo
            .borrow_mut()
            .insert(url.to_string(), fetched.clone());
        break fetched;
    };
    match outcome {
        MemoImage::Ok {
            data,
            bytes,
            width,
            height,
        } => {
            // X's 144×144 minimum is a *card* rule (docs/LINK-CARDS.md); avatars are
            // 128px at 3x by X's own srcset, so the floor applies only to card images.
            if role == "card" && (width < cards::IMAGE_MIN_SIZE || height < cards::IMAGE_MIN_SIZE) {
                warnings.push(format!(
                    "the card image is {width}×{height}; X needs 144×144, so it is dropped"
                ));
                return None;
            }
            Some(MediaAsset {
                variant: variant.to_string(),
                bytes,
                width,
                height,
                role: role.to_string(),
                data: ctx.opts.media.then_some(data),
            })
        }
        MemoImage::Err(reason) => {
            warnings.push(format!("could not load {role}: {reason}"));
            None
        }
    }
}

async fn load_image_uncached_memo<F, L, C, K>(ctx: &Ctx<'_, F, L, C, K>, url: &str) -> MemoImage
where
    F: Fetch,
    L: Lookup,
    C: Cache,
    K: Clock,
{
    let key = format!("img:{url}");
    if let Some(value) = cache_get(ctx, &key, ctx.opts.cache_ttl_ms).await {
        if let Some(cached) = decode_cached_image(&value) {
            return cached;
        }
    }
    let response = match fetch_bytes(
        ctx,
        url,
        CRAWLER_USER_AGENT,
        ctx.opts.image_bytes,
        "image/*",
    )
    .await
    {
        Ok(response) => response,
        Err(error) => return MemoImage::Err(error.message()),
    };
    if !(200..300).contains(&response.status) {
        return MemoImage::Err(format!("{url} answered {}", response.status));
    }
    let content_type = response
        .header("content-type")
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if image::extension_for(&content_type).is_none() {
        return MemoImage::Err(format!("{url} is {content_type}, not JPG/PNG/WEBP/GIF"));
    }
    if response.truncated || response.body.len() > ctx.opts.image_bytes {
        return MemoImage::Err(format!("{url} is over {} bytes", ctx.opts.image_bytes));
    }
    let Some((width, height)) = image::dimensions(&response.body) else {
        return MemoImage::Err(format!("{url} is not a readable image"));
    };
    let bytes = response.body.len();
    let encoded = b64(&response.body);
    cache_set(
        ctx,
        &key,
        &encode_cached_image(&encoded, &content_type, bytes, width, height),
    )
    .await;
    MemoImage::Ok {
        data: encoded,
        bytes,
        width,
        height,
    }
}

/// The named variants a failed `pbs.twimg.com` fetch is retried at, largest
/// first.
///
/// X's CDN often has `medium`/`small` for a picture whose `large` answers 404
/// or 403, and a smaller picture is worth much more to the cell than the
/// unbounded original (which `docs/MEDIA.md` refuses to draw: a payload's
/// `original_info` can be 8192×5464). Another host has no named variants, so
/// the list is empty.
fn smaller_variants(base: &str, variant: &str) -> Vec<&'static str> {
    let Some(url) = Url::parse(base) else {
        return Vec::new();
    };
    if url.host != "pbs.twimg.com" {
        return Vec::new();
    }
    let Some(index) = media::VARIANTS
        .iter()
        .position(|(name, _)| *name == variant)
    else {
        return Vec::new();
    };
    media::VARIANTS
        .iter()
        .take(index)
        .rev()
        .map(|(name, _)| *name)
        .collect()
}

/// One image fetch, with the CDN's own degradation: the variant X's `srcset`
/// would pick, then the smaller names of the same picture, then the payload's
/// own URL.
///
/// Returns the asset and the URL its bytes came from. `base` and `url` are the
/// same string for a host that has no variants, which is what keeps a card
/// image on someone else's CDN a single request.
pub(crate) async fn fetch_image_fallback<F, L, C, K>(
    ctx: &Ctx<'_, F, L, C, K>,
    base: &str,
    url: &str,
    variant: &str,
    role: &str,
    warnings: &mut Vec<String>,
) -> (Option<MediaAsset>, String)
where
    F: Fetch,
    L: Lookup,
    C: Cache,
    K: Clock,
{
    if let Some(asset) = fetch_image(ctx, url, variant, role, warnings).await {
        return (Some(asset), url.to_string());
    }
    if url != base {
        for smaller in smaller_variants(base, variant) {
            let Some(candidate) = media::variant_url(base, smaller) else {
                continue;
            };
            if candidate == url {
                continue;
            }
            if let Some(asset) = fetch_image(ctx, &candidate, smaller, role, warnings).await {
                return (Some(asset), candidate);
            }
        }
        if let Some(asset) = fetch_image(ctx, base, "original", role, warnings).await {
            return (Some(asset), base.to_string());
        }
    }
    (None, url.to_string())
}

// ---------------------------------------------------------------------------
// Links
// ---------------------------------------------------------------------------

/// How many of a post's URLs are crawled at once. Large enough that any normal
/// post finishes in one wave while bounding socket fan-out when `max_links` is
/// raised.
const LINK_CONCURRENCY: usize = 16;

/// One link crawl in flight: the outcome the apply loop folds in, in order.
type BoxedLink<'a> = Pin<Box<dyn Future<Output = Result<ResolvedLink, Error>> + 'a>>;

struct SelectedLink {
    /// Token as written in `post.text` (key of `post.links`).
    written: String,
    /// Scheme-qualified token (key of `resolved.links`).
    expanded: String,
    /// URL actually crawled: `unwound_url`/`expanded_url` from X API v2 when
    /// available (skipping `t.co` redirects), else `expanded`.
    target: String,
}

fn select_link_urls<F, L, C, K>(
    ctx: &Ctx<'_, F, L, C, K>,
    resolved: &Resolved,
    api_links: Option<&BTreeMap<String, post::ApiLinkInfo>>,
) -> Vec<SelectedLink>
where
    F: Fetch,
    L: Lookup,
    C: Cache,
    K: Clock,
{
    if ctx.opts.max_links == 0 {
        return Vec::new();
    }
    let from_api = resolved.source.id.is_some();
    let mut urls: Vec<SelectedLink> = Vec::new();
    for entity in xeet_text::parse(&resolved.post.text).entities {
        if let xeet_text::EntityKind::Url { expanded, .. } = &entity.kind {
            if from_api && !resolved.post.links.contains_key(&entity.text) {
                continue;
            }
            if attach::is_media_url(expanded) {
                continue;
            }
            let target = api_links
                .and_then(|map| map.get(&entity.text))
                .map(|info| info.target_url.clone())
                .unwrap_or_else(|| expanded.clone());
            if attach::is_media_url(&target) {
                continue;
            }
            if plausible_link(&target) && !urls.iter().any(|item| item.written == entity.text) {
                urls.push(SelectedLink {
                    written: entity.text.clone(),
                    expanded: expanded.clone(),
                    target,
                });
            }
            if urls.len() >= ctx.opts.max_links {
                break;
            }
        }
    }
    urls
}

async fn crawl_selected_links<F, L, C, K>(
    ctx: &Ctx<'_, F, L, C, K>,
    urls: &[SelectedLink],
) -> Vec<Result<ResolvedLink, Error>>
where
    F: Fetch,
    L: Lookup,
    C: Cache,
    K: Clock,
{
    if urls.is_empty() {
        return Vec::new();
    }
    let mut results: Vec<Result<ResolvedLink, Error>> = Vec::with_capacity(urls.len());
    for chunk in urls.chunks(LINK_CONCURRENCY) {
        let fetches: Vec<BoxedLink<'_>> = chunk
            .iter()
            .map(|item| {
                let fut: BoxedLink<'_> = Box::pin(run_link(ctx, &item.target));
                fut
            })
            .collect();
        results.extend(join_all(fetches).await);
    }
    results
}

fn apply_link_results<F, L, C, K>(
    ctx: &Ctx<'_, F, L, C, K>,
    resolved: &mut Resolved,
    urls: Vec<SelectedLink>,
    results: Vec<Result<ResolvedLink, Error>>,
) where
    F: Fetch,
    L: Lookup,
    C: Cache,
    K: Clock,
{
    for (item, result) in urls.into_iter().zip(results) {
        match result {
            Ok(link) => {
                let existing_display = resolved
                    .post
                    .links
                    .get(&item.written)
                    .and_then(|meta| meta.display.clone());
                let mut meta = link.meta.clone();
                if let Some(display) = existing_display {
                    meta.display = Some(display);
                }
                if ctx.opts.media {
                    if let (Some(img_meta), Some(asset)) =
                        (meta.image.as_mut(), link.image.as_ref())
                    {
                        img_meta.data = asset.data.clone();
                    }
                }
                resolved.post.links.insert(item.written, meta);
                resolved.links.insert(item.expanded, link);
            }
            Err(error) => {
                resolved
                    .warnings
                    .push(format!("link {}: {}", item.written, error.message()));
            }
        }
    }
}

/// Records metadata from X API v2's `entities.urls` without crawling when the
/// post already carries media, a quote, or a poll (so no link card can render).
fn populate_skipped_api_links(
    resolved: &mut Resolved,
    urls: Vec<SelectedLink>,
    api_links: &BTreeMap<String, post::ApiLinkInfo>,
) {
    for item in urls {
        let info = api_links.get(&item.written);
        let parsed = Url::parse(&item.target);
        let is_x = parsed.as_ref().is_some_and(|u| cards::is_x_host(&u.host));
        let display = resolved
            .post
            .links
            .get(&item.written)
            .and_then(|m| m.display.clone())
            .or_else(|| info.and_then(|i| i.display_url.clone()))
            .or_else(|| Some(display_url(&item.target)));
        let meta = LinkMeta {
            domain: parsed.as_ref().map(|u| u.host.clone()),
            display,
            ..LinkMeta::default()
        };
        let note = if is_x {
            "the link resolves to an X post; X shows no card for it".to_string()
        } else {
            "skipped card crawl because the post already has a winning attachment".to_string()
        };
        resolved.links.insert(
            item.expanded,
            ResolvedLink {
                meta,
                chain: Vec::new(),
                final_url: item.target,
                tags: BTreeMap::new(),
                image_url: info.and_then(|i| i.image_url.clone()),
                image: None,
                notes: vec![note],
                cached: false,
            },
        );
    }
}

fn plausible_link(text: &str) -> bool {
    let Some(url) = Url::parse(text) else {
        return false;
    };
    if !url.host.contains('.') && url.host != "localhost" {
        return false;
    }
    if url.host == "t.co" && url.path.trim_start_matches('/').len() < 2 {
        return false;
    }
    true
}

async fn run_link<F, L, C, K>(
    ctx: &Ctx<'_, F, L, C, K>,
    written: &str,
) -> Result<ResolvedLink, Error>
where
    F: Fetch,
    L: Lookup,
    C: Cache,
    K: Clock,
{
    let url = Url::parse(written).ok_or_else(|| Error::Unresolved {
        code: "invalid_url",
        message: format!("{written:?} is not an http(s) URL"),
    })?;
    let key = format!("link:{}", url.href());
    if let Some(entry) = cache_get(ctx, &key, ctx.opts.cache_ttl_ms).await {
        if let Ok(cached) = serde_json::from_str::<CachedLink>(&entry) {
            if let Some(error) = cached.error {
                return Err(Error::Unresolved {
                    code: "cached_error",
                    message: error,
                });
            }
            let mut link = cached.into_link(true);
            if ctx.opts.media {
                if let Some(img_url) = link.image_url.clone() {
                    let mut notes = Vec::new();
                    if let Some(asset) =
                        fetch_image(ctx, &img_url, "card", "card", &mut notes).await
                    {
                        if let Some(im) = link.meta.image.as_mut() {
                            if im.width == 0 {
                                im.width = asset.width;
                                im.height = asset.height;
                            }
                        }
                        link.image = Some(asset);
                    }
                }
            }
            return Ok(link);
        }
    }
    let link = crawl(ctx, &url).await?;
    let cached = CachedLink {
        final_url: link.final_url.clone(),
        chain: link.chain.clone(),
        tags: link.tags.clone(),
        meta: link.meta.clone(),
        image_url: link.image_url.clone(),
        notes: link.notes.clone(),
        error: None,
    };
    if let Ok(json) = serde_json::to_string(&cached) {
        cache_set(ctx, &key, &json).await;
    }
    Ok(link)
}

async fn crawl<F, L, C, K>(ctx: &Ctx<'_, F, L, C, K>, url: &Url) -> Result<ResolvedLink, Error>
where
    F: Fetch,
    L: Lookup,
    C: Cache,
    K: Clock,
{
    let mut notes = Vec::new();
    // A link to an X post has no card, and X does not crawl its own pages.
    if cards::is_x_host(&url.host) {
        let meta = LinkMeta {
            domain: Some(url.host.clone()),
            display: Some(display_url(&url.href())),
            ..LinkMeta::default()
        };
        return Ok(ResolvedLink {
            meta,
            chain: Vec::new(),
            final_url: url.href(),
            tags: BTreeMap::new(),
            image_url: None,
            image: None,
            notes: vec!["a link to an X post has no card".to_string()],
            cached: false,
        });
    }
    let mut current = url.clone();
    let mut chain: Vec<Hop> = Vec::new();
    let mut page: Option<String> = None;
    for hop in 0..=ctx.opts.hops {
        let response = fetch_page(ctx, &current, &mut notes).await?;
        chain.push(Hop {
            url: current.href(),
            status: response.status,
        });
        if matches!(response.status, 301 | 302 | 303 | 307 | 308) {
            let Some(location) = response.header("location") else {
                return Err(Error::Unresolved {
                    code: "bad_redirect",
                    message: format!(
                        "{} answered {} with no Location",
                        current.href(),
                        response.status
                    ),
                });
            };
            let Some(next) = current.join(location) else {
                return Err(Error::Unresolved {
                    code: "bad_redirect",
                    message: format!("{} redirects to {location:?}", current.href()),
                });
            };
            if next.href() == current.href() {
                return Err(Error::Unresolved {
                    code: "redirect_loop",
                    message: format!("{} redirects to itself", current.href()),
                });
            }
            current = next;
            if cards::is_x_host(&current.host) {
                let meta = LinkMeta {
                    domain: Some(current.host.clone()),
                    display: Some(display_url(&current.href())),
                    ..LinkMeta::default()
                };
                return Ok(ResolvedLink {
                    meta,
                    final_url: current.href(),
                    chain,
                    tags: BTreeMap::new(),
                    image_url: None,
                    image: None,
                    notes: vec![
                        "the link resolves to an X post; X shows no card for it".to_string()
                    ],
                    cached: false,
                });
            }
            if hop == ctx.opts.hops {
                break;
            }
            continue;
        }
        if response.status == 404 {
            return Err(Error::Unresolved {
                code: "not_found",
                message: format!("{} answered 404", current.href()),
            });
        }
        if matches!(response.status, 401 | 403 | 429) {
            return Err(Error::Unresolved {
                code: "blocked",
                message: format!("{} answered {}", current.href(), response.status),
            });
        }
        if !(200..300).contains(&response.status) {
            return Err(Error::Unresolved {
                code: "http_status",
                message: format!("{} answered {}", current.href(), response.status),
            });
        }
        let content_type = response
            .header("content-type")
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if content_type != "text/html" && content_type != "application/xhtml+xml" {
            return Err(Error::Unresolved {
                code: "not_html",
                message: format!(
                    "{} returned {content_type}, which is not a page",
                    current.href()
                ),
            });
        }
        if response.truncated {
            notes.push(format!(
                "the page is larger than {} bytes; its beginning was parsed",
                ctx.opts.html_bytes
            ));
        }
        let html = response.text();
        if let Some(target) = cards::meta_refresh_target(&html, &current) {
            if target.href() != current.href() && hop < ctx.opts.hops {
                notes.push("followed a <meta http-equiv=refresh> redirect".to_string());
                current = target;
                continue;
            }
        }
        page = Some(html);
        break;
    }
    let Some(html) = page else {
        return Err(Error::Unresolved {
            code: "too_many_redirects",
            message: format!(
                "{} did not settle within {} redirects",
                url.href(),
                ctx.opts.hops
            ),
        });
    };
    let card = cards::decide(&html, &current);
    notes.extend(card.notes.clone());
    let mut image_url = card.image_url.clone();
    let mut image = None;
    let mut width = 0;
    let mut height = 0;
    if card.card.is_some() {
        if let Some(url) = &card.image_url {
            if let Some(asset) = fetch_image(ctx, url, "card", "card", &mut notes).await {
                width = asset.width;
                height = asset.height;
                image = Some(asset);
            } else {
                image_url = None;
            }
        }
    }
    let meta = LinkMeta {
        card: card.card.clone(),
        title: card.title.clone(),
        description: card.description.clone(),
        domain: card.domain.clone(),
        image: if image_url.is_some() {
            Some(xeet_core::model::ImageMeta {
                width,
                height,
                data: None,
            })
        } else {
            None
        },
        display: Some(display_url(&current.href())),
    };
    Ok(ResolvedLink {
        meta,
        final_url: current.href(),
        chain,
        tags: card.tags,
        image_url: image_url.clone(),
        image,
        notes,
        cached: false,
    })
}

async fn fetch_page<F, L, C, K>(
    ctx: &Ctx<'_, F, L, C, K>,
    url: &Url,
    notes: &mut Vec<String>,
) -> Result<Response, Error>
where
    F: Fetch,
    L: Lookup,
    C: Cache,
    K: Clock,
{
    let robots = robots_for(ctx, url).await;
    if !robots.allows(&url.path) {
        return Err(Error::Unresolved {
            code: "robots",
            message: format!(
                "robots.txt for {} disallows {} for Twitterbot",
                url.origin(),
                url.path
            ),
        });
    }
    let _ = notes;
    fetch_bytes(
        ctx,
        &url.href(),
        CRAWLER_USER_AGENT,
        ctx.opts.html_bytes,
        "text/html,application/xhtml+xml;q=0.9,*/*;q=0.1",
    )
    .await
}

async fn robots_for<F, L, C, K>(ctx: &Ctx<'_, F, L, C, K>, url: &Url) -> urlsafety::Robots
where
    F: Fetch,
    L: Lookup,
    C: Cache,
    K: Clock,
{
    let origin = url.origin();
    // robots.txt is per origin and cannot change inside one resolve: a redirect
    // chain or concurrent links on one host coalesce onto a single fetch.
    loop {
        if let Some(robots) = ctx.robots.borrow().get(&origin).cloned() {
            return robots;
        }
        if ctx.robots_inflight.borrow().contains_key(&origin) {
            wait_inflight(&ctx.robots_inflight, &origin).await;
            continue;
        }
        ctx.robots_inflight
            .borrow_mut()
            .insert(origin.clone(), Vec::new());
        let _guard = WakeOnDrop {
            map: &ctx.robots_inflight,
            key: Some(origin.clone()),
        };
        let key = format!("robots:{origin}");
        let robots = if let Some(entry) = cache_get(ctx, &key, ctx.opts.cache_ttl_ms).await {
            urlsafety::Robots::parse(&entry)
        } else {
            let robots_url = format!("{origin}/robots.txt");
            let body = match fetch_bytes(
                ctx,
                &robots_url,
                CRAWLER_USER_AGENT,
                64 * 1024,
                "text/plain,*/*",
            )
            .await
            {
                Ok(response) if (200..300).contains(&response.status) => response.text(),
                Ok(response) if response.status == 401 || response.status == 403 => {
                    // Google's spec: an unauthorised robots.txt means "stay out".
                    "User-agent: *\nDisallow: /\n".to_string()
                }
                // Unreachable robots.txt means allow (Google's rule for 4xx).
                _ => String::new(),
            };
            cache_set(ctx, &key, &body).await;
            urlsafety::Robots::parse(&body)
        };
        ctx.robots.borrow_mut().insert(origin, robots.clone());
        return robots;
    }
}

// ---------------------------------------------------------------------------
// The fetch plumbing shared by pages and images
// ---------------------------------------------------------------------------

async fn fetch_bytes<F, L, C, K>(
    ctx: &Ctx<'_, F, L, C, K>,
    url: &str,
    user_agent: &str,
    max_bytes: usize,
    accept: &str,
) -> Result<Response, Error>
where
    F: Fetch,
    L: Lookup,
    C: Cache,
    K: Clock,
{
    let parsed =
        Url::parse(url).ok_or_else(|| Error::Blocked(format!("{url} is not an http(s) URL")))?;
    assert_fetchable(ctx, &parsed).await?;
    let timeout = Duration::from_millis(ctx.opts.timeout_ms);
    let request = Request {
        url: parsed.href(),
        method: Method::Get,
        headers: vec![
            ("user-agent".to_string(), user_agent.to_string()),
            ("accept".to_string(), accept.to_string()),
            ("accept-language".to_string(), "en-US,en;q=0.9".to_string()),
        ],
        redirect: Redirect::Manual,
        max_bytes,
        timeout,
        allow_private: ctx.allow_private(&parsed),
    };
    // Retry connection-level transport failures once (e.g. a CDN resetting a
    // pooled keep-alive socket). Never retry timeouts or host refusals.
    let mut last_error = None;
    for attempt in 0..2 {
        match ctx.fetch.fetch(request.clone()).await {
            Ok(response) => return Ok(response),
            Err(FetchError::Timeout) => {
                return Err(Error::Unresolved {
                    code: "timeout",
                    message: format!("{} did not answer in time", parsed.href()),
                });
            }
            Err(FetchError::Blocked(reason)) => return Err(Error::Blocked(reason)),
            Err(FetchError::Transport(reason)) => {
                last_error = Some(Error::Transport(reason));
                if attempt == 1 {
                    break;
                }
            }
        }
    }
    Err(last_error.unwrap_or_else(|| Error::Transport("fetch failed".to_string())))
}

async fn assert_fetchable<F, L, C, K>(ctx: &Ctx<'_, F, L, C, K>, url: &Url) -> Result<(), Error>
where
    F: Fetch,
    L: Lookup,
    C: Cache,
    K: Clock,
{
    if ctx.allow_private(url) {
        return Ok(());
    }
    let port = url.effective_port();
    let explicit = url.port.is_some();
    if explicit && port != 80 && port != 443 {
        return Err(Error::Address(format!(
            "{}:{} is not a default port",
            url.host, port
        )));
    }
    if let Some(ip) = url.host_ip() {
        if urlsafety::is_private_address(ip) {
            return Err(Error::Address(format!(
                "{} is a private or reserved address",
                url.host
            )));
        }
        return Ok(());
    }
    if let Some(lookup) = ctx.lookup {
        // Deliberately *not* memoized, unlike robots.txt below: `Lookup`'s
        // contract (fetch.rs) is that a host is re-resolved on every hop, so a
        // rebinding answer cannot survive a redirect. The system resolver
        // already caches, so the repeat costs a warm `getaddrinfo`.
        let addresses = lookup
            .lookup(&url.host)
            .await
            .map_err(|_| Error::Blocked(format!("{} does not resolve", url.host)))?;
        if addresses.is_empty() {
            return Err(Error::Blocked(format!("{} has no addresses", url.host)));
        }
        for address in addresses {
            if urlsafety::is_private_address(address) {
                return Err(Error::Address(format!(
                    "{} resolves to {address}, which is not a public address",
                    url.host
                )));
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Cache helpers, base64 and the display form
// ---------------------------------------------------------------------------

async fn cache_get<F, L, C, K>(ctx: &Ctx<'_, F, L, C, K>, key: &str, ttl_ms: u64) -> Option<String>
where
    F: Fetch,
    L: Lookup,
    C: Cache,
    K: Clock,
{
    let cache = ctx.cache?;
    if ctx.opts.refresh {
        return None;
    }
    let entry = cache.get(key).await?;
    let now = ctx.now_ms();
    if ttl_ms > 0 && now > 0 {
        let age = now.saturating_sub(entry.stored_at_ms);
        if age > ttl_ms {
            return None;
        }
    }
    Some(entry.value)
}

async fn cache_set<F, L, C, K>(ctx: &Ctx<'_, F, L, C, K>, key: &str, value: &str)
where
    F: Fetch,
    L: Lookup,
    C: Cache,
    K: Clock,
{
    let Some(cache) = ctx.cache else {
        return;
    };
    cache
        .set(
            key,
            CacheEntry {
                value: value.to_string(),
                stored_at_ms: ctx.now_ms(),
            },
        )
        .await;
}

/// Formats epoch milliseconds as `YYYY-MM-DDTHH:MM:SS.sssZ` (proleptic Gregorian UTC).
pub fn format_iso_utc(ms: u64) -> String {
    let total_secs = ms / 1000;
    let millis = ms % 1000;
    let days = (total_secs / 86_400) as i64;
    let rem = total_secs % 86_400;
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;

    // Howard Hinnant's `civil_from_days`.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CachedLink {
    final_url: String,
    chain: Vec<Hop>,
    tags: BTreeMap<String, String>,
    meta: LinkMeta,
    image_url: Option<String>,
    notes: Vec<String>,
    #[serde(default)]
    error: Option<String>,
}

impl CachedLink {
    fn into_link(self, cached: bool) -> ResolvedLink {
        ResolvedLink {
            meta: self.meta,
            chain: self.chain,
            final_url: self.final_url,
            tags: self.tags,
            image_url: self.image_url,
            image: None,
            notes: self.notes,
            cached,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CachedImage {
    content_type: String,
    /// Base64, so one cache entry carries the bytes without re-encoding on hit.
    data: String,
    #[serde(default)]
    bytes: usize,
    #[serde(default)]
    width: u32,
    #[serde(default)]
    height: u32,
}

fn encode_cached_image(
    encoded: &str,
    content_type: &str,
    bytes: usize,
    width: u32,
    height: u32,
) -> String {
    serde_json::to_string(&CachedImage {
        content_type: content_type.to_string(),
        data: encoded.to_string(),
        bytes,
        width,
        height,
    })
    .unwrap_or_default()
}

fn decode_cached_image(value: &str) -> Option<MemoImage> {
    let cached: CachedImage = serde_json::from_str(value).ok()?;
    if cached.width > 0 && cached.height > 0 {
        let bytes = if cached.bytes > 0 {
            cached.bytes
        } else {
            let trimmed = cached.data.trim_end_matches('=');
            trimmed.len() * 3 / 4
        };
        return Some(MemoImage::Ok {
            data: cached.data,
            bytes,
            width: cached.width,
            height: cached.height,
        });
    }
    // Legacy cache entry without stored dimensions: decode once.
    let raw = unb64(&cached.data)?;
    let (width, height) = image::dimensions(&raw)?;
    Some(MemoImage::Ok {
        data: cached.data,
        bytes: raw.len(),
        width,
        height,
    })
}

/// X's display form: `xeet-text`'s rule, on the URL that was actually reached.
pub fn display_url(href: &str) -> String {
    xeet_text::display_url(href)
}

/// Standard base64, padded. Writes raw ASCII bytes in 3→4 blocks instead of
/// pushing `char`s one at a time.
pub fn b64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::with_capacity(bytes.len().div_ceil(3) * 4);
    let (chunks, rem) = bytes.as_chunks::<3>();
    for chunk in chunks {
        let n = (u32::from(chunk[0]) << 16) | (u32::from(chunk[1]) << 8) | u32::from(chunk[2]);
        out.extend_from_slice(&[
            TABLE[(n >> 18) as usize & 63],
            TABLE[(n >> 12) as usize & 63],
            TABLE[(n >> 6) as usize & 63],
            TABLE[n as usize & 63],
        ]);
    }
    match rem.len() {
        1 => {
            let n = u32::from(rem[0]) << 16;
            out.extend_from_slice(&[
                TABLE[(n >> 18) as usize & 63],
                TABLE[(n >> 12) as usize & 63],
                b'=',
                b'=',
            ]);
        }
        2 => {
            let n = (u32::from(rem[0]) << 16) | (u32::from(rem[1]) << 8);
            out.extend_from_slice(&[
                TABLE[(n >> 18) as usize & 63],
                TABLE[(n >> 12) as usize & 63],
                TABLE[(n >> 6) as usize & 63],
                b'=',
            ]);
        }
        _ => {}
    }
    String::from_utf8(out).expect("base64 alphabet is ASCII")
}

/// Base64 decode, for the cache and for a test's own bytes.
pub fn unb64(text: &str) -> Option<Vec<u8>> {
    const REVERSE: [i8; 128] = {
        let mut table = [-1i8; 128];
        let mut index = 0;
        while index < 64 {
            let byte = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"[index];
            table[byte as usize] = index as i8;
            index += 1;
        }
        table
    };
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    let mut acc: u32 = 0;
    let mut bits = 0;
    for &byte in bytes {
        if byte == b'=' || byte.is_ascii_whitespace() {
            continue;
        }
        let value = *REVERSE.get(byte as usize)?;
        if value < 0 {
            return None;
        }
        acc = (acc << 6) | value as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests;
