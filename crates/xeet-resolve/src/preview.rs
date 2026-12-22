//! X's public link preview when the logged-out page disables server rendering.

use std::collections::BTreeMap;

use crate::attach::{attachment_of, Attachment};
use crate::post::{status_handle, status_id};
use serde_json::{json, Value};
use xeet_core::frame::time::Instant;

pub(crate) fn warning(id: &str) -> String {
    format!("post {id}: X only returned a link preview; counts, attachments and badges may be incomplete")
}

/// The router's `headMetadata.description` has the full text without the
/// attachment's t.co link. `og:description` cuts long posts and substitutes
/// the author's name for an empty caption.
pub(crate) fn payload(html: &str, id: &str) -> Option<Value> {
    let (_, script) = html.split_once("$_TSR.router=")?;
    let (router, _) = script.split_once("</script>")?;
    let meta = fields(router.split_once("metadata:")?.1)?;
    if string(&meta, "status")? != "available" {
        return None;
    }
    let head = fields(meta.get("headMetadata")?)?;
    let url = string(&head, "canonicalUrl")?;
    if status_id(&url)? != id {
        return None;
    }
    let text = string(&head, "description")?;
    let media = head.get("image").and_then(|image| {
        let image = fields(image)?;
        if image.get("isContent") != Some(&"!0") {
            return None; // A text post's preview image is the avatar.
        }
        let url = string(&image, "url")?;
        let kind = match attachment_of(&url)? {
            Attachment::Photo => "photo",
            Attachment::VideoThumb => "video",
            Attachment::GifThumb => "animated_gif",
            _ => return None,
        };
        let width = image.get("width")?.parse::<std::num::NonZeroU32>().ok()?;
        let height = image.get("height")?.parse::<std::num::NonZeroU32>().ok()?;
        Some(json!({
            "type": kind, "media_url_https": url, "original_info": { "width": width, "height": height }
        }))
    });
    if text.trim().is_empty() && media.is_none() {
        return None;
    }
    let created = string(&head, "publishedTime")
        .filter(|s| s.is_ascii())
        .and_then(|s| Instant::parse(&s));
    // Keep the existing post conversion, image sizing and fetch policy.
    Some(json!({
        "details": { "full_text": text, "created_at_ms": created.map(|t| t.ms) },
        "core": { "user_results": { "result": {
            "core": { "name": string(&meta, "authorName")?, "screen_name": status_handle(&url)? },
            "avatar": { "image_url": string(&meta, "authorAvatarUrl") }
        } } },
        "counts": { "reply_count": head.get("replyCount").and_then(|n| n.parse::<u64>().ok()) },
        "media_entities2": media.as_slice()
    }))
}

fn string(fields: &BTreeMap<&str, &str>, key: &str) -> Option<String> {
    let raw = fields.get(key)?;
    if !raw.contains(r"\x3C") {
        return serde_json::from_str(raw).ok();
    }
    // The router escapes `<` as `\x3C`. Protect literal backslashes with
    // JSON's equivalent escape first so an author's `\\x3C` stays literal.
    let json = raw.replace(r"\\", r"\u005C").replace(r"\x3C", "<");
    serde_json::from_str(&json).ok()
}

/// Read just the top-level fields of a `$R[n]={key:value,...}` assignment.
/// The router script isn't JSON. Skip nested objects, arrays and quoted text
/// so a bio or caption containing `,authorName:...` can't supply a field.
fn fields(assignment: &str) -> Option<BTreeMap<&str, &str>> {
    let (index, body) = assignment.strip_prefix("$R[")?.split_once("]={")?;
    index.parse::<usize>().ok()?;
    let mut fields = BTreeMap::new();
    let mut bytes = body.bytes().enumerate();
    let mut depth = 0usize;
    let mut start = 0;
    while let Some((i, byte)) = bytes.next() {
        match byte {
            b'"' => loop {
                match bytes.next()?.1 {
                    b'\\' => {
                        bytes.next()?;
                    }
                    b'"' => break,
                    _ => {}
                }
            },
            b',' | b'}' if depth == 0 => {
                let (key, value) = body[start..i].split_once(':')?;
                fields.insert(key.trim(), value.trim());
                if byte == b'}' {
                    return Some(fields);
                }
                start = i + 1;
            }
            b'{' | b'[' => depth += 1,
            b'}' | b']' => depth = depth.checked_sub(1)?,
            _ => {}
        }
    }
    None
}
