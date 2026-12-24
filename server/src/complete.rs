//! Synchronous `/complete` endpoint: select → call provider → report, in one round-trip.
//!
//! This is the server-side equivalent of the Python client's `call_litellm` loop. The caller no
//! longer needs to embed litellm (or any provider SDK): it POSTs messages, the server picks a
//! model, calls the provider's OpenAI-compatible `/chat/completions` endpoint, reports usage back
//! to the selector, and returns the parsed text + token usage + cost. All our providers (groq,
//! mistral, ovh, scaleway) are OpenAI-compatible, so a single payload shape works for every brand.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::{http::StatusCode, response::IntoResponse, Json};
use proviz_elekto_core::models::{
    ModelCandidate, RateLimitErrorType, ReportOutcome, ReportRequest, SelectRequest,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tracing::{debug, warn};
use uuid::Uuid;

use crate::failure::{self, FailureReason, JsonModeRefusal};
use crate::metrics::{CallLabels, CompleteResult, METRICS};
use crate::{apply_report, select_with_wait, AppState};

#[path = "systemone.rs"]
mod systemone;

/// Default per-call provider HTTP timeout (seconds). Mirrors the Python client default (~120s).
const DEFAULT_TIMEOUT_SECS: u64 = 120;
/// Maximum number of distinct models to try before giving up with 502.
const MAX_PROVIDER_ATTEMPTS: usize = 4;

#[derive(Debug, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    #[serde(default)]
    pub content: String,
    /// Assistant turns in a tool-use loop carry the provider's tool_calls; must be forwarded
    /// verbatim or the provider rejects the following tool result ("missing field tool_call_id").
    #[serde(default)]
    pub tool_calls: Option<Value>,
    /// Tool-result turns (`role:"tool"`) reference the originating call; required by the provider.
    #[serde(default)]
    pub tool_call_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CompleteRequest {
    // ── selection fields (mirror SelectRequest) ─────────────────────────────
    pub step: String,
    #[serde(default = "default_estimated_tokens")]
    pub estimated_tokens: u32,
    #[serde(default)]
    pub requires_fn_call: bool,
    #[serde(default)]
    pub requires_json_mode: bool,
    #[serde(default)]
    pub quality_min: f32,
    #[serde(default)]
    pub exclude_ids: Vec<Uuid>,
    #[serde(default)]
    pub categories: Vec<String>,
    #[serde(default)]
    pub languages: Vec<String>,
    #[serde(default)]
    pub group_id: Option<Uuid>,
    #[serde(default)]
    pub group_name: Option<String>,
    #[serde(default)]
    pub max_wait_ms: Option<u64>,
    /// Requires confirmed no-training metadata for ordinary providers. OpenRouter
    /// is eligible on this gateway-owned path because payload() enforces its
    /// data_collection=deny and zdr=true request flags. Split-flow /select remains
    /// strict about catalog metadata.
    #[serde(default)]
    pub require_no_training: bool,
    /// See `SelectRequest.cost_weight`/`latency_weight`/`quality_weight`.
    #[serde(default)]
    pub cost_weight: Option<f32>,
    #[serde(default)]
    pub latency_weight: Option<f32>,
    #[serde(default)]
    pub quality_weight: Option<f32>,
    /// See `SelectRequest.pin_model` — benchmark hook, pins selection to one catalog model
    /// (bypassing group/step rules). `None` = normal selection.
    #[serde(default)]
    pub pin_model: Option<String>,
    #[serde(default)]
    pub pin_wait: bool,
    #[serde(default)]
    pub max_latency_ms: Option<u32>,
    #[serde(default)]
    pub max_latency_ratio: Option<f64>,

    // ── completion fields ───────────────────────────────────────────────────
    pub messages: Vec<ChatMessage>,
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    /// Pass-through to the provider, e.g. a strict `json_schema`. Absent with
    /// `requires_json_mode`: `{"type":"json_object"}` is sent (see `wants_json_object`).
    #[serde(default)]
    pub response_format: Option<Value>,
    /// Ignored. The exact `reasoning_effort` literal to send (if any) is determined server-side
    /// from `ModelCandidate.reasoning_effort_value` of whichever model gets selected — the caller
    /// can't know that ahead of time since selection happens atomically inside this same
    /// round-trip, and acceptance of a value isn't the same as it being effective (see
    /// `Model.reasoning_effort_value`). Kept only so older clients that still send this field
    /// don't fail to deserialize.
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    /// Tool-use: forwarded to the provider verbatim. Returned `tool_calls` are NOT executed —
    /// the caller drives the loop (mirrors `call_litellm_tool_loop` semantics).
    #[serde(default)]
    pub tools: Option<Vec<Value>>,
    #[serde(default)]
    pub tool_choice: Option<Value>,
    /// Per-call provider HTTP timeout (seconds). Defaults to `DEFAULT_TIMEOUT_SECS`.
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// Caller's id for this request. When set, the call runs to completion even if the
    /// caller disconnects (its own timeout), and the usage of an answer the caller never
    /// read is stored in `pz_call_usage` under this id (see `CallUsage`).
    #[serde(default)]
    pub request_id: Option<Uuid>,
}

/// What one request spent, across its attempts.
#[derive(Debug, Default, Clone)]
pub struct CallTally {
    pub brand: Option<String>,
    pub model: Option<String>,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    /// Provider usage of the answer (or its price-table estimate), excluding `estimated_usd`.
    pub answer_usd: f64,
    /// Input tokens of attempts that timed out at the provider: the provider processed (and
    /// usually bills) the prompt, but no usage ever came back. Output is unknown and not
    /// counted.
    pub estimated_usd: f64,
    pub answered: bool,
}

impl CallTally {
    pub fn total_usd(&self) -> f64 {
        self.answer_usd + self.estimated_usd
    }
}

/// Rough prompt size of a request (4 characters per token), for a timed-out attempt.
fn estimated_prompt_tokens(req: &CompleteRequest) -> u64 {
    let chars = req
        .messages
        .iter()
        .map(|m| {
            m.content.len()
                + m.tool_calls
                    .as_ref()
                    .map(|t| t.to_string().len())
                    .unwrap_or(0)
        })
        .sum::<usize>()
        + req
            .tools
            .as_ref()
            .and_then(|t| serde_json::to_string(t).ok())
            .map(|s| s.len())
            .unwrap_or(0);
    (chars as u64).div_ceil(4)
}

fn default_estimated_tokens() -> u32 {
    1000
}

#[derive(Debug, Serialize)]
pub struct CompleteResponse {
    pub text: String,
    /// Un-executed tool calls from the provider response (`choices[0].message.tool_calls`), or null.
    pub tool_calls: Option<Value>,
    pub model: String,
    pub brand: String,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    /// Of `prompt_tokens`, how many were prompt-cache hits (billed at the discounted cached rate).
    /// `0` when the provider doesn't cache or the prefix wasn't warm. Exposed so a caller can tell
    /// whether its prompt prefix is actually being cached across calls.
    #[serde(default)]
    pub cached_tokens: u64,
    pub cost_usd: Option<f64>,
    /// Why the provider stopped generating, normalised: `"stop"` (answer complete),
    /// `"length"` (hit the output limit - the text is TRUNCATED), `"tool_calls"`,
    /// `"content_filter"`, or the provider's own raw value. `null` when the provider did not
    /// say. The only reliable truncation signal when a provider silently caps output below the
    /// `max_tokens` the caller asked for.
    #[serde(default)]
    pub finish_reason: Option<String>,
    /// Native calibrated probabilities for decision-only providers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision_probabilities: Option<Value>,
    /// Id of the model that answered, the value `exclude_ids` takes: a caller whose answer
    /// is unusable (unparsable, wrong format) can ask again of ANOTHER model. Without it a
    /// caller's retry could only exclude nothing and usually got the same model back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<Uuid>,
}

impl CompleteRequest {
    fn to_select_request(&self, exclude_ids: Vec<Uuid>) -> SelectRequest {
        SelectRequest {
            step: self.step.clone(),
            estimated_tokens: self.estimated_tokens,
            requires_fn_call: self.requires_fn_call || self.tools.is_some(),
            requires_json_mode: self.requires_json_mode,
            requires_streaming: None,
            quality_min: self.quality_min,
            exclude_ids,
            categories: self.categories.clone(),
            languages: self.languages.clone(),
            group_id: self.group_id,
            group_name: self.group_name.clone(),
            use_member_priority: true,
            max_wait_ms: self.max_wait_ms,
            require_no_training: self.require_no_training,
            cost_weight: self.cost_weight,
            latency_weight: self.latency_weight,
            quality_weight: self.quality_weight,
            pin_model: self.pin_model.clone(),
            pin_wait: self.pin_wait,
            max_latency_ms: self.max_latency_ms,
            max_latency_ratio: self.max_latency_ratio,
            estimated_output_tokens: self.max_tokens,
        }
    }

    /// JSON mode is required and the caller gave no format of its own: ask the provider for a JSON
    /// object. Not with tools (several providers refuse both together), nor when no message says
    /// "JSON" (OpenAI-compatible APIs refuse JSON mode then, or answer with endless whitespace).
    fn wants_json_object(&self) -> bool {
        self.requires_json_mode
            && self.response_format.is_none()
            && self.tools.is_none()
            && self
                .messages
                .iter()
                .any(|m| m.content.to_ascii_lowercase().contains("json"))
    }

    fn payload(
        &self,
        model_slug: &str,
        brand_slug: &str,
        reasoning_effort_value: Option<&str>,
    ) -> Value {
        let messages: Vec<Value> = self
            .messages
            .iter()
            .map(|m| {
                let mut msg = json!({ "role": m.role, "content": m.content });
                let obj = msg.as_object_mut().expect("message is object");
                // Preserve tool-use linkage so multi-round tool loops survive the proxy.
                if let Some(ref tc) = m.tool_calls {
                    obj.insert("tool_calls".into(), tc.clone());
                }
                if let Some(ref id) = m.tool_call_id {
                    obj.insert("tool_call_id".into(), json!(id));
                }
                msg
            })
            .collect();
        let mut body = json!({
            "model": model_slug,
            "messages": messages,
        });
        let obj = body.as_object_mut().expect("payload is object");
        if let Some(t) = self.temperature {
            obj.insert("temperature".into(), json!(t));
            // Greedy decoding: Mistral rejects temperature 0 unless top_p is exactly 1
            // ("top_p must be 1 when using greedy sampling") and its default is lower.
            // top_p 1 is the OpenAI-compatible default, so this is a no-op elsewhere.
            if t == 0.0 {
                obj.insert("top_p".into(), json!(1));
            }
        }
        if let Some(mt) = self.max_tokens {
            obj.insert("max_tokens".into(), json!(mt));
        }
        if let Some(ref rf) = self.response_format {
            obj.insert("response_format".into(), rf.clone());
        } else if self.wants_json_object() {
            obj.insert("response_format".into(), json!({ "type": "json_object" }));
        }
        if let Some(re) = reasoning_effort_value {
            obj.insert("reasoning_effort".into(), json!(re));
        }
        // OpenRouter and Nous Portal share the same request schema (Nous's API is an OpenRouter
        // fork — verified: identical `/models` shape, and `reasoning: {enabled: false}` is
        // accepted and honoured, returning `completion_tokens_details.reasoning_tokens: 0`).
        // Many of their models (e.g. `deepseek/deepseek-v4-flash*`) default reasoning ON, which
        // burns the whole `max_tokens` budget on a hidden trace and returns unparseable content
        // (rtfc CLAUDE.md "Common Pitfalls" #7) — so disable it unless a candidate explicitly
        // configures a graded `reasoning_effort_value`.
        if matches!(brand_slug, "openrouter" | "nousportal") && reasoning_effort_value.is_none() {
            obj.insert("reasoning".into(), json!({ "enabled": false }));
        }
        // OrcaRouter has no "reasoning off" switch — it only understands OpenAI-shape
        // `reasoning_effort` (`low`/`medium`/`high`, plus `minimal`/`max` on some models), and
        // the unified `reasoning: {enabled: false}` above is silently ignored (verified live).
        // Several OrcaRouter models default reasoning ON and would otherwise spend the whole
        // `max_tokens` budget on a hidden trace, so request the lowest effort when a candidate
        // doesn't configure a graded one. `minimal` is a no-op on dedicated reasoners
        // (deepseek-reasoner, o1) but accepted and harmless there.
        if brand_slug == "orcarouter" && reasoning_effort_value.is_none() {
            obj.insert("reasoning_effort".into(), json!("minimal"));
        }
        // DeepSeek's first-party API: `deepseek-v4-flash`/`-pro` reason by default.
        // `reasoning_effort: "none"` (from the catalog `reasoning_effort_value`) disables it on
        // simple prompts but NOT reliably on a large task prompt (rtfc detector benchmark:
        // ~24/43 length-capped, empty content). `thinking: {type: "disabled"}` is DeepSeek's hard
        // switch and holds. Sent alongside whatever `reasoning_effort` the catalog set, since the
        // two are independent knobs. Nous Portal / OpenRouter re-hosts of these models use the
        // `reasoning: {enabled: false}` gate above instead and don't need this.
        if brand_slug == "deepseek" {
            obj.insert("thinking".into(), json!({ "type": "disabled" }));
        }
        if let Some(ref tools) = self.tools {
            obj.insert("tools".into(), json!(tools));
        }
        if let Some(ref tc) = self.tool_choice {
            obj.insert("tool_choice".into(), tc.clone());
        }
        // OpenRouter aggregates several upstream inference providers behind one model slug,
        // and picks between them itself — a second, inner routing decision our own Pass-2
        // model-vs-model scoring (cost_weight/latency_weight, see "Tunable weights + measured
        // per-step quality") has no visibility into. OpenRouter's own `provider.sort` field
        // (openrouter.ai/docs/features/provider-routing) is the documented way to steer that
        // inner choice — `"price"` picks the cheapest eligible upstream, `"latency"` the
        // fastest-responding one. Whichever of our own two weights the caller set higher
        // decides which one we ask for here, so a request that told proviz "favor cheap
        // models" also tells OpenRouter "favor the cheap upstream" for whichever OpenRouter
        // model got selected — same intent, both levels. Only sent to OpenRouter — other
        // OpenAI-compatible providers have no such field and no equivalent decision to make.
        if brand_slug == "openrouter" {
            let mut provider_obj = serde_json::Map::new();
            if self.require_no_training {
                // OpenRouter-specific request-level opt-out — the exact, documented mechanism
                // to restrict routing to providers that don't collect/retain data (OpenRouter
                // has no per-model training metadata to filter on, unlike Requesty).
                provider_obj.insert("data_collection".into(), json!("deny"));
                provider_obj.insert("zdr".into(), json!(true));
            }
            let cost_w = self.cost_weight.unwrap_or(0.0);
            let latency_w = self.latency_weight.unwrap_or(0.0);
            if latency_w > cost_w && latency_w > 0.0 {
                provider_obj.insert("sort".into(), json!("latency"));
            } else if cost_w > latency_w && cost_w > 0.0 {
                provider_obj.insert("sort".into(), json!("price"));
            } else if self.require_no_training {
                // Neither weight distinguishes a preference (both unset, or an exact tie) —
                // preserve this endpoint's prior behavior from before cost_weight/latency_weight
                // existed: require_no_training alone still requests "latency", since OpenRouter's
                // own docs say the default with no `sort` field load-balances "prioritizing
                // price" — restricting to ZDR-compliant providers without this can silently
                // route to a slow-but-cheap one instead of the fastest ZDR-compliant provider
                // available.
                provider_obj.insert("sort".into(), json!("latency"));
            }
            if !provider_obj.is_empty() {
                obj.insert("provider".into(), Value::Object(provider_obj));
            }
        }
        body
    }
}

struct CompletionReservation {
    selector: Arc<proviz_elekto_core::selector::Selector>,
    candidate: Option<ModelCandidate>,
}
impl Drop for CompletionReservation {
    fn drop(&mut self) {
        if let Some(candidate) = &self.candidate {
            self.selector.cancel_reservation(candidate);
        }
    }
}

/// Drive selection → provider call → report. On provider failure, the failed model is excluded
/// and the next-best candidate is selected, up to `MAX_PROVIDER_ATTEMPTS`. Every request's final
/// result is counted in `proviz_complete_requests_total`.
pub async fn run_complete(
    state: Arc<AppState>,
    req: CompleteRequest,
) -> (axum::response::Response, CallTally) {
    let step = req.step.clone();
    let group = req.group_name.clone().unwrap_or_default();
    let mut tally = CallTally::default();
    let response = run_complete_inner(state, req, &mut tally).await;
    let result = match response.status().as_u16() {
        200 => CompleteResult::Ok,
        409 => CompleteResult::AllModelsExhausted,
        502 => CompleteResult::AllProvidersFailed,
        404 => CompleteResult::GroupNotFound,
        422 => CompleteResult::BadRequest,
        _ => CompleteResult::Error,
    };
    METRICS.record_complete(&step, &group, result);
    (response, tally)
}

async fn run_complete_inner(
    state: Arc<AppState>,
    req: CompleteRequest,
    tally: &mut CallTally,
) -> axum::response::Response {
    let group_label = req.group_name.as_deref().unwrap_or_default();
    let timeout = Duration::from_secs(req.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS));
    let mut exclude_ids = req.exclude_ids.clone();
    let mut last_error = String::from("no provider attempted");
    let mut last_reason: Option<FailureReason> = None;

    for attempt in 0..MAX_PROVIDER_ATTEMPTS {
        let select_req = req.to_select_request(exclude_ids.clone());
        let candidate = match select_with_wait(&state, select_req, true).await {
            Ok(c) => c,
            Err(
                e @ proviz_elekto_core::error::ProvizError::AllModelsExhausted {
                    retry_after_ms,
                    ..
                },
            ) if retry_after_ms > 0 => return select_error_to_response(e, last_reason),
            Err(_) if attempt > 0 => {
                // Exhaustion after a provider failure must preserve the useful cause,
                // rather than looking like a model eligibility failure before a call.
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({
                        "error": "all_providers_failed", "detail": last_error,
                        "reason": last_reason.map(FailureReason::as_str),
                    })),
                )
                    .into_response();
            }
            Err(e) => return select_error_to_response(e, last_reason),
        };

        let labels = CallLabels {
            brand: &candidate.brand_slug,
            model: &candidate.model_slug,
            step: &req.step,
            group: group_label,
        };
        let mut reservation = CompletionReservation {
            selector: state.selector.clone(),
            candidate: Some(candidate.clone()),
        };
        let native_decision = proviz_elekto_core::decision_models::uses_systemone(
            &candidate.brand_slug,
            &candidate.model_slug,
        );
        let url = match if native_decision {
            systemone::url(&candidate.brand_slug, &candidate.base_url)
        } else {
            resolve_chat_url(
                &candidate.brand_slug,
                &candidate.base_url,
                &candidate.chat_path,
            )
        } {
            Some(u) => u,
            None => {
                warn!(brand = %candidate.brand_slug, "no base_url and no default endpoint known");
                // Unusable model: release the reservation and skip it on the next attempt.
                reservation.candidate.take();
                report(
                    &state,
                    &candidate,
                    ReportOutcome::Error,
                    RateLimitErrorType::Other,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await;
                exclude_ids.push(candidate.model_id);
                METRICS.record_failure(&labels, FailureReason::Config);
                last_reason = Some(FailureReason::Config);
                last_error = format!("no endpoint for brand '{}'", candidate.brand_slug);
                continue;
            }
        };

        let api_key_env = candidate.api_key_env.clone().unwrap_or_default();
        let api_key = match proviz_elekto_core::env_expand::provider_env(&api_key_env) {
            Ok(k) if !k.is_empty() => k,
            _ => {
                warn!(env = %api_key_env, "API key env var not set or empty");
                reservation.candidate.take();
                report(
                    &state,
                    &candidate,
                    ReportOutcome::Error,
                    RateLimitErrorType::Auth,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await;
                exclude_ids.push(candidate.model_id);
                METRICS.record_failure(&labels, FailureReason::Auth);
                last_reason = Some(FailureReason::Auth);
                last_error = format!("API key env var '{api_key_env}' not set");
                continue;
            }
        };

        let mut payload = if native_decision {
            match systemone::payload(&req, &candidate.model_slug) {
                Ok(p) => systemone::wire_payload(&candidate.brand_slug, p),
                Err(e) => {
                    reservation.candidate.take();
                    report(
                        &state,
                        &candidate,
                        ReportOutcome::Error,
                        RateLimitErrorType::Other,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                    )
                    .await;
                    return (
                        StatusCode::UNPROCESSABLE_ENTITY,
                        Json(json!({"error":e.message})),
                    )
                        .into_response();
                }
            }
        } else {
            req.payload(
                &candidate.model_slug,
                &candidate.brand_slug,
                candidate.reasoning_effort_value.as_deref(),
            )
        };
        debug!(
            attempt,
            model = %candidate.model_slug,
            brand = %candidate.brand_slug,
            "complete: calling provider"
        );

        let call_started = Instant::now();
        if refuses_sampling(candidate.model_id) {
            strip_sampling(&mut payload);
        }
        // Only the format added here is ever dropped, never one the caller asked for.
        let json_object_added = !native_decision && req.wants_json_object();
        if json_object_added && refuses_json_mode(candidate.model_id) {
            strip_json_mode(&mut payload);
        }
        let mut result = call_provider(
            &state.http,
            &url,
            &api_key,
            &payload,
            timeout,
            &candidate.brand_slug,
        )
        .await;
        if matches!(&result, Err(e) if e.sampling_refused) && strip_sampling(&mut payload) {
            if let Ok(mut set) = SAMPLING_REFUSED.lock() {
                set.insert(candidate.model_id);
            }
            debug!(
                model = %candidate.model_slug,
                "complete: provider fixes sampling for this model, retrying without it"
            );
            result = call_provider(
                &state.http,
                &url,
                &api_key,
                &payload,
                timeout,
                &candidate.brand_slug,
            )
            .await;
        }
        let refusal = result.as_ref().err().and_then(|e| e.json_mode_refused);
        if let Some(refusal) =
            refusal.filter(|_| json_object_added && strip_json_mode(&mut payload))
        {
            if refusal == JsonModeRefusal::Unsupported {
                if let Ok(mut set) = JSON_MODE_REFUSED.lock() {
                    set.insert(candidate.model_id);
                }
            }
            debug!(
                model = %candidate.model_slug,
                ?refusal,
                "complete: provider refused JSON mode, retrying without it"
            );
            result = call_provider(
                &state.http,
                &url,
                &api_key,
                &payload,
                timeout,
                &candidate.brand_slug,
            )
            .await;
        }
        match result {
            Ok(parsed) => {
                let response_time_ms = Some(call_started.elapsed().as_millis() as u32);
                reservation.candidate.take();
                METRICS.record_success(&labels);
                let cost = report(
                    &state,
                    &candidate,
                    ReportOutcome::Success,
                    RateLimitErrorType::Other,
                    Some(parsed.prompt_tokens),
                    Some(parsed.completion_tokens),
                    Some(parsed.cached_tokens),
                    parsed.remaining_requests,
                    parsed.remaining_tokens,
                    parsed.provider_cost_usd,
                    response_time_ms,
                )
                .await;
                let cost_usd = cost.or_else(|| {
                    // Fallback estimate — convert the candidate's native-currency prices to USD
                    // first (no-op for USD brands). The primary `report()` path already does.
                    let fx = state.selector.fx();
                    compute_cost(
                        candidate
                            .price_input_per_1m
                            .map(|p| fx.to_usd(p, &candidate.price_currency)),
                        candidate
                            .price_output_per_1m
                            .map(|p| fx.to_usd(p, &candidate.price_currency)),
                        candidate
                            .price_cached_input_per_1m
                            .map(|p| fx.to_usd(p, &candidate.price_currency)),
                        parsed.prompt_tokens,
                        parsed.completion_tokens,
                        parsed.cached_tokens,
                    )
                });
                tally.brand = Some(candidate.brand_slug.clone());
                tally.model = Some(candidate.model_slug.clone());
                tally.prompt_tokens = parsed.prompt_tokens;
                tally.completion_tokens = parsed.completion_tokens;
                tally.answer_usd = cost_usd.unwrap_or(0.0);
                tally.answered = true;
                // Earlier attempts that timed out at the provider are part of this request's
                // spend, so they ride on the answer's cost.
                let cost_usd = if tally.estimated_usd > 0.0 {
                    Some(tally.total_usd())
                } else {
                    cost_usd
                };
                return (
                    StatusCode::OK,
                    Json(CompleteResponse {
                        text: parsed.text,
                        tool_calls: parsed.tool_calls,
                        model: candidate.model_slug.clone(),
                        brand: candidate.brand_slug.clone(),
                        prompt_tokens: parsed.prompt_tokens,
                        completion_tokens: parsed.completion_tokens,
                        cached_tokens: parsed.cached_tokens,
                        cost_usd,
                        finish_reason: parsed.finish_reason,
                        decision_probabilities: parsed.decision_probabilities,
                        model_id: Some(candidate.model_id),
                    }),
                )
                    .into_response();
            }
            Err(ProviderError {
                message,
                is_rate_limit,
                retry_after_ms,
                quota_scope_brand,
                reason,
                ..
            }) => {
                warn!(
                    model = %candidate.model_slug,
                    brand = %candidate.brand_slug,
                    step = %req.step,
                    error = %message,
                    reason = %reason,
                    is_rate_limit,
                    "complete: provider call failed — trying next candidate"
                );
                METRICS.record_failure(&labels, reason);
                last_reason = Some(reason);
                if reason == FailureReason::Timeout {
                    let fx = state.selector.fx();
                    let price_in = candidate
                        .price_input_per_1m
                        .map(|p| fx.to_usd(p, &candidate.price_currency));
                    if let Some(c) = compute_cost(
                        price_in,
                        Some(0.0),
                        None,
                        estimated_prompt_tokens(&req),
                        0,
                        0,
                    ) {
                        tally.estimated_usd += c;
                        tally
                            .brand
                            .get_or_insert_with(|| candidate.brand_slug.clone());
                        tally
                            .model
                            .get_or_insert_with(|| candidate.model_slug.clone());
                    }
                }
                // An empty balance fails every model behind the key the same way, so back the
                // whole key off (Auth is account-scoped) instead of a per-model rate limit.
                let credits = reason == FailureReason::CreditsExhausted;
                let is_rate_limit = is_rate_limit && !credits;
                let (outcome, et) = if credits {
                    (ReportOutcome::Error, RateLimitErrorType::Auth)
                } else if is_rate_limit {
                    (ReportOutcome::RateLimit, RateLimitErrorType::Rpm)
                } else {
                    (ReportOutcome::Error, RateLimitErrorType::Other)
                };
                // A 429 rejection is typically near-instant and doesn't reflect actual generation
                // speed, so it's excluded from the latency signal — but a genuine error (including
                // a timeout, where elapsed is close to the timeout ceiling) is a real data point
                // about how slow this provider was to respond.
                let response_time_ms = if is_rate_limit {
                    None
                } else {
                    Some(call_started.elapsed().as_millis() as u32)
                };
                reservation.candidate.take();
                report(
                    &state,
                    &candidate,
                    outcome,
                    et,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    response_time_ms,
                )
                .await;
                if is_rate_limit {
                    let sel = state.selector.clone();
                    let model = candidate.model_id;
                    let key = candidate.brand_key_id;
                    tokio::task::spawn_blocking(move || {
                        sel.report_quota_details(model, key, retry_after_ms, quota_scope_brand)
                    })
                    .await
                    .expect("quota report panicked");
                }
                let retry_pin = is_rate_limit
                    && req.pin_model.is_some()
                    && req.pin_wait
                    && retry_after_ms
                        .is_some_and(|ms| req.max_wait_ms.is_some_and(|budget| ms <= budget));
                if !retry_pin {
                    exclude_ids.push(candidate.model_id);
                }
                last_error = message;
            }
        }
    }

    (
        StatusCode::BAD_GATEWAY,
        Json(json!({
            "error": "all_providers_failed",
            "detail": last_error,
            "reason": last_reason.map(FailureReason::as_str),
        })),
    )
        .into_response()
}

/// `reason` is the failure of an earlier attempt in the same request, when there was one: it
/// tells a caller that a 409 follows e.g. an empty balance rather than ordinary backpressure.
fn select_error_to_response(
    e: proviz_elekto_core::error::ProvizError,
    reason: Option<FailureReason>,
) -> axum::response::Response {
    use proviz_elekto_core::error::ProvizError;
    match e {
        ProvizError::AllModelsExhausted {
            step,
            tried,
            retry_after_ms,
        } => (
            StatusCode::CONFLICT,
            Json(json!({
                "error": "all_models_exhausted",
                "step": step,
                "tried": tried,
                "retry_after_ms": retry_after_ms,
                "reason": reason.map(FailureReason::as_str),
            })),
        )
            .into_response(),
        ProvizError::GroupNotFound(name) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "group_not_found", "group": name })),
        )
            .into_response(),
        other => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": other.to_string() })),
        )
            .into_response(),
    }
}

/// Resolve the full chat-completions URL for a brand. Brands that store a `base_url` (ovh,
/// scaleway, novita) use it verbatim; brands that rely on a well-known endpoint (groq, mistral)
/// fall back to the canonical default. The brand slug may carry a multi-account suffix (e.g.
/// `groq-free`), so we match on the leading segment.
///
/// The path appended is `brand.endpoints.chat` (from `brand.json`) when set, else
/// `/chat/completions`. This is what lets a new OpenAI-compatible provider be onboarded with
/// only `brand.json` + `models.json` — no code change — as long as `base_url` combined with the
/// default `/chat/completions` suffix isn't already correct (set `endpoints.chat` explicitly when
/// it isn't, as novita does).
fn resolve_chat_url(
    brand_slug: &str,
    base_url: &Option<String>,
    chat_path: &Option<String>,
) -> Option<String> {
    let path = chat_path
        .as_deref()
        .filter(|p| !p.is_empty())
        .unwrap_or("/chat/completions");

    if let Some(u) = base_url {
        if !u.is_empty() {
            let u = proviz_elekto_core::env_expand::expand_env_placeholders(u);
            return Some(format!("{}{path}", u.trim_end_matches('/')));
        }
    }
    let prefix = brand_slug.split('-').next().unwrap_or(brand_slug);
    let default = match prefix {
        "groq" => "https://api.groq.com/openai/v1",
        "mistral" => "https://api.mistral.ai/v1",
        _ => return None,
    };
    Some(format!("{default}{path}"))
}

struct ParsedCompletion {
    text: String,
    tool_calls: Option<Value>,
    prompt_tokens: u64,
    completion_tokens: u64,
    /// Of `prompt_tokens`, how many were served from the provider's prompt cache (a warm KV-cache
    /// of a repeated prefix, billed at a large discount). Read from
    /// `usage.prompt_tokens_details.cached_tokens` (OpenAI / Nous Portal shape) or
    /// `usage.prompt_cache_hit_tokens` (DeepSeek). `0` when the provider doesn't cache or the
    /// prefix wasn't warm.
    cached_tokens: u64,
    remaining_requests: Option<u32>,
    remaining_tokens: Option<u64>,
    /// Real, request-specific cost from the provider's own response (e.g. OpenRouter's
    /// `usage.cost`), when it returns one. `None` for providers that don't (most of them —
    /// they have one fixed price, so the catalog price is already exact).
    provider_cost_usd: Option<f64>,
    finish_reason: Option<String>,
    decision_probabilities: Option<Value>,
}

fn parse_retry_after(value: &str) -> Option<u64> {
    if let Ok(seconds) = value.parse::<f64>() {
        return (seconds.is_finite() && seconds >= 0.0)
            .then_some((seconds * 1000.0).ceil().min(86_400_000.0) as u64);
    }
    chrono::DateTime::parse_from_rfc2822(value)
        .ok()
        .map(|date| (date.timestamp_millis() - chrono::Utc::now().timestamp_millis()).max(1) as u64)
}

#[derive(Debug)]
struct ProviderError {
    retry_after_ms: Option<u64>,
    quota_scope_brand: bool,
    /// Safe for logs and responses: status, reason and a token-shaped provider code, never a
    /// provider body (bodies can echo customer input) or a URL (can carry an account id).
    message: String,
    is_rate_limit: bool,
    reason: FailureReason,
    /// The provider refused this model's temperature/top_p (see `failure::refuses_sampling`).
    sampling_refused: bool,
    /// The provider refused JSON mode (see `failure::refuses_json_mode`).
    json_mode_refused: Option<JsonModeRefusal>,
}

/// Models whose provider refused temperature/top_p, learned at run time so new models need no
/// catalog flag; from then on the gateway leaves those settings out for them.
static SAMPLING_REFUSED: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<Uuid>>> =
    std::sync::LazyLock::new(Default::default);

fn refuses_sampling(model_id: Uuid) -> bool {
    SAMPLING_REFUSED.lock().is_ok_and(|s| s.contains(&model_id))
}

/// Models whose provider refused `response_format: json_object`, learned the same way.
static JSON_MODE_REFUSED: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<Uuid>>> =
    std::sync::LazyLock::new(Default::default);

fn refuses_json_mode(model_id: Uuid) -> bool {
    JSON_MODE_REFUSED
        .lock()
        .is_ok_and(|s| s.contains(&model_id))
}

/// Drops `response_format`; true when there was one.
fn strip_json_mode(payload: &mut Value) -> bool {
    payload
        .as_object_mut()
        .is_some_and(|o| o.remove("response_format").is_some())
}

/// Drops temperature and top_p; true when there was something to drop.
fn strip_sampling(payload: &mut Value) -> bool {
    payload.as_object_mut().is_some_and(|o| {
        let t = o.remove("temperature").is_some();
        let p = o.remove("top_p").is_some();
        t || p
    })
}

async fn call_provider(
    http: &reqwest::Client,
    url: &str,
    api_key: &str,
    payload: &Value,
    timeout: Duration,
    brand_slug: &str,
) -> Result<ParsedCompletion, ProviderError> {
    let mut builder = http
        .post(url)
        .bearer_auth(api_key)
        .timeout(timeout)
        .json(payload);
    // OrcaRouter only puts the real, request-specific `usage.cost_usd` on the response when
    // asked to — opt in per request with this header (accepts `true`/`1`, case-insensitive).
    // Every other provider ignores an unknown header, so this is safe to gate on brand alone.
    if brand_slug == "orcarouter" {
        builder = builder.header("X-OrcaRouter-Include-Cost", "true");
    }
    let resp = builder.send().await.map_err(|e| {
        let reason = if e.is_timeout() {
            FailureReason::Timeout
        } else {
            FailureReason::Network
        };
        ProviderError {
            retry_after_ms: None,
            quota_scope_brand: false,
            is_rate_limit: false,
            message: format!("{brand_slug} request failed ({reason})"),
            reason,
            sampling_refused: false,
            json_mode_refused: None,
        }
    })?;

    let status = resp.status();
    let retry_after_ms = resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(parse_retry_after);

    // Capture rate-limit headers before consuming the body.
    let (remaining_requests, remaining_tokens) = extract_remaining(resp.headers());

    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        // Groq reports its tokens-per-minute limit as HTTP 413 (Payload Too Large) with a
        // nested error body carrying code "rate_limit_exceeded" — NOT 429, a real provider
        // quirk, not a genuine payload-size problem (real-world example: "Request too large
        // for model `openai/gpt-oss-20b` ... on tokens per minute (TPM): Limit 8000, Requested
        // 10326"). A plain status==429 check misses this — and it matters, because
        // is_rate_limit drives RateLimitErrorType::Rpm downstream, whose
        // is_account_scoped()==true blocks the WHOLE shared brand key (not just this one
        // model) in `report_rate_limit`. Missing it meant this model's siblings sharing the
        // same Groq key/org TPM ceiling (e.g. gpt-oss-120b, llama-3.3-70b-versatile,
        // llama-4-scout) kept getting selected right after gpt-oss-20b failed, burning the
        // /complete retry budget on candidates that were predictably going to fail the exact
        // same way, instead of correctly backing the whole key off for cooldown_secs() and
        // moving straight to a different brand.
        let quota_scope_brand = body.to_ascii_uppercase().contains("INSUFFICIENT QUOTA")
            || body.to_ascii_lowercase().contains("insufficient_quota");
        let is_rate_limit = quota_scope_brand
            || status.as_u16() == 429
            || (brand_slug.split('-').next() == Some("typesafe") && status.as_u16() == 529)
            || body.contains("rate_limit_exceeded")
            || body.contains("tokens per minute");
        // Provider errors can echo customer input: the body is only classified, never kept.
        let reason = failure::classify_http(brand_slug, status.as_u16(), &body);
        let code = failure::provider_code(&body);
        return Err(ProviderError {
            retry_after_ms,
            quota_scope_brand,
            is_rate_limit,
            message: failure::describe_http(brand_slug, status.as_u16(), reason, code.as_deref()),
            reason,
            sampling_refused: failure::refuses_sampling(status.as_u16(), &body),
            json_mode_refused: failure::refuses_json_mode(status.as_u16(), &body),
        });
    }

    let body: Value = resp.json().await.map_err(|e| ProviderError {
        retry_after_ms: None,
        quota_scope_brand: false,
        is_rate_limit: false,
        message: format!("{brand_slug} invalid JSON response: {}", e.without_url()),
        reason: FailureReason::InvalidResponse,
        sampling_refused: false,
        json_mode_refused: None,
    })?;

    if proviz_elekto_core::decision_models::uses_systemone(
        brand_slug,
        payload["model"].as_str().unwrap_or_default(),
    ) {
        let mut parsed = systemone::parse_wire(brand_slug, &body, payload)?;
        parsed.remaining_requests = remaining_requests;
        parsed.remaining_tokens = remaining_tokens;
        return Ok(parsed);
    }
    let message = &body["choices"][0]["message"];
    let finish_reason = normalize_finish_reason(body["choices"][0]["finish_reason"].as_str());
    let text = content_text(&message["content"]);
    let tool_calls = match &message["tool_calls"] {
        Value::Null => None,
        v => Some(v.clone()),
    };
    let usage = &body["usage"];
    let prompt_tokens = usage["prompt_tokens"].as_u64().unwrap_or(0);
    let completion_tokens = usage["completion_tokens"].as_u64().unwrap_or(0);
    // Prompt-cache hits: `usage.prompt_tokens_details.cached_tokens` is the OpenAI/Nous shape;
    // `usage.prompt_cache_hit_tokens` is DeepSeek's first-party field. Either can be present; take
    // whichever is set, clamped to the prompt total so a provider over-report can't underflow the
    // full-price count downstream.
    let cached_tokens = usage["prompt_tokens_details"]["cached_tokens"]
        .as_u64()
        .or_else(|| usage["prompt_cache_hit_tokens"].as_u64())
        .unwrap_or(0)
        .min(prompt_tokens);
    // OpenRouter (and any other aggregator that routes to a variable-priced upstream) returns the
    // real, request-specific cost in `usage.cost` — the catalog's static price can't capture which
    // sub-provider actually served this call, so prefer this when present. OrcaRouter reports the
    // same figure as `usage.cost_usd` (gated on the `X-OrcaRouter-Include-Cost` request header we
    // send for that brand) and, on top of that, tiers pricing by prompt length — so its real cost
    // can differ from the base-tier catalog price even for a fixed model.
    //
    // Nous Portal is the exception: its `usage.cost` is rounded to one significant figure and
    // floors at `5e-05`, returning the *same* value for a 200-token call and a 7000-token call
    // (verified live) — useless as a per-request figure. Nous is flat-rate (one price per model
    // in its `/models` catalog, no upstream routing variance), so the catalog computation in
    // `Selector::report_success` — which already discounts `cached_tokens` at
    // `price_cached_input_per_1m` — is exact. Drop the response figure and fall through to it.
    let provider_cost_usd = if brand_slug == "nousportal" {
        None
    } else {
        usage["cost"]
            .as_f64()
            .or_else(|| usage["cost_usd"].as_f64())
    };

    Ok(ParsedCompletion {
        text,
        tool_calls,
        prompt_tokens,
        completion_tokens,
        cached_tokens,
        remaining_requests,
        remaining_tokens,
        provider_cost_usd,
        finish_reason,
        decision_probabilities: None,
    })
}

/// One vocabulary for every OpenAI-compatible provider. Most send `"length"` on a truncated
/// answer; some send `"max_tokens"` (Anthropic-style) or `"model_length"` (Mistral when the
/// context window, not `max_tokens`, cut it). Callers only need to recognise `"length"`.
fn normalize_finish_reason(raw: Option<&str>) -> Option<String> {
    let r = raw?.trim();
    if r.is_empty() {
        return None;
    }
    Some(match r.to_ascii_lowercase().as_str() {
        "length" | "max_tokens" | "model_length" | "max_output_tokens" => "length".into(),
        "stop" | "end_turn" | "eos" | "stop_sequence" => "stop".into(),
        "tool_calls" | "function_call" | "tool_use" => "tool_calls".into(),
        other => other.to_string(),
    })
}

/// Read provider rate-limit headers. Mirrors the key list in the Python client's
/// `_extract_provider_limits` so groq/mistral/openai/anthropic variants are all handled.
fn extract_remaining(headers: &reqwest::header::HeaderMap) -> (Option<u32>, Option<u64>) {
    fn parse(headers: &reqwest::header::HeaderMap, keys: &[&str]) -> Option<u64> {
        for key in keys {
            if let Some(val) = headers.get(*key) {
                if let Ok(s) = val.to_str() {
                    if let Ok(n) = s.trim().parse::<u64>() {
                        return Some(n);
                    }
                }
            }
        }
        None
    }
    let remaining_requests = parse(
        headers,
        &[
            "x-ratelimit-remaining-requests",
            "ratelimit-remaining-requests",
            "x-ratelimit-remaining-req-minute",
            "anthropic-ratelimit-requests-remaining",
        ],
    )
    .map(|v| v as u32);
    let remaining_tokens = parse(
        headers,
        &[
            "x-ratelimit-remaining-tokens",
            "ratelimit-remaining-tokens",
            "x-ratelimit-remaining-tokens-minute",
            "anthropic-ratelimit-tokens-remaining",
        ],
    );
    (remaining_requests, remaining_tokens)
}

#[allow(clippy::too_many_arguments)]
async fn report(
    state: &Arc<AppState>,
    candidate: &ModelCandidate,
    outcome: ReportOutcome,
    error_type: RateLimitErrorType,
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    cached_tokens: Option<u64>,
    remaining_requests: Option<u32>,
    remaining_tokens: Option<u64>,
    provider_cost_usd: Option<f64>,
    response_time_ms: Option<u32>,
) -> Option<f64> {
    let report_req = ReportRequest {
        quota_scope_brand: false,
        retry_after_ms: None,
        model_id: candidate.model_id,
        outcome,
        error_type: Some(error_type),
        estimated_tokens: Some(candidate.estimated_tokens),
        actual_tokens: None,
        prompt_tokens,
        completion_tokens,
        cached_tokens,
        remaining_requests,
        remaining_tokens,
        limit_requests: None,
        limit_tokens: None,
        sync_limits: false,
        brand_key_id: candidate.brand_key_id,
        actual_cost_usd: provider_cost_usd,
        response_time_ms,
    };
    let sel = state.selector.clone();
    tokio::task::spawn_blocking(move || apply_report(&sel, report_req))
        .await
        .expect("report task panicked")
}

fn compute_cost(
    price_in: Option<f64>,
    price_out: Option<f64>,
    price_cached_in: Option<f64>,
    prompt_tokens: u64,
    completion_tokens: u64,
    cached_tokens: u64,
) -> Option<f64> {
    if price_in.is_none() && price_out.is_none() {
        return None;
    }
    let full_rate = price_in.unwrap_or(0.0);
    let cached = cached_tokens.min(prompt_tokens);
    let uncached = prompt_tokens - cached;
    // Cached input tokens bill at the discounted rate when the model quotes one; otherwise they
    // fall back to the full input rate, so this is a no-op for providers without a cached price.
    let cached_rate = price_cached_in.unwrap_or(full_rate);
    Some(
        (full_rate * uncached as f64
            + cached_rate * cached as f64
            + price_out.unwrap_or(0.0) * completion_tokens as f64)
            / 1_000_000.0,
    )
}

#[cfg(test)]
mod payload_tests {
    use super::*;

    fn base_request() -> CompleteRequest {
        CompleteRequest {
            max_latency_ms: None,
            max_latency_ratio: None,
            pin_wait: false,
            step: "detector".into(),
            estimated_tokens: 1000,
            requires_fn_call: false,
            requires_json_mode: false,
            quality_min: 0.0,
            exclude_ids: vec![],
            categories: vec![],
            languages: vec![],
            group_id: None,
            group_name: None,
            max_wait_ms: None,
            require_no_training: false,
            cost_weight: None,
            latency_weight: None,
            quality_weight: None,
            pin_model: None,
            messages: vec![ChatMessage {
                role: "user".into(),
                content: "hi".into(),
                tool_calls: None,
                tool_call_id: None,
            }],
            temperature: None,
            max_tokens: None,
            response_format: None,
            reasoning_effort: None,
            tools: None,
            tool_choice: None,
            timeout_secs: None,
            request_id: None,
        }
    }

    /// `requires_json_mode` alone asks the provider for a JSON object; a caller's own format, tools
    /// or a conversation that never says "JSON" leave the request as it was.
    #[test]
    fn json_mode_without_a_format_asks_for_a_json_object() {
        let mut req = base_request();
        req.requires_json_mode = true;
        assert!(req
            .payload("m", "groq", None)
            .get("response_format")
            .is_none());
        req.messages[0].content = "Return only JSON: {\"verdict\": \"...\"}".into();
        let sent = |r: &CompleteRequest| r.payload("m", "groq", None)["response_format"].clone();
        assert_eq!(sent(&req), json!({ "type": "json_object" }));
        req.tools = Some(vec![]);
        assert_eq!(sent(&req), Value::Null);
        req.tools = None;
        let schema = json!({ "type": "json_schema", "json_schema": { "name": "v" } });
        req.response_format = Some(schema.clone());
        assert_eq!(sent(&req), schema);
        req.response_format = None;
        req.requires_json_mode = false;
        assert_eq!(sent(&req), Value::Null);
    }

    #[test]
    fn openrouter_without_reasoning_effort_disables_reasoning() {
        let req = base_request();
        let payload = req.payload("deepseek/deepseek-v4-flash-0731", "openrouter", None);
        assert_eq!(payload["reasoning"], json!({ "enabled": false }));
    }

    /// A model with an explicit, curated `reasoning_effort_value` (graded reasoning, not fully
    /// off) must keep that choice - the brand-wide disable must not silently override it.
    #[test]
    fn openrouter_with_explicit_reasoning_effort_is_not_overridden() {
        let req = base_request();
        let payload = req.payload("some/graded-reasoning-model", "openrouter", Some("low"));
        assert_eq!(payload["reasoning_effort"], json!("low"));
        assert!(payload.get("reasoning").is_none());
    }

    /// Non-OpenRouter brands never see the OpenRouter-specific `reasoning` field.
    #[test]
    fn non_openrouter_brand_gets_no_reasoning_field() {
        let req = base_request();
        let payload = req.payload("some-model", "groq", None);
        assert!(payload.get("reasoning").is_none());
    }

    /// OrcaRouter has no `reasoning: {enabled: false}` — it gets the OpenAI-shape
    /// `reasoning_effort: "minimal"` instead, and never the unified `reasoning` object.
    #[test]
    fn orcarouter_without_reasoning_effort_requests_minimal() {
        let req = base_request();
        let payload = req.payload("qwen/qwen3.7-flash", "orcarouter", None);
        assert_eq!(payload["reasoning_effort"], json!("minimal"));
        assert!(payload.get("reasoning").is_none());
    }

    /// A curated graded `reasoning_effort_value` on an OrcaRouter candidate is preserved.
    #[test]
    fn orcarouter_with_explicit_reasoning_effort_is_not_overridden() {
        let req = base_request();
        let payload = req.payload("some/graded-model", "orcarouter", Some("high"));
        assert_eq!(payload["reasoning_effort"], json!("high"));
    }

    /// The OpenRouter-only `provider` block must not leak onto OrcaRouter (no such field there —
    /// its routing/fallback mechanism is `extra_body.models`).
    #[test]
    fn orcarouter_gets_no_provider_block() {
        let req = CompleteRequest {
            require_no_training: true,
            cost_weight: Some(0.9),
            ..base_request()
        };
        let payload = req.payload("some-model", "orcarouter", None);
        assert!(payload.get("provider").is_none());
    }

    /// Nous Portal shares OpenRouter's request schema — its DeepSeek models default reasoning ON,
    /// so the same brand-gated disable must fire (verified against the live API).
    #[test]
    fn nousportal_without_reasoning_effort_disables_reasoning() {
        let req = base_request();
        let payload = req.payload("deepseek/deepseek-v4-flash", "nousportal", None);
        assert_eq!(payload["reasoning"], json!({ "enabled": false }));
    }

    /// A Nous candidate with a curated `reasoning_effort_value` keeps it (same as OpenRouter).
    #[test]
    fn nousportal_with_explicit_reasoning_effort_is_not_overridden() {
        let req = base_request();
        let payload = req.payload("some/graded-model", "nousportal", Some("low"));
        assert_eq!(payload["reasoning_effort"], json!("low"));
        assert!(payload.get("reasoning").is_none());
    }

    /// DeepSeek first-party: `thinking: {type: "disabled"}` is sent unconditionally (its
    /// `reasoning_effort: "none"` alone isn't a reliable hard-disable on large prompts).
    #[test]
    fn deepseek_brand_gets_thinking_disabled() {
        let req = base_request();
        let payload = req.payload("deepseek-v4-flash", "deepseek", Some("none"));
        assert_eq!(payload["thinking"], json!({ "type": "disabled" }));
        assert_eq!(payload["reasoning_effort"], json!("none"));
    }

    #[test]
    fn non_deepseek_brand_gets_no_thinking_field() {
        let req = base_request();
        let payload = req.payload("some-model", "groq", None);
        assert!(payload.get("thinking").is_none());
    }

    /// The OpenRouter-only `provider.sort` / ZDR block must NOT leak onto Nous Portal — sending an
    /// unrecognised `provider`-shaped field to a provider that doesn't expect it is a live risk.
    #[test]
    fn nousportal_gets_no_provider_routing_block() {
        let req = CompleteRequest {
            cost_weight: Some(0.5),
            latency_weight: Some(0.1),
            require_no_training: true,
            ..base_request()
        };
        let payload = req.payload("deepseek/deepseek-v4-flash", "nousportal", None);
        assert!(payload.get("provider").is_none());
    }

    #[test]
    fn compute_cost_discounts_cached_input() {
        // 1000 prompt tokens, 600 of them cache hits; input $1/M, cached $0.1/M, output $2/M.
        // (400 * 1.0 + 600 * 0.1 + 200 * 2.0) / 1e6 = (400 + 60 + 400) / 1e6 = 8.6e-4
        let c = compute_cost(Some(1.0), Some(2.0), Some(0.1), 1000, 200, 600).unwrap();
        assert!((c - 8.6e-4).abs() < 1e-12, "got {c}");
    }

    #[test]
    fn compute_cost_no_cached_price_falls_back_to_full_rate() {
        // No cached rate quoted → the 600 "cached" tokens still bill at the full input rate,
        // identical to the pre-cache behaviour: (1000 * 1.0 + 200 * 2.0) / 1e6.
        let c = compute_cost(Some(1.0), Some(2.0), None, 1000, 200, 600).unwrap();
        assert!((c - 1.4e-3).abs() < 1e-12, "got {c}");
    }

    #[test]
    fn compute_cost_clamps_overreported_cached_tokens() {
        // Provider claims more cache hits than prompt tokens — clamp to 100, never underflow.
        // (0 * 1.0 + 100 * 0.1 + 0 * 2.0) / 1e6 = 1.0e-5
        let c = compute_cost(Some(1.0), Some(2.0), Some(0.1), 100, 0, 999).unwrap();
        assert!((c - 1.0e-5).abs() < 1e-15, "got {c}");
    }

    #[test]
    fn latency_weight_higher_sorts_openrouter_by_latency() {
        let req = CompleteRequest {
            cost_weight: Some(0.2),
            latency_weight: Some(0.5),
            ..base_request()
        };
        let payload = req.payload("some-model", "openrouter", None);
        assert_eq!(payload["provider"]["sort"], json!("latency"));
    }

    #[test]
    fn cost_weight_higher_sorts_openrouter_by_price() {
        let req = CompleteRequest {
            cost_weight: Some(0.7),
            latency_weight: Some(0.1),
            ..base_request()
        };
        let payload = req.payload("some-model", "openrouter", None);
        assert_eq!(payload["provider"]["sort"], json!("price"));
    }

    /// A tie (or both unset) leaves `sort` unset entirely - OpenRouter's own default balancing
    /// applies rather than proviz guessing a preference the caller never expressed.
    #[test]
    fn equal_weights_leave_openrouter_sort_unset() {
        let req = CompleteRequest {
            cost_weight: Some(0.4),
            latency_weight: Some(0.4),
            ..base_request()
        };
        let payload = req.payload("some-model", "openrouter", None);
        assert!(payload.get("provider").is_none());
    }

    /// Weights never touch a non-OpenRouter brand's payload - there's no such field to send.
    #[test]
    fn weights_have_no_effect_on_non_openrouter_brand() {
        let req = CompleteRequest {
            cost_weight: Some(0.9),
            latency_weight: Some(0.9),
            ..base_request()
        };
        let payload = req.payload("some-model", "groq", None);
        assert!(payload.get("provider").is_none());
    }

    /// require_no_training alone (no weights set) preserves the endpoint's prior behavior from
    /// before cost_weight/latency_weight existed: still asks OpenRouter for "latency", since its
    /// own docs say the unset-sort default load-balances "prioritizing price".
    #[test]
    fn require_no_training_alone_still_defaults_openrouter_sort_to_latency() {
        let req = CompleteRequest {
            require_no_training: true,
            ..base_request()
        };
        let payload = req.payload("some-model", "openrouter", None);
        assert_eq!(
            payload["provider"],
            json!({ "data_collection": "deny", "zdr": true, "sort": "latency" })
        );
    }

    /// A weight preference combines with require_no_training's privacy fields in the same
    /// object, and wins over its "latency" default.
    #[test]
    fn cost_weight_overrides_require_no_trainings_default_sort() {
        let req = CompleteRequest {
            require_no_training: true,
            cost_weight: Some(0.6),
            ..base_request()
        };
        let payload = req.payload("some-model", "openrouter", None);
        assert_eq!(
            payload["provider"],
            json!({ "data_collection": "deny", "zdr": true, "sort": "price" })
        );
    }

    #[test]
    fn resolve_chat_url_expands_env_placeholder_in_base_url() {
        std::env::set_var("PROVIZ_TEST_IM_PRODUCT", "acct-XXXX");
        let url = resolve_chat_url(
            "infomaniak",
            &Some(
                "https://api.infomaniak.com/2/ai/${PROVIZ_TEST_IM_PRODUCT}/openai/v1".to_string(),
            ),
            &Some("/chat/completions".to_string()),
        );
        assert_eq!(
            url.as_deref(),
            Some("https://api.infomaniak.com/2/ai/acct-XXXX/openai/v1/chat/completions")
        );
        std::env::remove_var("PROVIZ_TEST_IM_PRODUCT");
    }
}

#[cfg(test)]
mod finish_reason_tests {
    use super::normalize_finish_reason as n;

    #[test]
    fn truncation_spellings_all_become_length() {
        for raw in [
            "length",
            "LENGTH",
            "max_tokens",
            "model_length",
            "max_output_tokens",
        ] {
            assert_eq!(n(Some(raw)).as_deref(), Some("length"), "{raw}");
        }
    }

    #[test]
    fn complete_answers_become_stop_and_unknowns_pass_through() {
        assert_eq!(n(Some("stop")).as_deref(), Some("stop"));
        assert_eq!(n(Some("end_turn")).as_deref(), Some("stop"));
        assert_eq!(n(Some("tool_use")).as_deref(), Some("tool_calls"));
        assert_eq!(n(Some("content_filter")).as_deref(), Some("content_filter"));
        assert_eq!(n(Some("  ")), None);
        assert_eq!(n(None), None);
    }
}

/// `message.content` is a string for most providers; reasoning models (Mistral Large 4,
/// Magistral) return an array of chunks `[{"type":"thinking",...},{"type":"text","text":...}]`.
/// Only `text` chunks are the answer; reasoning chunks are dropped.
fn content_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(chunks) => chunks
            .iter()
            .filter(|c| c["type"].as_str().is_none_or(|t| t == "text"))
            .filter_map(|c| c["text"].as_str().or_else(|| c.as_str()))
            .collect(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod sampling_tests {
    use super::strip_sampling;
    use serde_json::json;

    #[test]
    fn strips_temperature_and_top_p_only() {
        let mut p = json!({"model": "m", "temperature": 0.0, "top_p": 1, "max_tokens": 5});
        assert!(strip_sampling(&mut p));
        assert_eq!(p, json!({"model": "m", "max_tokens": 5}));
        assert!(!strip_sampling(&mut p));
    }
}

#[cfg(test)]
mod content_text_tests {
    use super::content_text;
    use serde_json::json;

    #[test]
    fn string_and_chunked_content() {
        assert_eq!(content_text(&json!("{\"ok\": true}")), "{\"ok\": true}");
        let chunked = json!([
            {"type": "thinking", "thinking": [{"type": "text", "text": "reasoning..."}]},
            {"type": "text", "text": "{\"ok\": "},
            {"type": "text", "text": "true}"}
        ]);
        assert_eq!(content_text(&chunked), "{\"ok\": true}");
        assert_eq!(content_text(&json!(null)), "");
    }
}
