//! Fetches OVHcloud AI Endpoints' public model list (`GET {base_url}/models`, no key needed)
//! and merges it into `providers/ovh/models.json`, then upserts via `builtin_providers::load_from_dir`.
//!
//! OVH's list carries ids, context length, max completion tokens and prices in dollars per token,
//! but no capability flags and no data-retention posture. So, unlike the aggregator syncs, this
//! one **merges**: a model already in `models.json` keeps its curated fields (`supports_*`,
//! `canonical_model`, `reasoning_effort_value`, category, retention flags, its slug's spelling)
//! and only has its prices and limits refreshed; a new model is added as a plain chat model
//! (`category: "text"`) unless its shape says otherwise; a model OVH no longer lists is dropped
//! (and disabled by `load_from_dir`).
//!
//! Category guess for new entries: no context length → `audio`/`image` (speech, diffusion);
//! a context length but no completion tokens → `embedding`; otherwise `text`.

use chrono::Utc;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{builtin_providers::load_from_dir, storage::CatalogStorage};

pub const DEFAULT_BASE_URL: &str = "https://oai.endpoints.kepler.ai.cloud.ovh.net/v1";

/// OVH lists about 35 models. Below this a fetch is treated as truncated and skipped, so a bad
/// response cannot disable the whole catalog.
const MIN_SANE_MODEL_COUNT: usize = 10;

pub struct OvhSyncSummary {
    pub fetched: usize,
    pub brands_added: usize,
    pub models_added: usize,
    pub models_updated: usize,
    pub models_disabled: usize,
    pub skipped_suspicious: bool,
}

#[derive(Deserialize)]
struct ModelsResponse {
    data: Vec<OvhModel>,
}

#[derive(Deserialize)]
struct OvhModel {
    id: String,
    context_length: Option<u32>,
    max_completion_tokens: Option<u32>,
    pricing: Option<OvhPricing>,
}

#[derive(Deserialize)]
struct OvhPricing {
    prompt: Option<String>,
    completion: Option<String>,
}

/// Dollar-per-token string → dollars per million tokens. Unlike the aggregators, `0` is a real
/// price here (free models), so only unparseable or negative values map to `None`.
fn price_per_1m(raw: &Option<String>) -> Option<f64> {
    raw.as_ref()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|p| *p >= 0.0)
        // Round away float noise (0.00000018 * 1e6 = 0.18000000000000002).
        .map(|p| (p * 1_000_000.0 * 1e6).round() / 1e6)
}

fn positive(v: Option<u32>) -> Option<u32> {
    v.filter(|n| *n > 0)
}

fn guess_category(m: &OvhModel) -> &'static str {
    let id = m.id.to_ascii_lowercase();
    if positive(m.context_length).is_none() {
        if id.contains("diffusion") {
            "image"
        } else {
            "audio"
        }
    } else if positive(m.max_completion_tokens).is_none() {
        "embedding"
    } else {
        "text"
    }
}

fn new_entry(m: &OvhModel) -> Value {
    json!({
        "slug": m.id,
        "display_name": m.id,
        "category": guess_category(m),
        "supports_function_calling": false,
        "supports_json_mode": false,
        "rpm_limit": null, "rpd_limit": null, "tpm_limit": null, "tpd_limit": null,
        "trains_on_data": false,
        "retains_data": false,
    })
}

/// The models of `existing` that OVH still lists, refreshed, plus the new ones.
fn merge(existing: &[Value], fetched: &[OvhModel], synced_at: chrono::DateTime<Utc>) -> Vec<Value> {
    let mut out = Vec::with_capacity(fetched.len());
    let mut seen = std::collections::HashSet::new();
    for m in fetched {
        let key = m.id.to_ascii_lowercase();
        if !seen.insert(key.clone()) {
            continue;
        }
        let mut e = existing
            .iter()
            .find(|e| {
                e["slug"]
                    .as_str()
                    .is_some_and(|s| s.to_ascii_lowercase() == key)
            })
            .cloned()
            .unwrap_or_else(|| new_entry(m));
        let pricing = m.pricing.as_ref();
        e["price_input_per_1m"] = json!(pricing.and_then(|p| price_per_1m(&p.prompt)));
        e["price_output_per_1m"] = json!(pricing.and_then(|p| price_per_1m(&p.completion)));
        if let Some(c) = positive(m.context_length) {
            e["max_context_tokens"] = json!(c);
        }
        if let Some(o) = positive(m.max_completion_tokens) {
            e["max_output_tokens"] = json!(o);
        }
        e["price_synced_at"] = json!(synced_at.to_rfc3339());
        out.push(e);
    }
    out
}

fn fetch(base_url: &str) -> Result<Vec<OvhModel>, String> {
    let client = reqwest::blocking::Client::builder()
        .user_agent(crate::SYNC_USER_AGENT)
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| format!("failed to build HTTP client: {e}"))?;
    let resp = client
        .get(format!("{base_url}/models"))
        .send()
        .map_err(|e| format!("ovh fetch failed: {e}"))?
        .error_for_status()
        .map_err(|e| format!("ovh fetch returned error status: {e}"))?;
    let parsed: ModelsResponse = resp
        .json()
        .map_err(|e| format!("failed to parse ovh response: {e}"))?;
    Ok(parsed.data)
}

/// Fetches OVH's list, merges it into `{providers_dir}/ovh/models.json` and upserts it.
pub fn sync(
    storage: &dyn CatalogStorage,
    providers_dir: &str,
    base_url: &str,
) -> Result<OvhSyncSummary, String> {
    let fetched = fetch(base_url)?;
    if fetched.len() < MIN_SANE_MODEL_COUNT {
        tracing::warn!(
            fetched = fetched.len(),
            min = MIN_SANE_MODEL_COUNT,
            "ovh sync: suspiciously few models returned, skipping upsert"
        );
        return Ok(OvhSyncSummary {
            fetched: fetched.len(),
            brands_added: 0,
            models_added: 0,
            models_updated: 0,
            models_disabled: 0,
            skipped_suspicious: true,
        });
    }

    let models_path = std::path::Path::new(providers_dir)
        .join("ovh")
        .join("models.json");
    let existing: Vec<Value> = std::fs::read_to_string(&models_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let entries = merge(&existing, &fetched, Utc::now());
    let body = serde_json::to_string_pretty(&entries)
        .map_err(|e| format!("failed to serialize models.json: {e}"))?;
    std::fs::write(&models_path, body)
        .map_err(|e| format!("failed to write {}: {e}", models_path.display()))?;

    let summary = load_from_dir(storage, providers_dir, true, true).map_err(|e| e.to_string())?;
    Ok(OvhSyncSummary {
        fetched: fetched.len(),
        brands_added: summary.brands_added,
        models_added: summary.models_added,
        models_updated: summary.models_updated,
        models_disabled: summary.models_disabled,
        skipped_suspicious: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(v: Value) -> OvhModel {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn keeps_curated_fields_and_refreshes_prices() {
        let existing = vec![
            json!({"slug": "gpt-oss-20b", "category": "text", "canonical_model": "openai/gpt-oss-20b",
            "reasoning_effort_value": "low", "price_input_per_1m": 9.0, "price_output_per_1m": 9.0}),
        ];
        let fetched = vec![model(
            json!({"id": "GPT-OSS-20B", "context_length": 131072, "max_completion_tokens": 65536,
            "pricing": {"prompt": "0.00000005", "completion": "0.00000018"}}),
        )];
        let out = merge(&existing, &fetched, Utc::now());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["slug"], "gpt-oss-20b");
        assert_eq!(out[0]["canonical_model"], "openai/gpt-oss-20b");
        assert_eq!(out[0]["reasoning_effort_value"], "low");
        assert_eq!(out[0]["price_input_per_1m"].as_f64().unwrap(), 0.05);
        assert_eq!(out[0]["price_output_per_1m"].as_f64().unwrap(), 0.18);
        assert_eq!(out[0]["max_output_tokens"], 65536);
    }

    #[test]
    fn new_models_get_a_category_from_their_shape_and_vanished_ones_go() {
        let existing = vec![json!({"slug": "retired-model", "category": "text"})];
        let fetched = vec![
            model(
                json!({"id": "laguna-xs-2.1", "context_length": 131072, "max_completion_tokens": 65536, "pricing": {"prompt": "0.00000006", "completion": "0.00000012"}}),
            ),
            model(
                json!({"id": "bge-m3", "context_length": 8192, "max_completion_tokens": 0, "pricing": {"prompt": "0.00000001", "completion": "0"}}),
            ),
            model(
                json!({"id": "whisper-large-v3", "context_length": 0, "max_completion_tokens": 0, "pricing": {"prompt": "0", "completion": "0"}}),
            ),
            model(
                json!({"id": "Olala-v1.0-translate", "context_length": 8192, "max_completion_tokens": 8192, "pricing": {"prompt": "0", "completion": "0"}}),
            ),
        ];
        let out = merge(&existing, &fetched, Utc::now());
        let cat = |s: &str| out.iter().find(|e| e["slug"] == s).unwrap()["category"].clone();
        assert_eq!(cat("laguna-xs-2.1"), "text");
        assert_eq!(cat("bge-m3"), "embedding");
        assert_eq!(cat("whisper-large-v3"), "audio");
        assert_eq!(
            out.iter()
                .find(|e| e["slug"] == "Olala-v1.0-translate")
                .unwrap()["price_input_per_1m"]
                .as_f64(),
            Some(0.0)
        );
        assert!(out.iter().all(|e| e["slug"] != "retired-model"));
    }
}

#[cfg(test)]
mod live_tests {
    /// Real network call, run by hand: `cargo test -p proviz-elekto-core -- --ignored ovh_live`.
    #[test]
    #[ignore]
    fn ovh_live_models_endpoint_answers() {
        let models = super::fetch(super::DEFAULT_BASE_URL).expect("fetch");
        assert!(
            models.len() >= super::MIN_SANE_MODEL_COUNT,
            "got {} models",
            models.len()
        );
    }
}
