//! 淘宝 / 天猫 (Taobao / Tmall): product JSON-LD when the page is public. Most
//! product pages need a login or trip risk control, so the share-sheet title
//! and specification text is the reliable source.

use serde_json::Value;
use url::Url;

use crate::{extraction::structured_data, models::LinkMetadata};

use super::identity::query_value;

pub(super) const TAOBAO_ITEM_PREFIX: &str = "https://item.taobao.com/item.htm?id=";
pub(super) const TMALL_ITEM_PREFIX: &str = "https://detail.tmall.com/item.htm?id=";

pub(super) const MISSING_CONTENT_HINT: &str =
    "请保留 App 分享面板中的商品标题/规格文字；仅凭网页 URL 常会触发淘宝登录或风控。";

/// `item.htm?id=<id>` on every Taobao/Tmall host (also `itemId`, and the
/// older `a.m.taobao.com/i<id>.htm`).
pub(super) fn identity(url: &Url, item_prefix: &str) -> Option<(String, String)> {
    let numeric = |value: &str| !value.is_empty() && value.chars().all(|ch| ch.is_ascii_digit());
    let id = query_value(url, &["id", "itemId", "item_id"])
        .filter(|id| numeric(id))
        .or_else(|| {
            let last = url.path_segments()?.next_back()?;
            let id = last.strip_prefix('i')?.strip_suffix(".htm")?;
            numeric(id).then(|| id.to_string())
        })?;
    Some((id.clone(), format!("{item_prefix}{id}")))
}

/// `m.tb.cn` / `e.tb.cn` short links answer 200 with a page that redirects in
/// JavaScript (`var url = 'https://item.taobao.com/...'`), so the HTTP client
/// never reaches the product URL that carries the item ID.
pub(crate) fn is_script_short_link(raw_url: &str) -> bool {
    Url::parse(raw_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
        .is_some_and(|host| host == "tb.cn" || host.ends_with(".tb.cn"))
}

pub(crate) fn script_redirect_target(html: &str) -> Option<String> {
    let captures = regex::Regex::new(r#"var\s+url\s*=\s*['"](https?://[^'"]+)['"]"#)
        .ok()?
        .captures(html)?;
    let target = captures.get(1)?.as_str().replace("&amp;", "&");
    Url::parse(&target).ok().map(String::from)
}

pub(super) fn enrich_from_html(metadata: &mut LinkMetadata, json_ld: &[Value]) {
    structured_data::enrich_product(metadata, json_ld);
    structured_data::prefer_description_as_original(metadata);
}

#[cfg(test)]
mod tests {
    use url::Url;

    use super::{
        TAOBAO_ITEM_PREFIX, TMALL_ITEM_PREFIX, enrich_from_html, identity, script_redirect_target,
    };
    use crate::{extraction::json_ld_values, models::LinkMetadata};

    #[test]
    fn product_description_becomes_the_body() {
        let html = r#"<script type="application/ld+json">{"@type":"Product","name":"保温杯","description":"316 不锈钢，500ml","offers":{"price":"89"}}</script>"#;
        let mut metadata = LinkMetadata::default();
        enrich_from_html(&mut metadata, &json_ld_values(html));
        assert_eq!(metadata.title, "保温杯");
        assert_eq!(metadata.original_text, "316 不锈钢，500ml");
    }

    #[test]
    fn reads_item_id_from_either_query_key() {
        let url = Url::parse("https://detail.m.tmall.com/item.htm?itemId=42&spm=x").unwrap();
        assert_eq!(
            identity(&url, TMALL_ITEM_PREFIX),
            Some((
                "42".to_string(),
                "https://detail.tmall.com/item.htm?id=42".to_string()
            ))
        );
        let url = Url::parse("https://a.m.taobao.com/i987.htm").unwrap();
        assert_eq!(
            identity(&url, TAOBAO_ITEM_PREFIX)
                .map(|(id, _)| id)
                .as_deref(),
            Some("987")
        );
        let url = Url::parse("https://item.taobao.com/item.htm?id=abc").unwrap();
        assert_eq!(identity(&url, TAOBAO_ITEM_PREFIX), None);
    }

    #[test]
    fn reads_script_redirect_of_short_links() {
        let html = "<script>\n var url = 'https://item.taobao.com/item.htm?ut_sk=1&amp;id=42&sourceType=item';\n</script>";
        assert_eq!(
            script_redirect_target(html).as_deref(),
            Some("https://item.taobao.com/item.htm?ut_sk=1&id=42&sourceType=item")
        );
        assert_eq!(script_redirect_target("var url = '';"), None);
    }
}
