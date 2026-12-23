// "Post video" / "Post photo" and direct twimg URLs in a draft.
//
// X's composer has two ways to give a draft media without uploading it:
//
//   - a status URL that names one of the post's media items — `/status/<id>/video/2`,
//     `/status/<id>/photo/1` (`quote-media-toggle-jMLU_r6g`,
//     `post-media-menu-item-jECN8x_w`). That is **"Post video"/"Post photo"**: the
//     item is attached to *this* post and credited to the post it came from. It is
//     **not** a quote, which is what a plain status URL becomes.
//   - a direct `video.twimg.com` / `pbs.twimg.com` URL pasted into the text: the
//     file itself is the attachment.
//
// Both are only attached to a draft that has no media of its own yet, and both
// end up as `post.media` with `Media::source_author` set when the original author
// is not the post's own.

use xeet_core::model::{Media, MediaKind};

use super::*;

/// A URL in a draft that X turns into post media rather than into a card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Attachment {
    /// `/status/<id>/video/N` or `/status/<id>/photo/N`: media `index` of post `id`.
    StatusMedia { id: String, index: usize },
    /// `video.twimg.com/…`: a video file, with the size taken from its path.
    VideoFile { width: u32, height: u32 },
    /// `pbs.twimg.com/amplify_video_thumb/…` or `ext_tw_video_thumb/…`.
    VideoThumb,
    /// `pbs.twimg.com/tweet_video_thumb/…`.
    GifThumb,
    /// `pbs.twimg.com/media/…`.
    Photo,
}

/// Classifies a URL as a media attachment, or `None` when X would treat it as a
/// link (a card, a quote, anything else).
pub(crate) fn attachment_of(href: &str) -> Option<Attachment> {
    // A status URL only attaches media when it names an item; without the
    // suffix it is a quote.
    if let Some(reference) = post::status_ref(href) {
        return reference.media.map(|(_, index)| Attachment::StatusMedia {
            id: reference.id,
            index,
        });
    }
    let url = Url::parse(href)?;
    let path = url.path.as_str();
    match url.host.as_str() {
        "video.twimg.com" => {
            if !(path.ends_with(".mp4") || path.ends_with(".m3u8")) {
                return None;
            }
            let (width, height) = video_size(path).unwrap_or((1280, 720));
            Some(Attachment::VideoFile { width, height })
        }
        "pbs.twimg.com" => {
            if path.starts_with("/amplify_video_thumb/") || path.starts_with("/ext_tw_video_thumb/")
            {
                Some(Attachment::VideoThumb)
            } else if path.starts_with("/tweet_video_thumb/") {
                Some(Attachment::GifThumb)
            } else if path.starts_with("/media/") {
                Some(Attachment::Photo)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// `…/vid/avc1/864x1080/clip.mp4` → `(864, 1080)`.
///
/// X encodes the size in the path, so a video URL needs no request at all: the
/// stream is never fetched (`Attachment::VideoFile` has no bytes), only its size
/// is read here.
pub(crate) fn video_size(path: &str) -> Option<(u32, u32)> {
    let mut previous: Option<&str> = None;
    for segment in path.split('/') {
        if previous.is_some_and(|codec| matches!(codec, "avc1" | "vp9" | "hevc" | "h264")) {
            if let Some(size) = parse_size(segment) {
                return Some(size);
            }
        }
        previous = Some(segment);
    }
    // Any `WxH` segment, for the m3u8 master playlists and unusual paths.
    path.split('/').find_map(parse_size)
}

fn parse_size(segment: &str) -> Option<(u32, u32)> {
    let (width, height) = segment.split_once('x')?;
    if width.is_empty() || height.is_empty() {
        return None;
    }
    if !width.chars().all(|c| c.is_ascii_digit()) || !height.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let (width, height) = (width.parse::<u32>().ok()?, height.parse::<u32>().ok()?);
    if width == 0 || height == 0 {
        return None;
    }
    Some((width, height))
}

/// `https://video.twimg.com/…` and everything else X would not card.
pub(crate) fn is_media_url(href: &str) -> bool {
    attachment_of(href).is_some()
}

/// The image that goes with a `video.twimg.com` URL, when the draft also has one:
/// a `*_video_thumb` or `/media/` URL next to it is that video's poster, not a
/// second attachment.
pub(crate) fn poster_for_video(urls: &[(String, String)], video_index: usize) -> Option<usize> {
    for (index, (_, expanded)) in urls.iter().enumerate() {
        if index == video_index {
            continue;
        }
        match attachment_of(expanded) {
            Some(Attachment::VideoThumb) | Some(Attachment::Photo) => return Some(index),
            _ => {}
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Attaching
// ---------------------------------------------------------------------------

/// One item on its way to `post.media`.
pub(crate) struct Planned {
    /// The URL as written in the draft (the key of its `post.links` entry).
    written: String,
    /// What will be fetched for the bytes, if anything.
    media_href: Option<String>,
    /// The poster for a `video.twimg.com` item, when the draft supplies one.
    poster_href: Option<String>,
    kind: MediaKind,
    size: Option<(u32, u32)>,
    /// The original author, and the avatar URL to inline for it.
    source_author: Option<(xeet_core::model::Author, Option<String>)>,
    note: &'static str,
}

/// `/status/<id>/video/<N>` or direct `twimg` URLs parsed from draft text,
/// before any network call runs.
pub(crate) enum TextAttach {
    /// No media URL in the text.
    None,
    /// `/status/<id>/video|photo/<N>`: fetch that post via the X API and take
    /// media item `index`.
    StatusMedia {
        written: String,
        id: String,
        index: usize,
    },
    /// Direct `video.twimg.com` / `pbs.twimg.com` URLs.
    Direct(Vec<Planned>),
}

/// Inspects `text` without touching the network so the caller can decide
/// whether to resolve media attachments or a trailing quote in parallel with
/// link crawls.
pub(crate) fn plan_from_text(text: &str, max_media: usize) -> TextAttach {
    let urls = text_urls(text);
    if urls.is_empty() {
        return TextAttach::None;
    }
    let status = urls
        .iter()
        .find_map(|(written, expanded)| match attachment_of(expanded) {
            Some(Attachment::StatusMedia { id, index }) => Some((written.clone(), id, index)),
            _ => None,
        });
    if let Some((written, id, index)) = status {
        return TextAttach::StatusMedia { written, id, index };
    }
    let mut planned: Vec<Planned> = Vec::new();
    let mut used: std::collections::BTreeSet<usize> = std::collections::BTreeSet::new();
    for (index, (written, expanded)) in urls.iter().enumerate() {
        if used.contains(&index) || planned.len() >= max_media {
            continue;
        }
        let Some(attachment) = attachment_of(expanded) else {
            continue;
        };
        match attachment {
            Attachment::StatusMedia { .. } => {}
            Attachment::VideoFile { width, height } => {
                let poster = poster_for_video(&urls, index).map(|poster| {
                    used.insert(poster);
                    urls[poster].1.clone()
                });
                planned.push(Planned {
                    written: written.clone(),
                    media_href: None,
                    poster_href: poster,
                    kind: MediaKind::Video,
                    size: Some((width, height)),
                    source_author: None,
                    note: "direct X video URL attached as post media",
                });
            }
            Attachment::VideoThumb | Attachment::GifThumb | Attachment::Photo => {
                planned.push(Planned {
                    written: written.clone(),
                    media_href: Some(expanded.clone()),
                    poster_href: None,
                    kind: if attachment == Attachment::GifThumb {
                        MediaKind::Gif
                    } else if attachment == Attachment::VideoThumb {
                        MediaKind::Video
                    } else {
                        MediaKind::Image
                    },
                    size: None,
                    source_author: None,
                    note: "direct X media URL attached as post media",
                });
            }
        }
    }
    if planned.is_empty() {
        TextAttach::None
    } else {
        TextAttach::Direct(planned)
    }
}

/// Output of resolving a [`TextAttach`], ready to be merged into [`Resolved`].
#[derive(Default)]
pub(crate) struct AttachedOutcome {
    pub media: Vec<Media>,
    pub assets: BTreeMap<String, MediaAsset>,
    pub post_links: BTreeMap<String, xeet_core::model::LinkMeta>,
    pub resolved_links: BTreeMap<String, ResolvedLink>,
    pub warnings: Vec<String>,
}

impl AttachedOutcome {
    pub(crate) fn apply(self, resolved: &mut Resolved) {
        resolved.post.media.extend(self.media);
        resolved.media.extend(self.assets);
        resolved.post.links.extend(self.post_links);
        resolved.links.extend(self.resolved_links);
        resolved.warnings.extend(self.warnings);
    }
}

/// Resolves a planned [`TextAttach`] independently of [`Resolved`] so it can
/// execute concurrently with `crawl_links`.
pub(crate) async fn resolve_plan<F, L, C, K>(
    ctx: &Ctx<'_, F, L, C, K>,
    plan: TextAttach,
    own_handle: &str,
) -> AttachedOutcome
where
    F: Fetch,
    L: Lookup,
    C: Cache,
    K: Clock,
{
    match plan {
        TextAttach::None => AttachedOutcome::default(),
        TextAttach::StatusMedia { written, id, index } => {
            resolve_status_media(ctx, &written, &id, index, own_handle).await
        }
        TextAttach::Direct(planned) => {
            let (content_width, dpr) = slot_scale(&ctx.opts);
            let mut outcome = AttachedOutcome::default();
            let mut items: Vec<AttachItem> = Vec::with_capacity(planned.len());
            for item_plan in planned {
                let (width, height) = item_plan.size.unwrap_or((0, 0));
                let entry = Media {
                    kind: item_plan.kind,
                    width,
                    height,
                    ..Media::default()
                };
                push_item(
                    &mut outcome,
                    item_plan,
                    entry,
                    None,
                    None,
                    content_width,
                    dpr,
                    &mut items,
                );
            }
            attach_items(ctx, &mut outcome, items).await;
            outcome
        }
    }
}

/// The draft's URL entities, as `(written, with a scheme)`.
fn text_urls(text: &str) -> Vec<(String, String)> {
    xeet_text::parse(text)
        .entities
        .into_iter()
        .filter_map(|entity| match entity.kind {
            xeet_text::EntityKind::Url { expanded, .. } => Some((entity.text, expanded)),
            _ => None,
        })
        .collect()
}

/// `/status/<id>/video/<N>`: the media item, credited to the post it came from.
async fn resolve_status_media<F, L, C, K>(
    ctx: &Ctx<'_, F, L, C, K>,
    written: &str,
    id: &str,
    index: usize,
    own_handle: &str,
) -> AttachedOutcome
where
    F: Fetch,
    L: Lookup,
    C: Cache,
    K: Clock,
{
    let mut outcome = AttachedOutcome::default();
    let token = match x_api_token(ctx) {
        Ok(token) => token,
        Err(error) => {
            outcome.warnings.push(format!(
                "the post behind {written} could not be resolved: {}",
                error.message()
            ));
            return outcome;
        }
    };
    let mut store = match fetch_tweet(ctx, id, &token).await {
        Ok((_, store)) => store,
        Err(error) => {
            outcome.warnings.push(format!(
                "the post behind {written} could not be resolved: {}",
                error.message()
            ));
            return outcome;
        }
    };
    // If `media_source_tweet_id` points at a source tweet whose author was not
    // in the initial expansion, fetch it so the original author is credited.
    let now = ctx.now_iso();
    if let Some(built) = post::build_post(&store, id, now.as_deref(), ctx.now_ms(), 0) {
        if !built.missing_tweet_ids.is_empty() {
            let refs: Vec<&str> = built.missing_tweet_ids.iter().map(String::as_str).collect();
            if let Ok(extra) = fetch_tweets_batch(ctx, &refs, &token).await {
                for tweet in extra.data {
                    store.insert_tweet(tweet);
                }
                if let Some(includes) = extra.includes {
                    store.merge_includes(includes);
                }
            }
        }
    }
    let Some(post::ApiMediaAttach {
        mut media,
        base_url,
        source_avatar_url,
    }) = post::media_item_from_api(&store, id, index, own_handle)
    else {
        outcome.warnings.push(format!(
            "{written}: that post has no media at position {}",
            index + 1
        ));
        return outcome;
    };
    let plan = Planned {
        written: written.to_string(),
        media_href: base_url,
        poster_href: None,
        kind: media.kind,
        size: Some((media.width, media.height)),
        source_author: media
            .source_author
            .clone()
            .map(|author| (author, source_avatar_url)),
        note: "post media attached from its post",
    };
    let durations = (media.duration, media.alt.take());
    let (content_width, dpr) = slot_scale(&ctx.opts);
    let mut items = Vec::with_capacity(1);
    push_item(
        &mut outcome,
        plan,
        media,
        durations.0,
        durations.1,
        content_width,
        dpr,
        &mut items,
    );
    attach_items(ctx, &mut outcome, items).await;
    outcome
}

/// The slot geometry the caller asked for: `(content width, dpr)`.
fn slot_scale(opts: &Options) -> (f32, f32) {
    let dpr = if opts.dpr.is_finite() && opts.dpr > 0.0 {
        opts.dpr
    } else {
        2.0
    };
    let content_width = (opts.width.clamp(100.0, 600.0) - 32.0).max(1.0);
    (content_width, dpr)
}

/// One item on its way into `post.media`, with the fetches its slot needs.
struct AttachItem {
    slot: usize,
    plan: Planned,
    /// The payload's own duration and alt text, for the post that supplied the
    /// media (`None` for a direct `twimg` URL).
    duration: Option<f32>,
    alt: Option<String>,
    jobs: Vec<AttachJob>,
}

/// One image fetch for an item: the item's bytes, or its source author's avatar.
struct AttachJob {
    url: String,
    variant: &'static str,
    role: String,
    /// The source author's picture, not the item's own bytes.
    avatar: bool,
    /// The URL the variant came from, when the CDN names a different one: that
    /// is what the fallback chain ends at.
    base: Option<String>,
}

/// Pushes one item into `post.media` and plans the fetches its slot needs.
///
/// The item is pushed first because the grid's slot width — and so the variant —
/// depends on how many items the post draws, exactly as the one-at-a-time loop
/// computed it after each push.
#[allow(clippy::too_many_arguments)]
fn push_item(
    outcome: &mut AttachedOutcome,
    plan: Planned,
    entry: Media,
    duration: Option<f32>,
    alt: Option<String>,
    content_width: f32,
    dpr: f32,
    items: &mut Vec<AttachItem>,
) {
    let slot = outcome.media.len();
    outcome.media.push(entry);
    let count = outcome.media.len().max(1);
    let variant = media::variant_for(media::slot_width(count, content_width, Layout::Grid), dpr);
    let mut jobs = Vec::new();
    // The poster, else the item's own URL. A URL the CDN cannot name stops here,
    // as it did before the media fetch (and then draws no avatar either).
    let mut named = true;
    if let Some(href) = plan.poster_href.as_ref().or(plan.media_href.as_ref()) {
        match media::variant_url(href, variant) {
            Some(url) => jobs.push(AttachJob {
                base: (url != *href).then(|| href.clone()),
                url,
                variant,
                role: format!("media:{slot}"),
                avatar: false,
            }),
            None => named = false,
        }
    }
    // The original author's picture, at X's 16 px attribution-chip size.
    if named {
        if let Some((_, Some(avatar))) = plan.source_author.as_ref() {
            let avatar_variant = media::avatar_variant_for(media::AVATAR_COMPACT_CSS, dpr);
            if let Some(href) = media::avatar_url_for(avatar, avatar_variant) {
                jobs.push(AttachJob {
                    base: None,
                    url: href,
                    variant: avatar_variant,
                    role: format!("media:{slot} source avatar"),
                    avatar: true,
                });
            }
        }
    }
    items.push(AttachItem {
        slot,
        plan,
        duration,
        alt,
        jobs,
    });
}

/// Fetches every item's bytes in one wave, then fills the items in the draft's
/// order.
///
/// The items are independent, so their variant fetches (and attribution
/// avatars) go out together; applying the results in order keeps the roles, the
/// `source.media` keys and the warnings identical to the one-at-a-time path.
async fn attach_items<F, L, C, K>(
    ctx: &Ctx<'_, F, L, C, K>,
    outcome: &mut AttachedOutcome,
    items: Vec<AttachItem>,
) where
    F: Fetch,
    L: Lookup,
    C: Cache,
    K: Clock,
{
    let fetches: Vec<BoxedFetch<'_>> = items
        .iter()
        .flat_map(|item| item.jobs.iter())
        .map(|job| {
            let fut: BoxedFetch<'_> = Box::pin(async move {
                let mut warnings = Vec::new();
                let (asset, used) = match &job.base {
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
                (asset, used, warnings)
            });
            fut
        })
        .collect();
    let results = join_all(fetches).await;
    let mut results = results.into_iter();

    let mut warnings: Vec<String> = Vec::new();
    for item in &items {
        for (job, (asset, _used, job_warnings)) in item.jobs.iter().zip(results.by_ref()) {
            warnings.extend(job_warnings);
            let Some(asset) = asset else {
                continue;
            };
            if let Some(entry) = outcome.media.get_mut(item.slot) {
                if job.avatar {
                    if let Some(author) = entry.source_author.as_mut() {
                        author.avatar = asset.data.clone();
                    }
                } else {
                    entry.data = asset.data.clone();
                    // A thumbnail's own pixels are the only size we have for it.
                    if entry.width == 0 || entry.height == 0 {
                        entry.width = asset.width;
                        entry.height = asset.height;
                    }
                    if let Some(duration) = item.duration {
                        entry.duration = Some(duration);
                    }
                    if let Some(alt) = &item.alt {
                        entry.alt = Some(alt.clone());
                    }
                }
            }
            if ctx.opts.media {
                // Keyed by the variant URL, as before, even when the bytes came
                // from the original.
                outcome.assets.insert(job.url.clone(), asset);
            }
        }
        outcome.warnings.append(&mut warnings);
        note_link(outcome, &item.plan);
    }
}

/// `post.links[url]` with no card: the URL is an attachment, not a link.
fn note_link(outcome: &mut AttachedOutcome, plan: &Planned) {
    let display = display_url(&plan.written);
    let meta = xeet_core::model::LinkMeta {
        display: Some(display),
        ..Default::default()
    };
    outcome
        .post_links
        .insert(plan.written.clone(), meta.clone());
    outcome.resolved_links.insert(
        plan.written.clone(),
        ResolvedLink {
            meta,
            chain: Vec::new(),
            final_url: plan.written.clone(),
            tags: Default::default(),
            image_url: None,
            image: None,
            notes: vec![plan.note.to_string()],
            cached: false,
        },
    );
}
