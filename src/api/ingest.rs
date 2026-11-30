//! Saving new links: extract the snapshot, store it, analyse it in the background.

use std::sync::Arc;

use axum::{Json, extract::State};
use chrono::Utc;
use futures_util::future::join_all;

use crate::{
    analysis::{analyze_with_deepseek_or_fallback, build_item, check_deepseek, heuristic_analysis},
    error::ApiError,
    extraction::extract_metadata,
    jobs::{JobReporter, JobStep},
    links::{resolve_request_url, resolve_request_urls},
    models::{AnalyzeLinkRequest, AnalyzerCheckResponse, LinkAnalysis, LinkItem, LinkMetadata},
    state::AppState,
    store::{find_item, save_item},
};

use super::{archive::ensure_archive, media::schedule_media_cache};

pub(super) async fn check_analyzer(
    State(state): State<AppState>,
) -> Result<Json<AnalyzerCheckResponse>, ApiError> {
    Ok(Json(check_deepseek(&state).await))
}

pub(super) async fn analyze_link(
    State(state): State<AppState>,
    Json(request): Json<AnalyzeLinkRequest>,
) -> Result<Json<LinkItem>, ApiError> {
    let source_url = resolve_request_url(&request)?;
    let item = analyze_one_url(&state, &source_url, &request, 0).await?;
    Ok(Json(item))
}

pub(super) async fn analyze_links(
    State(state): State<AppState>,
    Json(request): Json<AnalyzeLinkRequest>,
) -> Result<Json<Vec<LinkItem>>, ApiError> {
    let source_urls = resolve_request_urls(&request)?;
    // Links are independent, so fetch them side by side. One bad link should
    // not lose the others; fail only when nothing could be saved.
    let results = join_all(
        source_urls
            .iter()
            .enumerate()
            .map(|(index, url)| analyze_one_url(&state, url, &request, index)),
    )
    .await;
    let mut items = Vec::new();
    let mut first_error = None;
    for result in results {
        match result {
            Ok(item) => items.push(item),
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    match first_error {
        Some(error) if items.is_empty() => Err(error),
        _ => Ok(Json(items)),
    }
}

async fn analyze_one_url(
    state: &AppState,
    source_url: &str,
    request: &AnalyzeLinkRequest,
    index: usize,
) -> Result<LinkItem, ApiError> {
    let job = JobReporter::new(
        Arc::clone(&state.jobs),
        request.job_id.as_deref(),
        index,
        source_url,
    );
    job.step(JobStep::Fetching, 0.1);
    let result = analyze_and_save(state, source_url, request, &job).await;
    if let Err(error) = &result {
        job.failed(error.message());
    }
    result
}

async fn analyze_and_save(
    state: &AppState,
    source_url: &str,
    request: &AnalyzeLinkRequest,
    job: &JobReporter,
) -> Result<LinkItem, ApiError> {
    let metadata = extract_metadata(&state.http, source_url, request.shared_text.as_deref()).await;
    job.found(&metadata.title, None);

    // LLM analysis dominates the request time (~6-7s vs ~1s for extraction), so
    // when DeepSeek is configured we return a fast local snapshot immediately and
    // run the real analysis in the background, clearing `analysis_pending` when done.
    let defer_ai = state.config.deepseek_api_key.is_some();
    let analysis = if defer_ai {
        heuristic_analysis(&metadata, "AI 分析生成中…")
    } else {
        job.step(JobStep::Analyzing, 0.45);
        analyze_with_deepseek_or_fallback(state, &metadata).await
    };
    let mut item = build_item(metadata.clone(), analysis, request.source_app.clone());
    item.analysis_pending = defer_ai;
    job.step(JobStep::Saving, if defer_ai { 0.35 } else { 0.85 });
    // Use the persisted item: when the final_url already exists the store reuses
    // the existing id, and the background task must target that real id.
    let stored = save_item(&state.store, item)
        .await
        .map_err(ApiError::internal)?;
    job.found(&stored.title, Some(&stored.id));
    if defer_ai {
        spawn_deferred_analysis(state.clone(), stored.id.clone(), metadata, job.clone());
    } else {
        job.done();
        schedule_media_cache(state.clone(), stored.id.clone());
    }
    Ok(stored)
}

// Cache media, then run the LLM analysis, then apply it with a fresh read so the
// two background writes (media cache and AI) do not clobber each other.
fn spawn_deferred_analysis(
    state: AppState,
    item_id: String,
    metadata: LinkMetadata,
    job: JobReporter,
) {
    tokio::spawn(async move {
        job.step(JobStep::Media, 0.5);
        if let Err(error) = super::media::cache_item_media(&state, &item_id).await {
            tracing::warn!(item_id, %error, "cache item media failed");
        }
        job.step(JobStep::Analyzing, 0.7);
        let analysis = analyze_with_deepseek_or_fallback(&state, &metadata).await;
        match find_item(&state.store, &item_id).await {
            Ok(Some(mut item)) => {
                apply_deferred_analysis(&mut item, analysis);
                if let Err(error) = save_item(&state.store, item).await {
                    tracing::warn!(item_id, %error, "save deferred analysis failed");
                }
            }
            Ok(None) => {}
            Err(error) => tracing::warn!(item_id, %error, "reload for deferred analysis failed"),
        }
        // The item is complete and readable now; the archive screenshot can
        // take a minute and is not worth holding the progress UI for.
        job.done();
        ensure_archive(&state, &item_id).await;
    });
}

fn apply_deferred_analysis(item: &mut LinkItem, analysis: LinkAnalysis) {
    item.summary = analysis.summary;
    item.sentiment = analysis.sentiment;
    item.content_type = analysis.content_type;
    item.importance_score = analysis.importance_score;
    item.notes = analysis.notes;
    // Preserve any classification the user edited before analysis finished.
    if item.user_edited_at.is_none() {
        item.category = analysis.category;
        item.keywords = analysis.keywords;
        item.entities = analysis.entities;
    }
    item.analysis_pending = false;
    item.updated_at = Utc::now();
}
