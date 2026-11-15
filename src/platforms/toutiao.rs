//! 今日头条 (Toutiao): articles use the generic HTML path; the page is often
//! a JavaScript challenge, so the browser render fallback does the real work
//! (see [`super::Platform::needs_browser_render`]).

use super::identity::id_after;

/// Articles: `/article/<id>/`, `/group/<id>/`, `/a<id>/`, `/i<id>/`;
/// 微头条 posts: `/w/<id>/` (also `/w/a<id>/`); videos: `/video/<id>/`.
pub(super) fn identity(segments: &[&str]) -> Option<(String, String)> {
    let numeric = |value: String| value.chars().all(|ch| ch.is_ascii_digit()).then_some(value);
    if let Some(id) = id_after(segments, &["w"]) {
        let id = numeric(id.trim_start_matches('a').to_string())?;
        return Some((
            format!("w:{id}"),
            format!("https://www.toutiao.com/w/{id}/"),
        ));
    }
    if let Some(id) = id_after(segments, &["video"]).and_then(numeric) {
        return Some((id.clone(), format!("https://www.toutiao.com/video/{id}/")));
    }
    let id = id_after(segments, &["article", "group"])
        .and_then(numeric)
        .or_else(|| {
            segments.first().and_then(|first| {
                let rest = first
                    .strip_prefix('a')
                    .or_else(|| first.strip_prefix('i'))?;
                (rest.len() >= 8)
                    .then(|| rest.to_string())
                    .and_then(numeric)
            })
        })?;
    Some((id.clone(), format!("https://www.toutiao.com/article/{id}/")))
}

#[cfg(test)]
mod tests {
    use super::identity;

    #[test]
    fn reads_article_post_and_video_paths() {
        for (segments, id, url) in [
            (
                &["article", "7300"][..],
                "7300",
                "https://www.toutiao.com/article/7300/",
            ),
            (
                &["group", "7300"][..],
                "7300",
                "https://www.toutiao.com/article/7300/",
            ),
            (
                &["a73001234567"][..],
                "73001234567",
                "https://www.toutiao.com/article/73001234567/",
            ),
            (
                &["w", "a1790"][..],
                "w:1790",
                "https://www.toutiao.com/w/1790/",
            ),
            (
                &["video", "7301"][..],
                "7301",
                "https://www.toutiao.com/video/7301/",
            ),
        ] {
            assert_eq!(
                identity(segments),
                Some((id.to_string(), url.to_string())),
                "{segments:?}"
            );
        }
        assert_eq!(identity(&["is", "AbCdEf"]), None);
        assert_eq!(identity(&["about"]), None);
    }
}
