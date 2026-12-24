# HTTP API Reference

ProvizElekto exposes a local HTTP server. Any language can use it.

## Port handshake

The server binds to an OS-assigned ephemeral port by default (no port conflicts). After binding, it prints exactly one line to **stdout** before any other output:

```
PROVIZ_PORT=43912
```

All logs go to **stderr**. Clients must read this line to discover the port.

To force a specific port, set `PROVIZ_PORT=63130` (env) or pass `--port 63130` (CLI). The handshake line is still printed — clients always read it.

**Spawning from any language:**
```
start: proviz-server --port 0 [--storage ...] [--db-path ...]
read stdout line 1 → "PROVIZ_PORT=<n>"
parse port → use http://localhost:<n>/...
```

## `POST /select`

```json
{
  "step": "verdict",
  "estimated_tokens": 2500,
  "requires_fn_call": false,
  "requires_json_mode": true,
  "quality_min": 0.6,
  "exclude_ids": [],
  "group_name": "fast-chat"
}
```

| Field | Required | Description |
|-------|----------|-------------|
| `step` | yes | Routing step name (used for error messages; rules are bypassed when group is set) |
| `estimated_tokens` | yes | Estimated input token count |
| `requires_fn_call` | no | Must support function calling |
| `requires_json_mode` | no | Must support JSON mode |
| `quality_min` | no | Minimum quality score (0.0 = no filter) |
| `exclude_ids` | no | Model UUIDs to skip (already-tried list) |
| `categories` | no | Restrict to specific model categories |
| `group_id` | no | Restrict candidates to this group (UUID). Takes priority over rules. |
| `group_name` | no | Restrict candidates to this group (slug). Takes priority over rules. |
| `require_no_training` | no | Only models the source explicitly confirms don't train on submitted data (`trains_on_data == false`) — an unknown status is excluded too, not treated as safe. See [Catalog Setup](catalog-setup.md#not-training-on-your-data-require_no_training). |

Response `200`:
```json
{
  "model_id": "b3f1...",
  "brand_slug": "groq",
  "model_slug": "llama-3.3-70b-versatile",
  "api_key_env": "GROQ_API_KEY",
  "base_url": null,
  "max_context_tokens": 128000,
  "supports_function_calling": true,
  "supports_json_mode": true,
  "reasoning_effort_value": null,
  "estimated_input_cost_usd": 0.00148,
  "estimated_tokens": 2500
}
```

`reasoning_effort_value` is the exact `reasoning_effort` literal `/complete` will send to the provider for this model (e.g. `"low"`, `"none"`), or `null` if it never sends the param — either because the model doesn't accept one, or because no confirmed-working value has been recorded for it yet. It's not a capability flag: acceptance of a value by the provider isn't the same as it being effective, so this stores the one literal known to actually work, not just "any value is accepted."

`estimated_tokens` echoes the value from the request. Echo it back in `/report` so the
server can release the in-flight reservation and keep quota windows accurate.

Response `409` (all candidates exhausted):
```json
{ "error": "all_models_exhausted", "step": "verdict", "tried": 3 }
```

## `POST /report`

```json
{
  "model_id": "b3f1...",
  "outcome": "success",
  "estimated_tokens": 2500,
  "actual_tokens": 1843,
  "remaining_requests": 47,
  "remaining_tokens": 82340
}
```

| Field | Required | Description |
|-------|----------|-------------|
| `model_id` | yes | UUID from `/select` response |
| `outcome` | yes | `success` \| `rate_limit` \| `error` |
| `error_type` | for `rate_limit`/`error` | `tpm` \| `rpm` \| `tpd` \| `auth` \| `timeout` \| `parse` \| `other` |
| `estimated_tokens` | recommended | Echo of `ModelCandidate.estimated_tokens` — releases the in-flight reservation |
| `actual_tokens` | optional | Real token count from provider — improves TPM window accuracy |
| `remaining_requests` | optional | Value of `x-ratelimit-remaining-requests` (or `anthropic-ratelimit-requests-remaining`) from the provider response. Anchors the RPM window floor to provider reality. |
| `remaining_tokens` | optional | Value of `x-ratelimit-remaining-tokens` (or `anthropic-ratelimit-tokens-remaining`) from the provider response. Anchors the TPM window floor to provider reality. |

All fields except `model_id` and `outcome` are optional for backward compatibility. `remaining_requests`/`remaining_tokens` should be sent on every `success` outcome when the provider includes rate-limit headers — they prevent internal window estimates from drifting below what the provider actually sees, reducing unnecessary over-booking.

## `POST /complete`

Does **select + provider call + report in one round-trip**. The server picks a model, calls the provider's OpenAI-compatible `/chat/completions`, reports usage back to the selector internally, and returns the parsed result. Callers need no litellm or provider SDK.

```json
{
  "step": "verdict",
  "estimated_tokens": 2500,
  "requires_json_mode": true,
  "messages": [
    { "role": "user", "content": "Summarize this document..." }
  ],
  "temperature": 0.2,
  "max_tokens": 512,
  "response_format": { "type": "json_object" }
}
```

| Field | Required | Description |
|-------|----------|-------------|
| `step` | yes | Routing step name |
| `messages` | yes | `[{role, content}]` chat messages |
| `estimated_tokens` | no | Estimated input tokens (default `1000`) |
| `requires_fn_call` / `requires_json_mode` / `quality_min` / `exclude_ids` / `categories` / `group_id` / `group_name` / `max_wait_ms` | no | Same selection fields as `/select` |
| `temperature` | no | Sampling temperature (pass-through) |
| `max_tokens` | no | Max output tokens (pass-through) |
| `response_format` | no | Pass-through, e.g. `{"type":"json_object"}` |
| `reasoning_effort` | ignored | Accepted for backward compatibility but not used — the server determines the `reasoning_effort` value to send (if any) from the selected model's `reasoning_effort_value`, since only the server knows which model was picked (selection happens atomically inside this same round-trip) |
| `tools` / `tool_choice` | no | Forwarded to the provider; returned `tool_calls` are **not** executed — the caller drives the loop |
| `timeout_secs` | no | Per-call provider HTTP timeout (default `120`) |

Response `200`:
```json
{
  "text": "{\"verdict\": \"...\"}",
  "tool_calls": null,
  "model": "llama-3.3-70b-versatile",
  "brand": "groq",
  "prompt_tokens": 2487,
  "completion_tokens": 312,
  "cost_usd": 0.00031
}
```

On provider HTTP error/timeout the server reports the failure, excludes that model, and re-selects the next-best candidate (up to 4 attempts). If all fail it returns `502 { "error": "all_providers_failed", "detail": "..." }`. Selection-time exhaustion returns `409` (same body as `/select`); a missing group returns `404`.

The legacy `/select` + client-side LLM call + `/report` flow stays fully supported and is the right choice when the caller wants to own the provider call. `/complete` is additive.

## `GET /health`

```json
{ "status": "ok", "uptime_secs": 3600 }
```

## `POST /catalog/reload`

Hot-reload catalog from DB without restart.

```json
{ "status": "ok", "models_loaded": 12, "rules_loaded": 28 }
```

## Finite decisions with TypeSafe Jev

`POST /complete` accepts `categories: ["decision"]` and a flat required-object
`response_format.json_schema.schema` with boolean/enum properties. The TypeSafe
adapter translates these to Noul/Choice questions, combines the chat messages into
state, and returns typed JSON as `text`. `decision_probabilities` carries the native
answers and calibration data; it is omitted for chat providers. Unsupported free
text or tool schemas return 422. Ordinary chat calls cannot select decision models.

```json
{ "step": "choose_next_step", "categories": ["decision"], "requires_json_mode": true,
  "messages": [{"role":"system","content":"Choose whether to follow the cited report."},
               {"role":"user","content":"The article cites an official report."}],
  "response_format": {"type":"json_schema","json_schema":{"name":"next_step", "strict":true,
    "schema":{"type":"object","additionalProperties":false,
      "properties":{"next_step":{"type":"string","enum":["FOLLOW","STOP"]}},
      "required":["next_step"]}}}}
```

Set `TYPESAFE_API_KEY`, seed `providers/typesafe` into the existing catalog and reload.
Cloudflare `typesafe/jev` uses this same contract, including native choice confidence
and `decision_probabilities`, through `/ai/run` rather than chat completions. Set
`CLOUDFLARE_API_KEY` and `CLOUDFLARE_ACCOUNT_ID` (legacy `CLOUDFARE_*` aliases
accepted, correct spelling wins), run `proviz providers sync-cloudflare` and reload.
Add that model's UUID to your `jev` group using the Cloudflare brand ID. It is
eligible with `require_no_training=true`; its model page promises zero retention.
Other Cloudflare models have no-training metadata and unknown retention. Chat uses
the account's `/ai/v1/chat/completions`; JSON/tool capabilities vary by model.
See [Cloudflare setup and sync](../README.md#cloudflare-workers-ai).

Jev's choices must be supplied by the caller. It cannot synthesize final prose.

## Speed policy (0.24.0)

`/select` adds optional `max_latency_ms`, `max_latency_ratio`,
`estimated_output_tokens`, and `pin_wait` (default false). `/complete` accepts the
same ceilings and pinned-wait option and derives expected output from `max_tokens`.
Request ceilings override their matching group setting. `pin_wait` requires
`max_wait_ms`; waiting retries selection once. See README for fallback semantics.

`/report` adds optional `retry_after_ms` and `quota_scope_brand` (default false).
Set brand scope only for known account/organisation quota failures. Echo the selected
key and token estimate on every outcome; successful reports with prompt/completion
counts and `response_time_ms` update persisted size-aware latency history.

`GET /metrics/models` returns `{window_secs: 300, models: [...]}`. Each model/key row
contains `model_id`, `model`, `brand_key_id`, `in_flight`, `rate_429` (fraction of
successful/429 outcomes over the last five minutes), `learned_rpm`, and
`latency_p50_ms`/`latency_p95_ms` (retained successful samples, null without data).

For `require_no_training=true`, `/complete` may select OpenRouter models with unknown training metadata because the gateway enforces `provider.data_collection="deny"` and `provider.zdr=true` on every outgoing OpenRouter request. `/select` still requires `trains_on_data=false`; other providers keep the same strict metadata filter.

`/complete` returns 409 for selection exhaustion before any provider attempt or transient quota exhaustion with a positive retry delay. If a provider fails and exhausting the remaining candidates ends the call, it returns 502 `all_providers_failed` with the last provider error in `detail`.
