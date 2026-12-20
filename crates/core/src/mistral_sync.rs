//! Keeps `providers/mistral/models.json` up to date with Mistral's own model list
//! (`GET {base_url}/models`, authenticated with `MISTRAL_API_KEY`), then upserts the provider.
//!
//! Mistral's list carries ids, aliases, context length and capability flags, but **no prices**.
//! Prices come from Requesty's public catalog, whose `mistral/<id>` entries mirror Mistral's list
//! prices (checked 2026-12-20 on `mistral-large-4`, `mistral-5-flash`, `mistral-5-nano`). A model
//! is added only once a price is found, so nothing is ever called unbilled; an unpriced new model
//! is simply picked up by a later run.
//!
//! What the sync changes:
//! - **new chat/embedding models** are added (one entry per alias group, never a `-latest` alias);
//! - **existing entries** keep every curated field; their context length is refreshed, and a
//!   text/code/embedding entry with no price at all gets Requesty's;
//! - **nothing is removed**: Mistral leaves out models it still serves (`open-mistral-nemo`,
//!   `devstral-2512` answered on 2026-12-20 while missing from the list), so retirement stays a
//!   hand edit.

use chrono::Utc;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};

use crate::{builtin_providers, env_expand::provider_env, storage::CatalogStorage};

pub const DEFAULT_BASE_URL: &str = "https://api.mistral.ai/v1";
pub const PRICE_SOURCE_URL: &str = crate::requesty_sync::DEFAULT_BASE_URL;

/// Mistral lists about 65 ids (aliases included). Below this a fetch is treated as truncated.
const MIN_SANE_MODEL_COUNT: usize = 20;

pub struct MistralSyncSummary {
    pub fetched: usize,
    pub models_added: usize,
    pub models_updated: usize,
    /// New models skipped this run because no price was found yet.
    pub awaiting_price: Vec<String>,
    pub skipped_suspicious: bool,
}

#[derive(Deserialize)]
struct ModelsResponse {
    data: Vec<MistralModel>,
}

#[derive(Deserialize, Clone)]
struct MistralModel {
    id: String,
    name: Option<String>,
    #[serde(default)]
    capabilities: Capabilities,
    max_context_length: Option<u32>,
    #[serde(default)]
    aliases: Vec<String>,
    deprecation: Option<String>,
    #[serde(default)]
    reasoning_efforts: Option<Vec<String>>,
}

#[derive(Deserialize, Default, Clone)]
struct Capabilities {
    #[serde(default)]
    completion_chat: bool,
    #[serde(default)]
    function_calling: bool,
    #[serde(default)]
    embedding: bool,
}

/// Per-million prices for one model, from the price source.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Price {
    input: f64,
    output: Option<f64>,
    cached_input: Option<f64>,
}

#[derive(Deserialize)]
struct RequestyResponse {
    data: Vec<RequestyModel>,
}

#[derive(Deserialize)]
struct RequestyModel {
    id: String,
    input_price: Option<f64>,
    output_price: Option<f64>,
    cached_price: Option<f64>,
}

/// Dollars per token → dollars per million, float noise rounded away.
fn per_1m(p: f64) -> f64 {
    (p * 1_000_000.0 * 1e6).round() / 1e6
}

/// `mistral/<id>` prices of Requesty's catalog, keyed by lowercase Mistral id.
fn requesty_prices(models: Vec<RequestyModel>) -> HashMap<String, Price> {
    models
        .into_iter()
        .filter_map(|m| {
            let id = m.id.strip_prefix("mistral/")?.to_ascii_lowercase();
            // Requesty's `-latest` entries are stale and marked up (10 %, no cache discount).
            if id.ends_with("-latest") {
                return None;
            }
            let input = m.input_price.filter(|p| *p > 0.0).map(per_1m)?;
            Some((
                id,
                Price {
                    input,
                    output: m.output_price.filter(|p| *p >= 0.0).map(per_1m),
                    cached_input: m.cached_price.filter(|p| *p > 0.0).map(per_1m),
                },
            ))
        })
        .collect()
}

/// Mistral lists every alias as its own entry; join entries that name each other.
fn alias_groups(models: &[MistralModel]) -> Vec<(BTreeSet<String>, MistralModel)> {
    let mut groups: Vec<(BTreeSet<String>, MistralModel)> = Vec::new();
    for m in models {
        let names: BTreeSet<String> = std::iter::once(&m.id)
            .chain(&m.aliases)
            .map(|s| s.to_ascii_lowercase())
            .collect();
        let (mut joined, rest): (Vec<_>, Vec<_>) = groups
            .into_iter()
            .partition(|(g, _)| !g.is_disjoint(&names));
        groups = rest;
        let mut merged = names;
        let representative = joined.first().map(|(_, r)| r.clone()).unwrap_or(m.clone());
        for (g, _) in joined.drain(..) {
            merged.extend(g);
        }
        groups.push((merged, representative));
    }
    groups
}

/// The slug a new group is added under: Mistral's own `name` when it is one of the group's ids,
/// else the shortest dated/versioned id. `-latest` aliases move, so they are never a slug.
fn slug_for(names: &BTreeSet<String>, m: &MistralModel) -> Option<String> {
    let stable = |s: &String| !s.ends_with("-latest");
    m.name
        .as_ref()
        .map(|n| n.to_ascii_lowercase())
        .filter(|n| names.contains(n) && stable(n))
        .or_else(|| {
            names
                .iter()
                .filter(|s| stable(s))
                .min_by_key(|s| (s.len(), (*s).clone()))
                .cloned()
        })
}

fn price_of(names: &BTreeSet<String>, prices: &HashMap<String, Price>) -> Option<Price> {
    names.iter().find_map(|n| prices.get(n).copied())
}

fn set_price(e: &mut Value, p: Price, synced_at: chrono::DateTime<Utc>) {
    e["price_input_per_1m"] = json!(p.input);
    e["price_output_per_1m"] = json!(p.output);
    if let Some(c) = p.cached_input {
        e["price_cached_input_per_1m"] = json!(c);
    }
    e["price_synced_at"] = json!(synced_at.to_rfc3339());
}

/// `mistral-5-flash` → `Mistral 5 Flash`.
fn display_name(slug: &str) -> String {
    slug.split('-')
        .map(|w| {
            let mut c = w.chars();
            c.next()
                .map(|f| f.to_uppercase().chain(c).collect())
                .unwrap_or_default()
        })
        .collect::<Vec<String>>()
        .join(" ")
}

fn new_entry(slug: &str, m: &MistralModel, p: Price, synced_at: chrono::DateTime<Utc>) -> Value {
    let chat = m.capabilities.completion_chat;
    // The lowest effort Mistral accepts for this model; `none` turns reasoning off where offered.
    let effort = m.reasoning_efforts.as_ref().and_then(|efforts| {
        ["none", "low"]
            .into_iter()
            .find(|e| efforts.iter().any(|x| x == e))
    });
    let mut e = json!({
        "slug": slug,
        "display_name": display_name(slug),
        "category": if chat { "text" } else { "embedding" },
        "supports_function_calling": chat && m.capabilities.function_calling,
        "supports_json_mode": chat,
        "batch_price_multiplier": 0.5,
        "trains_on_data": false,
        "retains_data": true,
        "notes": "Added by the Mistral sync; price from Requesty's mirror of Mistral's list price.",
    });
    if let Some(effort) = effort {
        e["reasoning_effort_value"] = json!(effort);
    }
    if let Some(c) = m.max_context_length.filter(|c| *c > 0) {
        e["max_context_tokens"] = json!(c);
    }
    set_price(&mut e, p, synced_at);
    e
}

/// Merges Mistral's list into the curated entries. Returns the new file and the run's counts.
fn merge(
    existing: &[Value],
    fetched: &[MistralModel],
    prices: &HashMap<String, Price>,
    synced_at: chrono::DateTime<Utc>,
) -> (Vec<Value>, usize, usize, Vec<String>) {
    let mut out: Vec<Value> = existing.to_vec();
    let (mut added, mut updated, mut awaiting) = (0, 0, Vec::new());
    for (names, m) in alias_groups(fetched) {
        let known: Vec<usize> = out
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                e["slug"]
                    .as_str()
                    .is_some_and(|s| names.contains(&s.to_ascii_lowercase()))
            })
            .map(|(i, _)| i)
            .collect();
        if !known.is_empty() {
            for i in known {
                let e = &mut out[i];
                let before = e.clone();
                // Token-priced kinds only: an audio/OCR entry's context is not what Mistral lists.
                let priceable =
                    matches!(e["category"].as_str(), Some("text" | "code" | "embedding"));
                if let Some(c) = m.max_context_length.filter(|c| *c > 0 && priceable) {
                    e["max_context_tokens"] = json!(c);
                }
                let unpriced =
                    e["price_input_per_1m"].is_null() && e["price_output_per_1m"].is_null();
                if priceable && unpriced {
                    if let Some(p) = price_of(&names, prices) {
                        set_price(e, p, synced_at);
                    }
                }
                if *e != before {
                    updated += 1;
                }
            }
            continue;
        }
        let wanted = m.capabilities.completion_chat || m.capabilities.embedding;
        if !wanted || m.deprecation.is_some() {
            continue;
        }
        let Some(slug) = slug_for(&names, &m) else {
            continue;
        };
        let Some(price) = price_of(&names, prices) else {
            awaiting.push(slug);
            continue;
        };
        out.push(new_entry(&slug, &m, price, synced_at));
        added += 1;
    }
    out.sort_by(|a, b| a["slug"].as_str().cmp(&b["slug"].as_str()));
    (out, added, updated, awaiting)
}

fn client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .user_agent(crate::SYNC_USER_AGENT)
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| format!("failed to build HTTP client: {e}"))
}

fn fetch_models(base_url: &str, key: &str) -> Result<Vec<MistralModel>, String> {
    let parsed: ModelsResponse = client()?
        .get(format!("{base_url}/models"))
        .bearer_auth(key)
        .send()
        .map_err(|e| format!("mistral fetch failed: {e}"))?
        .error_for_status()
        .map_err(|e| format!("mistral fetch returned error status: {e}"))?
        .json()
        .map_err(|e| format!("failed to parse mistral response: {e}"))?;
    Ok(parsed.data)
}

fn fetch_prices(price_url: &str) -> Result<HashMap<String, Price>, String> {
    let parsed: RequestyResponse = client()?
        .get(format!("{price_url}/models"))
        .send()
        .map_err(|e| format!("price fetch failed: {e}"))?
        .error_for_status()
        .map_err(|e| format!("price fetch returned error status: {e}"))?
        .json()
        .map_err(|e| format!("failed to parse price response: {e}"))?;
    Ok(requesty_prices(parsed.data))
}

fn models_path(providers_dir: &str) -> std::path::PathBuf {
    std::path::Path::new(providers_dir)
        .join("mistral")
        .join("models.json")
}

fn read_existing(providers_dir: &str) -> Result<Vec<Value>, String> {
    let path = models_path(providers_dir);
    let raw = std::fs::read_to_string(&path)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    serde_json::from_str(&raw).map_err(|e| format!("failed to parse {}: {e}", path.display()))
}

/// Computes the merged file without writing anything (`--dry-run`).
pub fn preview(
    providers_dir: &str,
    base_url: &str,
    price_url: &str,
) -> Result<(Vec<Value>, MistralSyncSummary), String> {
    let key =
        provider_env("MISTRAL_API_KEY").map_err(|_| "MISTRAL_API_KEY is not set".to_string())?;
    let fetched = fetch_models(base_url, &key)?;
    let prices = fetch_prices(price_url).unwrap_or_else(|e| {
        tracing::warn!(error = %e, "mistral sync: no prices this run, new models wait");
        HashMap::new()
    });
    let existing = read_existing(providers_dir)?;
    let suspicious = fetched.len() < MIN_SANE_MODEL_COUNT;
    let (entries, added, updated, awaiting) = if suspicious {
        (existing, 0, 0, Vec::new())
    } else {
        merge(&existing, &fetched, &prices, Utc::now())
    };
    Ok((
        entries,
        MistralSyncSummary {
            fetched: fetched.len(),
            models_added: added,
            models_updated: updated,
            awaiting_price: awaiting,
            skipped_suspicious: suspicious,
        },
    ))
}

/// Fetches Mistral's list, merges it into `{providers_dir}/mistral/models.json` and upserts the
/// mistral provider only.
pub fn sync(
    storage: &dyn CatalogStorage,
    providers_dir: &str,
    base_url: &str,
    price_url: &str,
) -> Result<MistralSyncSummary, String> {
    let (entries, summary) = preview(providers_dir, base_url, price_url)?;
    if summary.skipped_suspicious {
        tracing::warn!(
            fetched = summary.fetched,
            min = MIN_SANE_MODEL_COUNT,
            "mistral sync: suspiciously few models returned, skipping"
        );
        return Ok(summary);
    }
    if summary.models_added == 0 && summary.models_updated == 0 {
        return Ok(summary);
    }
    let path = models_path(providers_dir);
    let body = serde_json::to_string_pretty(&entries)
        .map_err(|e| format!("failed to serialize models.json: {e}"))?;
    std::fs::write(&path, body + "\n")
        .map_err(|e| format!("failed to write {}: {e}", path.display()))?;
    builtin_providers::load_provider_from_dir(storage, providers_dir, "mistral")
        .map_err(|e| e.to_string())?;
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(v: Value) -> MistralModel {
        serde_json::from_value(v).unwrap()
    }

    fn flash() -> Vec<MistralModel> {
        let caps = json!({"completion_chat": true, "function_calling": true});
        vec![
            model(
                json!({"id": "mistral-5-flash", "name": "mistral-5-flash", "capabilities": caps,
                "max_context_length": 1048576, "aliases": ["mistral-5-0-flash"],
                "reasoning_efforts": ["low", "high", "max"]}),
            ),
            model(
                json!({"id": "mistral-5-0-flash", "name": "mistral-5-flash", "capabilities": caps,
                "max_context_length": 1048576, "aliases": ["mistral-5-flash"]}),
            ),
        ]
    }

    fn prices() -> HashMap<String, Price> {
        requesty_prices(vec![
            RequestyModel {
                id: "mistral/mistral-5-flash".into(),
                input_price: Some(2.1e-7),
                output_price: Some(6e-7),
                cached_price: Some(2.5e-8),
            },
            RequestyModel {
                id: "mistral/mistral-5-flash-latest".into(),
                input_price: Some(9e-6),
                output_price: Some(9e-6),
                cached_price: None,
            },
            RequestyModel {
                id: "openai/gpt-x".into(),
                input_price: Some(1e-6),
                output_price: Some(1e-6),
                cached_price: None,
            },
        ])
    }

    #[test]
    fn adds_one_priced_entry_per_alias_group() {
        assert_eq!(
            prices().len(),
            1,
            "only dated mistral/ ids are price sources"
        );
        let (out, added, _, awaiting) = merge(&[], &flash(), &prices(), Utc::now());
        assert_eq!((added, awaiting.len(), out.len()), (1, 0, 1));
        let e = &out[0];
        assert_eq!(e["slug"], "mistral-5-flash");
        assert_eq!(e["display_name"], "Mistral 5 Flash");
        assert_eq!(e["price_input_per_1m"].as_f64(), Some(0.21));
        assert_eq!(e["price_output_per_1m"].as_f64(), Some(0.6));
        assert_eq!(e["price_cached_input_per_1m"].as_f64(), Some(0.025));
        assert_eq!(e["reasoning_effort_value"], "low");
        assert_eq!(e["max_context_tokens"], 1048576);
        assert_eq!(e["supports_function_calling"], true);
    }

    #[test]
    fn unpriced_new_model_waits() {
        let (out, added, _, awaiting) = merge(&[], &flash(), &HashMap::new(), Utc::now());
        assert_eq!((added, out.len()), (0, 0));
        assert_eq!(awaiting, vec!["mistral-5-flash".to_string()]);
    }

    #[test]
    fn keeps_curated_and_unlisted_entries() {
        let existing = vec![
            json!({"slug": "mistral-5-0-flash", "category": "text", "price_input_per_1m": 9.0,
                "price_output_per_1m": 9.0, "reasoning_effort_value": "high", "quality_score": 0.9}),
            json!({"slug": "open-mistral-nemo", "category": "text", "price_input_per_1m": 0.15}),
        ];
        let (out, added, updated, _) = merge(&existing, &flash(), &prices(), Utc::now());
        assert_eq!((added, updated, out.len()), (0, 1, 2));
        let e = out
            .iter()
            .find(|e| e["slug"] == "mistral-5-0-flash")
            .unwrap();
        assert_eq!(e["price_input_per_1m"].as_f64(), Some(9.0));
        assert_eq!(e["reasoning_effort_value"], "high");
        assert_eq!(e["max_context_tokens"], 1048576);
        assert!(out.iter().any(|e| e["slug"] == "open-mistral-nemo"));
    }

    #[test]
    fn fills_a_missing_price_on_a_known_text_model_only() {
        let existing = vec![json!({"slug": "mistral-5-flash", "category": "text"})];
        let (out, _, updated, _) = merge(&existing, &flash(), &prices(), Utc::now());
        assert_eq!(updated, 1);
        assert_eq!(out[0]["price_input_per_1m"].as_f64(), Some(0.21));

        let audio = vec![json!({"slug": "mistral-5-flash", "category": "audio"})];
        let (out, _, updated, _) = merge(&audio, &flash(), &prices(), Utc::now());
        assert_eq!(updated, 0);
        assert!(out[0]["price_input_per_1m"].is_null());
        assert!(out[0]["max_context_tokens"].is_null());
    }

    #[test]
    fn never_uses_a_latest_alias_or_adds_other_kinds() {
        let caps = json!({"completion_chat": true});
        let fetched = vec![
            model(
                json!({"id": "magistral-small-latest", "name": "magistral-small-latest", "capabilities": caps}),
            ),
            model(json!({"id": "mistral-ocr-4", "capabilities": {"completion_chat": false}})),
            model(json!({"id": "old-2401", "capabilities": caps, "deprecation": "2026-01-01"})),
        ];
        let mut p = prices();
        for id in ["magistral-small-latest", "mistral-ocr-4", "old-2401"] {
            p.insert(
                id.into(),
                Price {
                    input: 1.0,
                    output: Some(1.0),
                    cached_input: None,
                },
            );
        }
        let (out, added, _, _) = merge(&[], &fetched, &p, Utc::now());
        assert_eq!((added, out.len()), (0, 0));
    }
}

#[cfg(test)]
mod live_tests {
    /// Real network calls, run by hand with MISTRAL_API_KEY set:
    /// `cargo test -p proviz-elekto-core -- --ignored mistral_live`.
    #[test]
    #[ignore]
    fn mistral_live_lists_models_and_prices() {
        let key = crate::env_expand::provider_env("MISTRAL_API_KEY").expect("key");
        let models = super::fetch_models(super::DEFAULT_BASE_URL, &key).expect("models");
        assert!(models.len() >= super::MIN_SANE_MODEL_COUNT);
        let prices = super::fetch_prices(super::PRICE_SOURCE_URL).expect("prices");
        assert!(prices.contains_key("mistral-large-4"));
    }
}
