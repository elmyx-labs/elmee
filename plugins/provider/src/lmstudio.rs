//! LM Studio's own model listing.
//!
//! Its OpenAI-compatible `/v1/models` names the models and nothing else. The
//! native one also says what each model is, so embedding models stay out of a
//! picker, and the context a loaded model was given. That number is set in LM
//! Studio, not in the model — the model's own maximum is often five times
//! larger and would overfill what was actually loaded — and it changes
//! whenever someone reloads the model with another.

use serde_json::Value;

use crate::{Model, OrHttp, Result};

/// Everything served from `base_url`'s server, with the window a loaded model
/// runs with. A model not loaded yet has none: LM Studio loads it when the
/// first request names it, with whatever context it is configured for then.
pub(crate) async fn list_models(base_url: &str, api_key: Option<&str>) -> Result<Vec<Model>> {
    let server = base_url.trim_end_matches('/').trim_end_matches("/v1");
    let mut request = crate::http_client().get(format!("{server}/api/v1/models"));
    if let Some(key) = api_key {
        request = request.bearer_auth(key);
    }
    let (response, _) = crate::accepted(request.send().await.or_http()?).await?;
    Ok(models(&serde_json::from_str(&response.text().await.or_http()?)?))
}

fn models(body: &Value) -> Vec<Model> {
    body["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|model| model["type"] != "embedding")
        .filter_map(|model| {
            // Several loaded copies are answered by any of them, so the
            // smallest is the one every request is sure to fit.
            let window = model["loaded_instances"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|instance| instance["config"]["context_length"].as_u64())
                .min();
            Some(Model::new(model["key"].as_str()?, window.map(|tokens| tokens as usize)))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_loaded_model_has_the_window_it_was_loaded_with_and_an_unloaded_one_has_none() {
        let listed = models(&json!({"models": [
            {"type": "llm", "key": "qwen4", "max_context_length": 1_048_576, "loaded_instances": [
                {"id": "qwen4", "config": {"context_length": 200_192}},
                {"id": "qwen4:2", "config": {"context_length": 32_768}}
            ]},
            {"type": "llm", "key": "idle", "max_context_length": 1_048_576, "loaded_instances": []},
            {"type": "embedding", "key": "nomic-embed", "loaded_instances": []}
        ]}));
        let windows: Vec<_> = listed.iter().map(|model| (model.id.as_str(), model.context_window)).collect();
        assert_eq!(windows, [("qwen4", Some(32_768)), ("idle", None)]);
    }
}
