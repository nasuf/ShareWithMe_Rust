//! 哔哩哔哩 (Bilibili): the public view API, its subtitle tracks, then yt-dlp.

use chrono::{TimeZone, Utc};
use reqwest::Client;
use serde_json::Value;
use url::Url;

use crate::{
    extraction::{
        PlatformMetadata, json_ld_values, json_values_after_markers, platform_metadata_from_values,
        video::{self, apply_transcript, format_duration, normalize_https},
    },
    models::LinkMetadata,
    text::{clean_original_text, clean_text},
};

use super::identity::{id_after, query_value};

const REFERER: &str = "https://www.bilibili.com/";
/// Subtitle languages in order of preference.
const SUBTITLE_LANGUAGES: &[&str] = &["zh-Hans", "zh-CN", "zh-Hant", "zh-TW", "en"];

/// Videos (`/video/BV…`, `/video/av123`), with the part number kept for
/// multi-part videos; 番剧 episodes (`/bangumi/play/ep…`, `ss…`); and
/// 动态/opus posts (`t.bilibili.com/<id>`, `/opus/<id>`).
pub(super) fn identity(url: &Url, segments: &[&str]) -> Option<(String, String)> {
    let numeric = |value: &str| !value.is_empty() && value.chars().all(|ch| ch.is_ascii_digit());
    if let Some(id) = segments.iter().find_map(|value| video_id(value)) {
        let part = query_value(url, &["p"]).filter(|part| numeric(part) && part != "1");
        return Some(match part {
            Some(part) => (
                format!("{id}:p{part}"),
                format!("https://www.bilibili.com/video/{id}/?p={part}"),
            ),
            None => (id.clone(), format!("https://www.bilibili.com/video/{id}/")),
        });
    }
    if let Some(id) = id_after(segments, &["play"])
        .filter(|id| id.starts_with("ep") || id.starts_with("ss"))
        .filter(|id| numeric(&id[2..]))
    {
        return Some((
            id.clone(),
            format!("https://www.bilibili.com/bangumi/play/{id}"),
        ));
    }
    let host = url.host_str().unwrap_or_default();
    let dynamic = id_after(segments, &["opus", "dynamic"]).or_else(|| {
        (host == "t.bilibili.com")
            .then(|| segments.first().map(|value| (*value).to_string()))
            .flatten()
    });
    dynamic.filter(|id| numeric(id)).map(|id| {
        (
            format!("opus:{id}"),
            format!("https://www.bilibili.com/opus/{id}"),
        )
    })
}

/// `BV1…` (case-sensitive, 12 characters) or `av<digits>`.
fn video_id(segment: &str) -> Option<String> {
    let is_bvid = segment.starts_with("BV")
        && segment.len() == 12
        && segment.chars().all(|ch| ch.is_ascii_alphanumeric());
    let is_aid = segment
        .strip_prefix("av")
        .is_some_and(|digits| !digits.is_empty() && digits.chars().all(|ch| ch.is_ascii_digit()));
    (is_bvid || is_aid).then(|| segment.to_string())
}

pub(super) fn embedded_state(html: &str) -> Option<PlatformMetadata> {
    let mut candidates =
        json_values_after_markers(html, &["window.__INITIAL_STATE__=", "window.__playinfo__="]);
    candidates.extend(json_ld_values(html));
    platform_metadata_from_values(
        candidates,
        &["title", "name"],
        &["desc", "description"],
        &["owner", "author", "name"],
        &["pic", "cover", "thumbnailUrl", "image"],
    )
}

pub(super) async fn enrich_remote(
    metadata: &mut LinkMetadata,
    http: &Client,
    allow_video_transcription: bool,
) {
    enrich_from_view_api(metadata, http).await;
    video::enrich_with_yt_dlp(metadata, http, allow_video_transcription, true).await;
}

async fn enrich_from_view_api(metadata: &mut LinkMetadata, http: &Client) {
    let Some(video) = [&metadata.final_url, &metadata.source_url]
        .into_iter()
        .find_map(|url| video_query(url))
    else {
        return;
    };
    let api_url = format!("https://api.bilibili.com/x/web-interface/view?{video}");
    let Some(value) = get_json(http, &api_url).await else {
        return;
    };
    if !merge_view(metadata, &value) {
        return;
    }
    metadata.extraction.method = "platform-api".to_string();
    if let Some(cid) = value
        .get("data")
        .and_then(|data| data.get("cid"))
        .and_then(Value::as_u64)
        && let Some(bvid) = value
            .get("data")
            .and_then(|data| string(data, "bvid"))
            .map(str::to_string)
        && let Some(transcript) = subtitle_transcript(http, &bvid, cid).await
    {
        apply_transcript(metadata, transcript, "平台字幕");
    }
}

async fn subtitle_transcript(http: &Client, bvid: &str, cid: u64) -> Option<String> {
    let player_url = format!("https://api.bilibili.com/x/player/v2?bvid={bvid}&cid={cid}");
    let player = get_json(http, &player_url).await?;
    let subtitle = get_json(http, &subtitle_url(&player)?).await?;
    subtitle_text(&subtitle)
}

async fn get_json(http: &Client, url: &str) -> Option<Value> {
    http.get(url)
        .header("referer", REFERER)
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .json::<Value>()
        .await
        .ok()
}

fn subtitle_url(player: &Value) -> Option<String> {
    let tracks = player
        .get("data")?
        .get("subtitle")?
        .get("subtitles")?
        .as_array()?;
    let track = SUBTITLE_LANGUAGES
        .iter()
        .find_map(|language| {
            tracks.iter().find(|track| {
                track
                    .get("lan")
                    .and_then(Value::as_str)
                    .is_some_and(|value| value == *language)
            })
        })
        .or_else(|| tracks.first())?;
    track
        .get("subtitle_url")
        .and_then(Value::as_str)
        .map(normalize_https)
}

/// Subtitle lines joined, consecutive duplicates dropped; `None` when too short
/// to be a real transcript.
fn subtitle_text(subtitle: &Value) -> Option<String> {
    let mut lines = Vec::new();
    for text in subtitle
        .get("body")?
        .as_array()?
        .iter()
        .filter_map(|line| line.get("content").and_then(Value::as_str))
    {
        let text = clean_original_text(text);
        if !text.is_empty() && lines.last() != Some(&text) {
            lines.push(text);
        }
    }
    let transcript = clean_original_text(&lines.join("\n"));
    (transcript.chars().count() >= 40).then_some(transcript)
}

fn merge_view(metadata: &mut LinkMetadata, value: &Value) -> bool {
    let Some(data) = value
        .get("data")
        .filter(|_| value.get("code").and_then(Value::as_i64) == Some(0))
    else {
        return false;
    };

    if let Some(title) = string(data, "title") {
        metadata.title = clean_text(title);
    }
    if let Some(description) = string(data, "desc") {
        let description = clean_original_text(description);
        metadata.description = clean_text(&description);
        metadata.set_body(description);
    }
    if let Some(owner) = data.get("owner").and_then(|owner| string(owner, "name")) {
        metadata.author = Some(clean_text(owner));
    }
    if let Some(image) = string(data, "pic") {
        let image = normalize_https(image);
        metadata.add_image(&image);
        metadata.image_url = Some(image);
    }
    if let Some(timestamp) = data.get("pubdate").and_then(Value::as_i64) {
        metadata.published_at = Utc.timestamp_opt(timestamp, 0).single();
    }
    if let Some(duration) = data.get("duration").and_then(Value::as_f64) {
        metadata.set_fact("duration", "时长", format_duration(duration));
    }
    if let Some(stat) = data.get("stat") {
        for (key, label) in [
            ("view", "播放量"),
            ("danmaku", "弹幕"),
            ("like", "点赞"),
            ("favorite", "收藏"),
        ] {
            if let Some(value) = stat.get(key).and_then(Value::as_u64) {
                metadata.set_fact(key, label, value.to_string());
            }
        }
    }
    true
}

/// The view API query for a video URL: `bvid=BV…` or `aid=<digits>`.
fn video_query(raw_url: &str) -> Option<String> {
    let url = Url::parse(raw_url).ok()?;
    let id = url.path_segments()?.find_map(video_id)?;
    Some(match id.strip_prefix("av") {
        Some(aid) => format!("aid={aid}"),
        None => format!("bvid={id}"),
    })
}

fn string<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{embedded_state, identity, merge_view, subtitle_text, subtitle_url, video_query};
    use crate::models::LinkMetadata;

    #[test]
    fn parses_public_view_api_payload() {
        let mut metadata = LinkMetadata::default();
        assert!(merge_view(
            &mut metadata,
            &json!({
                "code": 0,
                "data": {
                    "title": "视频标题",
                    "desc": "视频简介",
                    "pic": "http://i0.hdslb.com/cover.jpg",
                    "pubdate": 1_700_000_000,
                    "duration": 65,
                    "owner": {"name": "UP 主"},
                    "stat": {"view": 120, "like": 12}
                }
            })
        ));
        assert_eq!(metadata.title, "视频标题");
        assert_eq!(metadata.author.as_deref(), Some("UP 主"));
        assert_eq!(
            metadata.image_url.as_deref(),
            Some("https://i0.hdslb.com/cover.jpg")
        );
        assert!(metadata.published_at.is_some());
        assert!(!merge_view(&mut metadata, &json!({"code": -404})));
        assert_eq!(
            video_query("https://www.bilibili.com/video/BV1epwvzGEKf/").as_deref(),
            Some("bvid=BV1epwvzGEKf")
        );
        assert_eq!(
            video_query("https://www.bilibili.com/video/av170001").as_deref(),
            Some("aid=170001")
        );
        assert_eq!(video_query("https://www.bilibili.com/video/BVshort"), None);
    }

    #[test]
    fn identifies_parts_episodes_and_dynamics() {
        use crate::platforms::identity::path_segments;
        for (raw, id, canonical) in [
            (
                "https://www.bilibili.com/video/BV1epwvzGEKf?p=3",
                "BV1epwvzGEKf:p3",
                "https://www.bilibili.com/video/BV1epwvzGEKf/?p=3",
            ),
            (
                "https://www.bilibili.com/video/BV1epwvzGEKf?p=1",
                "BV1epwvzGEKf",
                "https://www.bilibili.com/video/BV1epwvzGEKf/",
            ),
            (
                "https://www.bilibili.com/video/av170001/",
                "av170001",
                "https://www.bilibili.com/video/av170001/",
            ),
            (
                "https://www.bilibili.com/bangumi/play/ep12345",
                "ep12345",
                "https://www.bilibili.com/bangumi/play/ep12345",
            ),
            (
                "https://t.bilibili.com/9876543210",
                "opus:9876543210",
                "https://www.bilibili.com/opus/9876543210",
            ),
            (
                "https://m.bilibili.com/opus/9876543210",
                "opus:9876543210",
                "https://www.bilibili.com/opus/9876543210",
            ),
        ] {
            let url = url::Url::parse(raw).unwrap();
            assert_eq!(
                identity(&url, &path_segments(&url)),
                Some((id.to_string(), canonical.to_string())),
                "{raw}"
            );
        }
        // Words that merely start with "av"/"BV" are not video IDs.
        let url = url::Url::parse("https://space.bilibili.com/123/avatar").unwrap();
        assert_eq!(identity(&url, &path_segments(&url)), None);
    }

    #[test]
    fn prefers_chinese_subtitles_and_drops_repeated_lines() {
        let player = json!({
            "data": {"subtitle": {"subtitles": [
                {"lan": "en", "subtitle_url": "//example.com/en.json"},
                {"lan": "zh-CN", "subtitle_url": "//example.com/zh.json"}
            ]}}
        });
        assert_eq!(
            subtitle_url(&player).as_deref(),
            Some("https://example.com/zh.json")
        );
        let body = json!({"body": [
            {"content": "第一句字幕内容"},
            {"content": "第一句字幕内容"},
            {"content": "第三句字幕内容，长度足够用于正文分析。"},
            {"content": "第四句继续补充视频里的关键信息和上下文。"}
        ]});
        let text = subtitle_text(&body).expect("transcript");
        assert_eq!(text.matches("第一句字幕内容").count(), 1);
        assert!(subtitle_text(&json!({"body": [{"content": "太短"}]})).is_none());
    }

    #[test]
    fn parses_initial_state() {
        let html = r#"<script>window.__INITIAL_STATE__={"videoData":{"title":"B站视频","desc":"视频简介","owner":{"name":"UP主"},"pic":"https://i0.hdslb.com/a.jpg"}};</script>"#;
        let metadata = embedded_state(html).expect("state");
        assert_eq!(metadata.title.as_deref(), Some("B站视频"));
        assert_eq!(
            metadata.image_url.as_deref(),
            Some("https://i0.hdslb.com/a.jpg")
        );
    }
}
