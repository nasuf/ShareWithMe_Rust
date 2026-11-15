//! X (Twitter): post text from the official oEmbed endpoint, media via yt-dlp.

use reqwest::Client;

use crate::{
    extraction::{oembed, video},
    models::LinkMetadata,
};

use super::identity::id_after;

const OEMBED_ENDPOINT: &str = "https://publish.x.com/oembed";

/// `/<user>/status/<id>` and `/i/web/status/<id>`. The numeric ID alone is
/// the identity, so the same post shared by its old and new username, or
/// through a mirror (fxtwitter, vxtwitter), is one item.
pub(super) fn identity(segments: &[&str]) -> Option<(String, String)> {
    let id = id_after(segments, &["status", "statuses"])
        .filter(|id| !id.is_empty() && id.chars().all(|ch| ch.is_ascii_digit()))?;
    let author = segments
        .first()
        .copied()
        .filter(|author| !matches!(*author, "i" | "status" | "statuses"))
        .unwrap_or("i");
    Some((id.clone(), format!("https://x.com/{author}/status/{id}")))
}

pub(super) async fn enrich_remote(
    metadata: &mut LinkMetadata,
    http: &Client,
    allow_video_transcription: bool,
) {
    oembed::enrich(metadata, http, OEMBED_ENDPOINT, None).await;
    video::enrich_with_yt_dlp(metadata, http, allow_video_transcription, false).await;
}
