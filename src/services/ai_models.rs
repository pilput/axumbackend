//! OpenRouter model catalogue for `GET /api/ai/models` and for validating the
//! `model` of `POST /api/ai/generate-article`. The list is cached in memory
//! for an hour; a stale list is served when a refresh fails.

use crate::clients::openrouter;
use crate::models::ai::{AiModel, AiModelPricing};
use serde_json::Value;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

/// How long a fetched catalogue is served before it is refreshed.
const CACHE_TTL: Duration = Duration::from_secs(3600);

#[derive(Debug, PartialEq)]
pub enum AiModelError {
    /// The requested model is not in OpenRouter's catalogue.
    UnknownModel,
    /// The catalogue could not be fetched and no earlier copy is cached.
    FetchFailed(String),
}

struct CachedModels {
    fetched_at: Instant,
    models: Arc<Vec<AiModel>>,
}

/// A tokio mutex so concurrent callers wait for one refresh instead of each
/// hitting OpenRouter.
static CACHE: Mutex<Option<CachedModels>> = Mutex::const_new(None);

/// Text-output models from OpenRouter, sorted by name. Fresh for
/// [`CACHE_TTL`]; when a refresh fails the previous list is returned.
pub async fn available_models() -> Result<Arc<Vec<AiModel>>, AiModelError> {
    let mut cache = CACHE.lock().await;
    if let Some(cached) = cache.as_ref()
        && cached.fetched_at.elapsed() < CACHE_TTL
    {
        return Ok(cached.models.clone());
    }

    match openrouter::list_models().await {
        Ok(json) => {
            let models = Arc::new(models_from_openrouter(&json));
            *cache = Some(CachedModels {
                fetched_at: Instant::now(),
                models: models.clone(),
            });
            Ok(models)
        }
        Err(err) => match cache.as_ref() {
            Some(stale) => {
                tracing::warn!("refreshing OpenRouter models failed, serving stale list: {err}");
                Ok(stale.models.clone())
            }
            None => Err(AiModelError::FetchFailed(err)),
        },
    }
}

/// The model to generate with: `None` (the configured default) when the
/// request has no model or names the default, otherwise the requested model
/// once it is confirmed to exist on OpenRouter.
pub async fn resolve_model(
    requested: Option<&str>,
    default_model: &str,
) -> Result<Option<String>, AiModelError> {
    let Some(requested) = requested_model(requested, default_model) else {
        return Ok(None);
    };
    let models = available_models().await?;
    if models.iter().any(|model| model.id == requested) {
        Ok(Some(requested.to_string()))
    } else {
        Err(AiModelError::UnknownModel)
    }
}

/// The trimmed requested model when it needs checking: `None` when absent,
/// blank or equal to the default.
fn requested_model<'a>(requested: Option<&'a str>, default_model: &str) -> Option<&'a str> {
    requested
        .map(str::trim)
        .filter(|model| !model.is_empty() && *model != default_model.trim())
}

/// Maps OpenRouter's `{"data": [...]}` leniently: entries without an `id`
/// are skipped, and models that cannot output text are dropped (a model
/// without modality info is kept).
pub fn models_from_openrouter(json: &Value) -> Vec<AiModel> {
    let mut models: Vec<AiModel> = json
        .get("data")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(model_from_entry).collect())
        .unwrap_or_default();
    models.sort_by_cached_key(|model| (model.name.to_lowercase(), model.id.clone()));
    models
}

fn model_from_entry(entry: &Value) -> Option<AiModel> {
    let id = entry
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())?
        .to_string();

    if let Some(outputs) = entry
        .pointer("/architecture/output_modalities")
        .and_then(Value::as_array)
        && !outputs.iter().any(|m| m.as_str() == Some("text"))
    {
        return None;
    }

    let name = entry
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(&id)
        .to_string();
    let context_length = entry.get("context_length").and_then(Value::as_i64);
    let pricing = AiModelPricing {
        prompt: price(entry, "prompt"),
        completion: price(entry, "completion"),
    };
    let is_free = is_free_model(&id, &pricing);

    Some(AiModel {
        id,
        name,
        context_length,
        pricing,
        is_free,
    })
}

/// A price as OpenRouter's string (numbers are stringified), `"0"` when absent.
fn price(entry: &Value, key: &str) -> String {
    match entry.get("pricing").and_then(|p| p.get(key)) {
        Some(Value::String(value)) if !value.trim().is_empty() => value.trim().to_string(),
        Some(Value::Number(value)) => value.to_string(),
        _ => "0".to_string(),
    }
}

/// Free when the id says so (`openrouter/free`, `…:free`) or both prices are 0.
fn is_free_model(id: &str, pricing: &AiModelPricing) -> bool {
    let zero = |value: &str| value.parse::<f64>().is_ok_and(|v| v == 0.0);
    id.eq_ignore_ascii_case("openrouter/free")
        || id.ends_with(":free")
        || (zero(&pricing.prompt) && zero(&pricing.completion))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn maps_filters_and_sorts_models() {
        let json = json!({ "data": [
            {
                "id": "openai/gpt-4o", "name": "OpenAI: GPT-4o", "context_length": 128000,
                "pricing": { "prompt": "0.0000025", "completion": "0.00001" },
                "architecture": { "output_modalities": ["text"] }
            },
            {
                "id": "meta/llama:free", "name": "",
                "pricing": { "prompt": "0", "completion": "0" }
            },
            {
                "id": "img/maker", "name": "Image maker",
                "architecture": { "output_modalities": ["image"] }
            },
            { "name": "no id" },
            {
                "id": "anthropic/claude", "name": "anthropic: Claude",
                "pricing": { "prompt": 0, "completion": "0.000015" }
            }
        ]});

        let models = models_from_openrouter(&json);
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            ["anthropic/claude", "meta/llama:free", "openai/gpt-4o"]
        );

        let claude = &models[0];
        assert_eq!(claude.pricing.prompt, "0");
        assert!(!claude.is_free);
        assert_eq!(claude.context_length, None);

        let llama = &models[1];
        assert_eq!(llama.name, "meta/llama:free");
        assert!(llama.is_free);
        assert_eq!(llama.pricing.completion, "0");

        let gpt = &models[2];
        assert_eq!(gpt.context_length, Some(128000));
        assert_eq!(gpt.pricing.completion, "0.00001");
        assert!(!gpt.is_free);
    }

    #[test]
    fn missing_prices_count_as_free_and_bad_payload_is_empty() {
        let models = models_from_openrouter(&json!({ "data": [{ "id": "x/y" }] }));
        assert_eq!(models[0].pricing.prompt, "0");
        assert!(models[0].is_free);
        assert!(models_from_openrouter(&json!({ "error": "nope" })).is_empty());
    }

    #[test]
    fn requested_model_skips_blank_and_default() {
        assert_eq!(requested_model(None, "openrouter/free"), None);
        assert_eq!(requested_model(Some("   "), "openrouter/free"), None);
        assert_eq!(
            requested_model(Some(" openrouter/free "), "openrouter/free"),
            None
        );
        assert_eq!(
            requested_model(Some(" openai/gpt-4o "), "openrouter/free"),
            Some("openai/gpt-4o")
        );
    }
}
