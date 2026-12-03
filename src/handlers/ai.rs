//! `POST /api/ai/generate-article` — streams an AI-written draft article (HTML)
//! for the create/edit-post page. Nothing is stored: the author reviews the
//! draft in the editor and saves it as a normal post.
//! `GET /api/ai/models` — the OpenRouter models the author can pick from.

use super::chat::{sse_data_event, sse_error_event};
use crate::clients::openrouter;
use crate::dto::ai::GenerateArticleRequest;
use crate::http::auth::{AdminUser, require_auth};
use crate::http::error::AppError;
use crate::http::extract::VBind;
use crate::http::rate_limit::{self, RateLimiter};
use crate::http::response::ApiResponse;
use crate::models::ai::{AiModelList, GeneratedArticle};
use crate::services::ai_models::{self, AiModelError};
use crate::services::article_generation;
use crate::state::AppState;
use axum::{
    Json, Router,
    http::StatusCode,
    middleware,
    response::sse::{Event, Sse},
    routing::{get, post},
};
use std::convert::Infallible;
use std::time::Duration;
use tokio_stream::StreamExt;

/// 503 when OpenRouter is not configured. Same body as the Go twins'
/// `response.ServiceUnavailable`.
fn ai_unavailable() -> AppError {
    AppError::Detailed {
        status: StatusCode::SERVICE_UNAVAILABLE,
        message: "AI article generation is not available".to_string(),
        error: Some("Service Unavailable".to_string()),
    }
}

impl From<AiModelError> for AppError {
    fn from(err: AiModelError) -> Self {
        match err {
            AiModelError::UnknownModel => {
                AppError::bad_request("Invalid model", Some("model is not available".to_string()))
            }
            AiModelError::FetchFailed(detail) => {
                tracing::warn!("fetching OpenRouter models failed: {detail}");
                AppError::Detailed {
                    status: StatusCode::BAD_GATEWAY,
                    message: "Failed to fetch AI models".to_string(),
                    error: Some("Bad Gateway".to_string()),
                }
            }
        }
    }
}

/// Text-output OpenRouter models (cached for an hour) plus the configured
/// default. Super admins only, like generation itself.
pub async fn list_models(
    _admin_user: AdminUser,
) -> Result<Json<ApiResponse<AiModelList>>, AppError> {
    if !article_generation::is_available() {
        return Err(ai_unavailable());
    }
    let models = ai_models::available_models().await?;
    Ok(Json(ApiResponse::success_with_message(
        "AI models retrieved successfully",
        AiModelList {
            default_model: article_generation::default_model(),
            models: models.as_ref().clone(),
        },
    )))
}

/// Streams `ai_chunk` events, then `ai_complete` (`{content, model}`) or
/// `error`, then `data: [DONE]` — the chat frame format without an initial
/// event. `503` when OpenRouter is not configured; `400` for a `model` that
/// OpenRouter does not list, `502` when that list cannot be fetched.
pub async fn generate_article(
    // Super admins only for now (rollout): 403 for everyone else, checked
    // against the database.
    _admin_user: AdminUser,
    VBind(req): VBind<GenerateArticleRequest>,
) -> Result<Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>>, AppError> {
    if !article_generation::is_available() {
        return Err(ai_unavailable());
    }

    let default_model = article_generation::default_model();
    // `None` generates with the default; `ai_complete` reports the model used.
    let chosen = ai_models::resolve_model(req.model.as_deref(), &default_model).await?;
    let model = chosen.clone().unwrap_or(default_model);
    let messages = article_generation::build_messages(&req);
    let max_tokens = req.length().max_tokens();

    let stream = async_stream::stream! {
        match openrouter::generate_stream(
            &messages,
            chosen.as_deref(),
            article_generation::ARTICLE_TEMPERATURE,
            Some(max_tokens),
        )
        .await
        {
            Err(err) => {
                yield sse_error_event(openrouter::client_error_message("article generation request failed", &err));
            }
            Ok(events) => {
                tokio::pin!(events);
                let mut content = String::new();
                let mut failed: Option<String> = None;

                while let Some(event) = events.next().await {
                    match event {
                        openrouter::StreamEvent::Chunk(chunk) => {
                            content.push_str(&chunk);
                            yield sse_data_event("ai_chunk", &chunk);
                        }
                        openrouter::StreamEvent::Reasoning(_) | openrouter::StreamEvent::Usage(_) => {}
                        openrouter::StreamEvent::Error(err) => {
                            failed = Some(err);
                            break;
                        }
                    }
                }

                if let Some(err) = failed {
                    yield sse_error_event(openrouter::client_error_message("article generation stream failed", &err));
                } else if content.is_empty() {
                    yield sse_error_event("OpenRouter returned an empty response");
                } else {
                    yield sse_data_event("ai_complete", GeneratedArticle { content, model });
                }
            }
        }

        yield Ok(Event::default().data("[DONE]"));
    };

    Ok(Sse::new(stream))
}

/// Merged outside the request timeout (SSE). 20 generations per user/IP per
/// hour; `require_auth` is the outermost layer so a 401 never consumes the
/// budget.
pub fn routes() -> Router<AppState> {
    let trust_proxy =
        std::panic::catch_unwind(|| crate::config::HttpConfig::get().trust_proxy).unwrap_or(false);
    let limiter =
        RateLimiter::new(20, Duration::from_secs(3600), trust_proxy).shared("ai:generate-article");
    Router::new()
        .route(
            "/api/ai/generate-article",
            post(generate_article)
                .route_layer(middleware::from_fn_with_state(
                    limiter,
                    rate_limit::rate_limit,
                ))
                .route_layer(middleware::from_fn(require_auth)),
        )
        .route(
            "/api/ai/models",
            get(list_models).route_layer(middleware::from_fn(require_auth)),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::response::IntoResponse;

    #[test]
    fn model_errors_map_to_http_statuses() {
        let unknown = AppError::from(AiModelError::UnknownModel).into_response();
        assert_eq!(unknown.status(), StatusCode::BAD_REQUEST);
        let failed = AppError::from(AiModelError::FetchFailed("timeout".into())).into_response();
        assert_eq!(failed.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(
            ai_unavailable().into_response().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
}
