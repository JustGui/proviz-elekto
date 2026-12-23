# ProvizElekto

Smart LLM model router. Picks the best model for each call based on context size, rate limits, and capabilities — and retries automatically on failure.

```
Your app → pz.call(step, fn)               → CallResult
           pz.call_litellm(step, messages) → CallResult
                    ↕  (automatic)
           select → LLM call → report → retry on failure
                    ↕
              proviz-server (Rust)
          rate-limit state · catalog
```

**Key difference from LiteLLM fallback:** LiteLLM retries *after* failure. ProvizElekto picks the right model *before* the call — skipping models that are rate-limited or near their quota, can't fit the context, or lack required capabilities — then retries with the next eligible model automatically.

### Two roles depending on the path

In the **regular flow**, the server is a pure router — it picks the model and returns credentials; your code makes the actual LLM call.

In the **synchronous `/complete` flow**, the server is the caller — it selects, calls the provider, and reports, all in one round-trip — so your code needs no litellm or provider SDK.

In the **batch flow**, the server becomes the caller:

```
# Regular: YOUR code calls the LLM
Your app → POST /select → ModelCandidate → your code → Mistral/OpenAI/...
                                                ↓
                                        POST /report

# Synchronous: the SERVER calls the provider for you
Your app → POST /complete → server selects + calls provider + reports → {text, usage, cost}

# Batch: the SERVER calls Mistral on your behalf
Worker A ──┐
Worker B ──┤ POST /batch/submit → server accumulates over window_secs
Worker C ──┘
                    ↓ server → POST Mistral /v1/batch/jobs (50% discount)
                    ↓ server polls until complete
Worker A ──┐
Worker B ──┤ GET /batch/result/{id} → response
Worker C ──┘
```

The batch path pools requests from all workers into a single Mistral job — the only way to qualify for Mistral's 50% batch discount. No individual worker can do this on its own, so the server acts as the aggregation point and makes the Mistral call itself.

**Deployment note:** when using batch, the server process (including Docker) must have the Mistral API key env vars set. In the regular flow, API keys only need to be present in the caller's environment.

## Features

- **Context-aware selection** - don't waste a 128k model on a 1k prompt
- **Proactive quota tracking** - sliding-window counters (RPM/TPM/RPD/TPD) plus atomic in-flight reservations; avoids over-booking before any 429 fires
- **Provider-anchored windows** - every successful call forwards `x-ratelimit-remaining-*` headers back to the server; the window floor is clamped to provider reality so internal estimates can't drift below what the provider actually sees
- **Scored selection** - multi-component scoring: fast headroom (RPS/RPM/TPM, 25%), daily budget (RPD/TPD, 20%), quality (20%), cost (15%), latency (10%), traffic balance (10%). Over-quota models stay eligible with lower scores — `AllModelsExhausted` only fires when every model is in reactive 429 cooldown.
- **Tunable weights** - override the cost/latency/quality weights above per request (`cost_weight`/`latency_weight`/`quality_weight` on `/select` and `/complete`) or once per group (`proviz group set-weights`); omitting them reproduces the built-in weights exactly, and no model is ever hard-excluded by a weight the way a hard filter would.
- **Measured per-step quality** - `POST /catalog/step-quality` lets a caller push a real, task-specific quality score (e.g. a benchmark pass-rate) for a `(model, step)` pair, checked before the model's hand-curated global `quality_score`.
- **OpenRouter provider routing** - when the selected model routes through OpenRouter, the same `cost_weight`/`latency_weight` also steers OpenRouter's own upstream-provider choice (`provider.sort: "price"|"latency"`) - the bias applies at both routing levels, not just proviz's own model selection.
- **Aggregator auto-sync** - OpenRouter, Requesty, **Nous Portal**, **OrcaRouter** and **TokenHub** each aggregate hundreds of models with drifting pricing; their `models.json` is machine-generated (once at startup, then hourly). `proviz providers sync-<name> --dry-run` to review the mapping. OrcaRouter's `/v1/models` omits capability flags and cache pricing, so each newly-seen model is additionally scraped once from its SEO detail page (`PROVIZ_ORCAROUTER_ENRICH_MAX` per run, fail-soft); its real per-request cost comes back as `usage.cost_usd` when `/complete` sends the `X-OrcaRouter-Include-Cost` header, and it gets `reasoning_effort: "minimal"` by default since it has no reasoning-off switch. TokenHub's authenticated `/v1/models` returns only model ids, so each model's pricing (one-api-style `model_ratio` × $2/1M), context and capabilities is scraped from its server-rendered detail page; known models are carried forward untouched, `proviz providers sync-tokenhub --refresh` re-scrapes everything. Its real per-request cost comes back as `usage.cost` (handled generically, no brand-specific code).
- **Cached-input pricing** - providers that keep a warm prompt-cache (DeepSeek, Nous Portal, OpenAI, Anthropic) bill cache-hit input tokens at a steep discount and report the hit count in the response. `Model.price_cached_input_per_1m` (auto-filled from Nous's `pricing.input_cache_read`, hand-curated elsewhere) makes cost accounting reflect it; `/complete` parses `usage.prompt_tokens_details.cached_tokens` (or DeepSeek's `prompt_cache_hit_tokens`) and echoes it on the response. `None` = no distinct rate, cost is byte-identical to before.
- **Prompt-cache stickiness** - `proviz group set-sticky --slug <g> --enabled` makes the selector nudge consecutive calls for that group toward the model that served the last one, so a large repeated prompt prefix stays cache-warm. A bounded bonus that yields to heatroom: it can't keep a rate-limited or headroom-drained model winning, so rotation under load is unaffected. In a sticky group the `cost` score also blends toward the cached input rate (repeat calls hit the cache), favouring cache-capable models.
- **Traffic shaping** - per-brand `traffic_weight` steers load proportionally across providers in a 5-minute rolling window; under-served brands get a higher score on the traffic component
- **Capability filtering** - hard requirements for function calling, JSON mode
- **Language filtering** - restrict selection to models declared to support a given language (ISO 639-1), so you never call a model in the wrong language
- **Quality floor** - reject models below a quality threshold per step
- **Model groups** - define named pools of models (e.g. `"fast-chat"`, `"coding-tier1"`) and restrict selection to that pool
- **Your keys, your models** - curated catalog, no vendor proxy
- **Zero-infra** - `pip install proviz-elekto` auto-starts the Rust server as a subprocess
- **Any language** - HTTP API, not a library binding
- **Pluggable storage** - SQLite (default) or PostgreSQL

## Selecting for speed

Enable ceilings on RTFC's latency-sensitive groups after benchmarking their models:

```bash
proviz group set-latency --slug worker --max-latency-ratio 2 --max-latency-ms 5000
proviz model set-cap --slug dedicated-model --max-in-flight 4
# Reload the running gateway after CLI catalog edits:
curl -X POST http://localhost:63130/catalog/reload
```

`max_latency_ms` and `max_latency_ratio` are nullable group settings. Requests to
`/select` or `/complete` can override either. Both ceilings must pass when both are
set. The ratio compares against the fastest structurally eligible member, including
members temporarily busy, rate-limited or excluded during a provider retry. This
keeps overflow on fast alternatives. Unknown latency is excluded when a measured
alternative passes. If no available candidate passes, the router picks the fastest
available candidate and emits a warning; it never bypasses a concurrency cap or
cooldown. Sticky bonuses and traffic balancing operate only inside the surviving
pool. Groups without ceilings retain their scoring behavior.

For groups/requests with a ceiling, prediction uses recent successful calls for each `(model, API key)`: nonnegative
fixed overhead + input processing time per 1,000 tokens + output generation time.
`/complete` uses `estimated_tokens` and `max_tokens`; split-flow callers should send
`estimated_output_tokens`. Omitted output budgets use the observed mean. Initial
predictions fall back to catalog `avg_latency_ms`. Up to 128 token-count/elapsed-time
samples are persisted in `pz_latency_history`, weighted with a one-day half-life and 0.8 decay per subsequent call,
and ignored after seven days. These are call timings, not measured streaming TTFT.
Failures and instant quota rejections do not enter this regression.

`Model.max_in_flight` caps concurrent calls **per model and API key**, atomically.
A capped model with both input/output token prices explicitly `0` is treated as
prepaid capacity and preferred within the latency-admissible pool. Serverless
members serve overflow. Caps can also be set in `providers/<brand>/models.json` or
model imports; catalog refresh preserves an existing cap when JSON omits it. Omit `--max-in-flight` on `set-cap` to clear it; `set-latency --clear`
clears both group ceilings. Split-flow callers must report every selected call
(including errors), echoing `brand_key_id` and `estimated_tokens`. Server-managed
calls release slots on success, failure and cancellation. Caps are per gateway
process; multiple replicas do not share reservations.

For unknown declared rate limits, a 429 starts a learned RPM ceiling based on
observed traffic, halves it on subsequent rejections, and grows it by at most one
request per successful minute. Learned exhaustion spills to another candidate.
Provider-reported ceilings and declared limits take precedence. Learning/cooldowns
are local to the running gateway. Known `INSUFFICIENT QUOTA` errors block sibling
models on the same brand/key (the whole brand for legacy single-key brands).
`Retry-After` supports seconds and HTTP dates; split-flow reports can send
`retry_after_ms` and `quota_scope_brand`.

Use `RUST_LOG=proviz_elekto_core=debug` for candidate score components and exclusion
reasons. `GET /metrics/models` (Python: `pz.model_metrics()`) returns per-model/key
in-flight counts, a five-minute 429 fraction, learned RPM, and p50/p95 elapsed times
from retained successful samples. Percentiles describe completed calls, not
size-normalized predictions.

`GET /metrics` is a Prometheus scrape endpoint with
`proviz_provider_calls_total{brand,model,step,group,outcome}`,
`proviz_provider_failures_total{brand,model,step,group,reason}` and
`proviz_complete_requests_total{step,group,result}`. A failed upstream call is classified as
`credits_exhausted` (HTTP 402 or billing wording), `quota`, `rate_limited`, `auth`,
`bad_request`, `timeout`, `server`, `network`, `invalid_response` or `config`. The same reason
appears as `reason` on `all_providers_failed` (502) and `all_models_exhausted` (409) bodies.
Error `detail` carries only brand, status, reason and a token-shaped provider code: provider
bodies can echo customer input and never leave the gateway. `credits_exhausted` backs the whole
key off for the account-scoped cooldown, since every model behind an empty balance fails alike.

Pinned benchmark calls fail fast by default, even with `max_wait_ms`. Enable
`pin_wait: true` plus `max_wait_ms` to wait once when the retry hint fits the budget.

```python
result = pz.complete("attempt_1", messages, group_name="worker",
                     max_tokens=500, max_latency_ratio=2.0)
```

## Installation

ProvizElekto consists of a Rust server and various clients.

```bash
pip install proviz-elekto          # core only
pip install proviz-elekto[litellm] # + built-in LiteLLM integration
```

The `proviz-server` binary is bundled in the wheel.

CLI tool (`proviz`) is also included:

```bash
proviz --help
```

## Documentation

- [Catalog Setup](docs/catalog-setup.md) — Seeding brands/models, adding rules, model groups
- [Selection Algorithm](docs/selection-algorithm.md) — Scoring, headroom, priority, quality scores, retry hints
- [HTTP API Reference](docs/http-api.md) — `/select`, `/report`, `/complete`, `/health`, `/catalog/reload`
- [Deployment & Docker](docs/deployment.md) — Running the server, env vars, Docker, building from source
- [Data Model](docs/data-model.md) — Table schemas for all `pz_*` tables

## Quickstart

### With LiteLLM (recommended)

```python
from proviz_elekto import ProvizElekto

pz = ProvizElekto(db_path="./proviz.db")
# or PostgreSQL: pz = ProvizElekto(database_url=os.environ["DATABASE_URL"])

result = pz.call_litellm(
    step="verdict",
    messages=[{"role": "user", "content": "Summarize this document..."}],
    estimated_tokens=2500,
    requires_json_mode=True,
)
print(result.provider, result.candidate.model_slug, result.total_tokens)
# → mistral mistral-small-latest 312
```

`call_litellm()` selects the best available model, calls it, reports the outcome, and retries with the next eligible model on any failure — automatically.

### Without litellm (server-side `/complete`)

The server calls the provider for you — no litellm or provider SDK in your environment. Best for thin/non-Python callers and minimal dependency footprints.

```python
result = pz.complete(
    step="verdict",
    messages=[{"role": "user", "content": "Summarize this document..."}],
    estimated_tokens=2500,
    response_format={"type": "json_object"},
)
print(result.brand, result.model, result.prompt_tokens, result.completion_tokens, result.cost_usd)
# → mistral mistral-small-latest 2487 312 0.00031
```

`complete()` does select + provider call + report in a single round-trip. On provider failure it excludes the model and retries the next-best candidate server-side (up to 4 attempts). Pass `tools=`/`tool_choice=` to get un-executed `tool_calls` back and drive the tool loop yourself. Any OpenAI-compatible provider (groq, mistral, ovh, scaleway, novita, infomaniak, …) works.

> **Infomaniak** embeds an account-specific `product_id` in its API URL. `providers/infomaniak/brand.json` stores it as a `${INFOMANIAK_PRODUCT_ID}` placeholder in `base_url`, expanded from the environment at request time — set `INFOMANIAK_PRODUCT_ID` (from `GET https://api.infomaniak.com/1/ai`) next to `INFOMANIAK_API_KEY` wherever the server/Docker container runs. Any `base_url` in a provider's `brand.json`/`models.json` may use `${VAR}` this way.

> **Non-USD pricing.** A `brand.json` may set `"price_currency"` (e.g. `"EUR"` for Infomaniak); the model prices in its `models.json` are then in that currency. The selector converts everything to USD for cost scoring and for the `cost_usd` / `actual_cost_usd` figures using live ECB rates (from [frankfurter.dev](https://frankfurter.dev), fetched at most hourly, persisted so last-good values survive restarts). `GET /fx/rates` shows the current table. USD-only setups are unaffected.

The legacy `/select` + client-side call + `/report` flow (below) stays fully supported — use it when you want to own the provider call (streaming, custom SDK).

### With a custom LLM caller

```python
import anthropic

client = anthropic.Anthropic()

def my_llm(candidate):
    return client.messages.create(
        model=candidate.model_slug,
        max_tokens=1024,
        messages=[{"role": "user", "content": "Hello"}],
    )

result = pz.call("verdict", my_llm, estimated_tokens=100)
print(result.candidate.brand_slug, result.prompt_tokens)
```

Pass any callable that accepts a `ModelCandidate` and returns a response. ProvizElekto wraps it with the same select → report → retry loop.

### Low-level API

If you need direct control over selection and reporting:

```python
candidate = pz.select(step="verdict", estimated_tokens=2500)
try:
    response = my_llm_call(candidate)

    # Read provider rate-limit headers (Mistral/OpenAI style; Anthropic style also supported)
    hdrs = getattr(response, "_hidden_params", {}).get("additional_headers") or {}
    rem_req = hdrs.get("x-ratelimit-remaining-requests")
    rem_tok = hdrs.get("x-ratelimit-remaining-tokens")

    pz.report_success(
        candidate.model_id,
        estimated_tokens=candidate.estimated_tokens,  # releases in-flight reservation
        actual_tokens=response.usage.total_tokens,    # improves TPM window accuracy
        remaining_requests=int(rem_req) if rem_req is not None else None,
        remaining_tokens=int(rem_tok)   if rem_tok is not None else None,
    )
    # report_success is fire-and-forget — returns immediately, HTTP call runs in background
except RateLimitError as exc:
    msg = str(exc).lower()
    if "day" in msg or "daily" in msg:
        error_type = "tpd"
    elif "token" in msg:
        error_type = "tpm"
    else:
        error_type = "rpm"
    pz.report_rate_limit(candidate.model_id, error_type)  # synchronous — must complete before retry
except Exception:
    pz.report_error(candidate.model_id, "other")
```

`estimated_tokens` in each report call releases the in-flight reservation made at selection time. Omitting it is safe (legacy clients work unchanged) but leaves the in-flight counter inflated until the next selection clears it.

`report_success` is non-blocking: the HTTP call to proviz runs in a background daemon thread so the caller receives the LLM result without waiting for the round-trip. `report_rate_limit` and `report_error` remain synchronous because the model must be blocked in proviz before the retry `select()` call.

### Protecting a shared gateway

`/catalog/models` lists every price and `/complete` spends your provider keys. Set
`PROVIZ_API_TOKEN` on the server and on its callers when anything else can reach it: every
endpoint except `/health` and `/metrics` then needs `Authorization: Bearer <token>`. The
Python client reads the same variable (or takes `api_token=`).

To add a token to a running deployment, set it everywhere with
`PROVIZ_API_TOKEN_REQUIRED=false` on the server, wait until
`proviz_unauthenticated_requests_total` in `/metrics` stops rising, then remove that variable.

## License

Apache-2.0

### Cloudflare Workers AI

Set `CLOUDFLARE_API_KEY` (a Bearer API token with Workers AI permissions) and
`CLOUDFLARE_ACCOUNT_ID` on the proviz server. The historical spellings
`CLOUDFARE_API_KEY` / `CLOUDFARE_ACCOUNT_ID` are also accepted; correctly spelled
variables take precedence. URLs expand the account ID at request time, never in the DB.
Cloudflare chat uses the [OpenAI-compatible API](https://developers.cloudflare.com/workers-ai/configuration/open-ai-compatibility/).
Python `complete()` works without a provider SDK; `call_litellm*` supports Cloudflare
chat using `openai/<model>` and the selected account URL. Native Jev decisions use
`complete()` and the same `decision_probabilities` contract as other Jev providers.

`proviz providers sync-cloudflare --dry-run` previews the account's catalogue;
`proviz providers sync-cloudflare --dir ./providers` writes it and upserts Cloudflare
rows only. The server syncs at startup, then every `PROVIZ_CLOUDFLARE_SYNC_SECS`
(default 3600), when the credentials and `providers/cloudflare/brand.json` exist.
The [model-search API](https://developers.cloudflare.com/api/resources/ai/subresources/models/methods/list/)
provides task, context and token prices. Its `format=openrouter` response identifies
chat models and per-model JSON/tool capabilities. Missing metadata stays unknown;
non-chat/unverified endpoints are catalog-only. `supports_json_mode` does not promise
`json_schema` support for every chat model. Empty, malformed, failed or suspiciously
small syncs preserve the last-good catalogue. Disappeared API models are disabled.

Cloudflare currently omits [TypeSafe Jev](https://developers.cloudflare.com/ai/models/typesafe/jev/)
from model search. `providers/cloudflare/jev.json` is the explicit documented
supplement, retained on each sync: `typesafe/jev`, category `decision`, 32,000-token
context, $0.042/M input and zero output/cached-input price. It uses native `/ai/run`,
with the shared Jev finite-schema adapter. A Cloudflare account balance is needed
for third-party Jev calls; discovery does not prove billing readiness.

Cloudflare models have `trains_on_data=false` under its [data-usage policy](https://developers.cloudflare.com/workers-ai/platform/privacy/).
Jev also has `retains_data=false` under its model page's ZDR promise and TypeSafe's
[privacy policy](https://typesafe.ai/legal/privacy-policy). Other models' retention
stays unknown. No existing provider's privacy flags are changed.

For an existing deployment, set the two credentials, run the sync against its
catalogue, and reload (`proviz reload` or restart). Add the Cloudflare `typesafe/jev`
model UUID to the `jev` group's `pz_group_members` through your normal catalogue
provisioning (resolve by **brand and model slug**, since model slugs can collide).
No schema migration is required. Python callers can use:

```python
result = pz.complete(
    "ricochet_decide", [{"role": "user", "content": "Compare the supplied facts."}],
    group_name="jev", categories=["decision"], require_no_training=True,
    response_format={"type": "json_schema", "json_schema": {
        "name": "decision", "strict": True, "schema": {
            "type": "object", "additionalProperties": False,
            "properties": {"decision": {"type": "string", "enum": [
                "distinct", "duplicate", "more_specific"]}}, "required": ["decision"]}}},
)
confidence = result.decision_probabilities["decision"]["confidence"]
```

### Jev decisions across providers

Jev is available through `POST /complete` with `categories: ["decision"]` and a
`response_format` JSON schema containing a flat object of required enum and boolean
properties. Set `TYPESAFE_API_KEY` in the server's deployment environment. RTFC's
Compose files forward this key to `proviz`; its Kubernetes renderer builds the
`env-proviz` Secret from that configuration. Keep the real key in the deployment's
`.env`, never in committed configuration or on RTFC workers. Jev does not generate free text,
queries, summaries or tool calls; it is excluded from ordinary chat selection.
The gateway translates finite properties into native TypeSafe Choice/Noul questions
and returns JSON in `text`, plus native `decision_probabilities`. Boolean decisions
use a 0.5 threshold. Choice properties support at most 255 scalar alternatives.

On an existing deployment, seed the new provider with `proviz seed --dir ./providers`
against the intended catalog, then reload it with `proviz reload` (or restart the server).
RTFC defaults Ricochet navigation to the `jev` group with the explicit
`decision` category on the `ricochet_decide` step. Populate the group with
native Jev models: Cloudflare `typesafe/jev`, TypeSafe `jev-latest`, OrcaRouter
`typesafe/jev-1.13` and OpenRouter `typesafe/jev-1.13`. Use a `jev` group to keep
selection inside that pool; normal quota-headroom scoring and 429 cooldown/fallback
apply per provider/account. Configure account-specific RPM/RPS limits in the
catalog. Missing API keys are skipped. This does not guarantee independent
upstream capacity when routers share TypeSafe infrastructure.

OrcaRouter uses `/v1/systemone`; OpenRouter uses `/api/alpha/decisions`.
Cloudflare uses `/ai/run` with the native payload wrapped in `input`.
The gateway preserves the native decision schema and probabilities on all four
routes. Catalog loads and syncs classify these as `decision`, excluding them from
ordinary chat. Requesty's Jev catalog entry is not enabled for this pool because
its native decision endpoint has not been verified. RTFC supplies an idempotent
`tools/seed_proviz_group_jev.sh` for its PostgreSQL deployment. In Ricochet, Jev selects observed page/link IDs and
whether to search again or stop. Query generation and the final verdict/summary
remain separate text-generating calls; navigation confidence is not verdict confidence.
Verify the adapter with `cargo test -p proviz-server`; its HTTP regression uses a
synthetic TypeSafe endpoint and checks routing, usage and ordinary-chat isolation.
See [the TypeSafe API](https://docs.typesafe.ai/api) and
[model limits/pricing](https://docs.typesafe.ai/models),
[OrcaRouter’s native System One API](https://www.orcarouter.ai/blog/jev-system-one),
and [OpenRouter’s Decisions API](https://openrouter.ai/blog/tutorials/how-to-use-jev/).

For `require_no_training=true`, `/complete` may select OpenRouter models with unknown training metadata because the gateway enforces `provider.data_collection="deny"` and `provider.zdr=true` on every outgoing OpenRouter request. `/select` still requires `trains_on_data=false`; other providers keep the same strict metadata filter.
