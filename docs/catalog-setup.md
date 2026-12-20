# Catalog Setup

## 1. Seed built-in brands and models

```bash
# Against a running server (use the port printed by proviz-server on startup)
proviz seed --brands --models --server http://localhost:<PORT>

# Or directly against the database
proviz seed --brands --models --storage postgres --database-url $DATABASE_URL
proviz seed --brands --models --storage sqlite --db-path ./proviz.db
```

```bash
# Update your catalog via Docker
curl -X POST http://localhost:63130/catalog/seed 
# Refrehs prices
curl -X POST http://localhost:63130/catalog/refresh
```

## 2. Add selection rules per step (optional)

Rules are optional. When no rules are defined for a step, ProvizElekto falls back to
all active models sorted by brand priority (see [Priority System](selection-algorithm.md#priority-system)).

Rules give you fine-grained control: route small inputs to cheap models, require
function calling on a specific step, or cap context to avoid overkill.

```bash
# verdict step: cheap model for small inputs, quality model for large
proviz rule add --step verdict --model llama-3.1-8b-instant  --priority 1 --max-ctx 8000
proviz rule add --step verdict --model mistral-small-latest  --priority 2 --max-ctx 32000
proviz rule add --step verdict --model llama-3.3-70b-versatile --priority 3

# synthesis step: needs quality, context can be very large
proviz rule add --step synthesis --model mistral-small-latest    --priority 1 --max-ctx 30000
proviz rule add --step synthesis --model llama-3.3-70b-versatile --priority 2
proviz rule add --step synthesis --model mistral-large-2512      --priority 3

# planner step: cheap + fast
proviz rule add --step planner --model llama-3.1-8b-instant --priority 1

# agentic step: requires function calling
proviz rule add --step agentic --model mistral-small-latest  --priority 1 --fn-call
proviz rule add --step agentic --model mistral-large-2512    --priority 2 --fn-call

# detector step: fast, small context
proviz rule add --step detector --model llama-3.1-8b-instant --priority 1 --max-ctx 8000
proviz rule add --step detector --model mistral-small-latest --priority 2
```

## 3. Add a custom model

```bash
proviz model add \
  --brand mistral \
  --slug mistral-small-latest \
  --max-ctx 32000 \
  --price-in 0.10 --price-out 0.30 \
  --json-mode --function-calling \
  --quality 0.65 --latency-ms 400

# Or bulk import from JSON
proviz model import --file catalog.json
```

## 4. Dry-run a selection

```bash
proviz select --step verdict --tokens 2500 --json-mode
# selected:
#   brand:      groq
#   model:      llama-3.1-8b-instant
#   model_id:   b3f1...
#   api_key_env:GROQ_API_KEY
#   max_ctx:    128000
#   est_cost:   $0.000125
```

## Model Groups

Groups let you define named pools of models and select from them by name instead of configuring per-step rules. The group restricts the candidate pool; the normal brand-priority + scoring algorithm picks the winner within it.

### Create and populate a group

```bash
proviz group add --slug fast-chat --name "Fast Chat Models"
proviz group member add --group fast-chat --model llama-3.1-8b-instant --priority 0
proviz group member add --group fast-chat --model mistral-small-latest  --priority 1

# List groups
proviz group list

# List members of a group
proviz group member list --group fast-chat

# Remove a model from a group
proviz group member remove --group fast-chat --model mistral-small-latest

# Disable / enable a group
proviz group disable --slug fast-chat
proviz group enable  --slug fast-chat

# Delete a group (also deletes all members)
proviz group delete --slug fast-chat
```

### Select from a group

```bash
# By slug
proviz select --step default --tokens 1000 --group-name fast-chat

# By UUID
proviz select --step default --tokens 1000 --group-id <uuid>
```

Python:
```python
candidate = pz.select("default", 1000, group_name="fast-chat")
# or
candidate = pz.select("default", 1000, group_id="<uuid>")
```

HTTP:
```json
POST /select
{
  "step": "default",
  "estimated_tokens": 1000,
  "group_name": "fast-chat"
}
```

### How groups interact with rules

When `group_id` or `group_name` is provided:
- The group defines the **candidate pool** — only models in the group are eligible
- Step rules are **bypassed entirely**
- The normal scoring formula (headroom + quality + cost + latency) still applies within the pool
- All other filters (capabilities, rate limits, context size, quality floor) still apply

Response `404` when group slug/UUID is unknown or the group is inactive:
```json
{ "error": "group_not_found", "group": "fast-chat" }
```
### Providers

Add any provider supported by LiteLLM via `proviz brand add`.

#### Onboarding a provider via `providers/<name>/`

Built-in providers (groq, mistral, ovh, scaleway, novita, deepgram, elevenlabs, openrouter) are defined as JSON files rather than CLI calls, loaded by `providers/<name>/{brand.json,models.json}` — one directory per provider, picked up by `proviz providers load --dir providers` (or automatically at server startup / `POST /catalog/seed` / `POST /catalog/refresh`). `brand.json` holds `slug`/`name`/`api_key_env`/`base_url`/`endpoints`; `models.json` is an array of model definitions (context length, pricing, capability flags, rate limits). Onboarding a new OpenAI-compatible provider needs zero code changes — just drop the two JSON files in a new `providers/<name>/` directory.

Re-running the load (e.g. after hand-editing a `models.json`) always refreshes pricing/context/capability fields on existing rows from the file; pass `--update-limits` to also refresh rate limits (tpm/rpm/rpd/tpd — kept separate since those are sometimes hand-tuned live from provider response headers). Pass `--disable-missing` to disable (not delete) any model that's no longer present in that provider's `models.json` — useful when a provider deprecates a model, for any provider, not just OpenRouter.

#### OpenRouter (auto-synced catalog)

OpenRouter aggregates hundreds of models with pricing that changes often, so unlike the other providers its `providers/openrouter/models.json` is **generated**, not hand-written:

```bash
# One-time: review the mapping before anything is written
proviz providers sync-openrouter --dry-run

# Generate providers/openrouter/models.json for real (commit it as the initial seed)
proviz providers sync-openrouter
```

After that, a running `proviz-server` keeps it current automatically — it syncs once at startup and then every `PROVIZ_OPENROUTER_SYNC_SECS` (default 3600s). Set `OPENROUTER_API_KEY` for the models it selects to actually be callable. See [Data Model](data-model.md) for the underlying `pz_model_catalog` table this feeds into.

#### Requesty (auto-synced catalog)

Same idea as OpenRouter — Requesty aggregates 600+ models with pricing that changes often, so `providers/requesty/models.json` is generated the same way:

```bash
proviz providers sync-requesty --dry-run   # review the mapping first
proviz providers sync-requesty             # generate providers/requesty/models.json for real
```

`proviz-server` syncs it automatically thereafter (`PROVIZ_REQUESTY_SYNC_SECS`, default 3600s). Set `REQUESTY_API_KEY` for the models it selects to be callable. One difference from OpenRouter: Requesty's `/models` response has no HuggingFace-style identity field, so `canonical_model` auto-fill isn't available for Requesty entries — add it by hand per-entry if you want a Requesty model to share a `model_catalog.json` entry with another brand (note this only survives until the next auto-sync overwrites the file, same caveat as any hand-edit to an auto-generated `models.json`). Requesty does report per-model `data_used_for_training`/`data_retention`, which OpenRouter doesn't report at all — see [Not training on your data](#not-training-on-your-data-require_no_training) below.

#### Mistral (merged, new models added automatically)

`providers/mistral/models.json` stays hand-curated, but new Mistral models no longer need a hand edit. With `MISTRAL_API_KEY` set, `proviz-server` reads Mistral's own `GET /v1/models` at startup and every `PROVIZ_MISTRAL_SYNC_SECS` (default 3600s), and merges it into the file:

- A new chat or embedding model is added once, under its dated id rather than a `-latest` alias, with capability flags, context length and the lowest reasoning effort Mistral offers. Mistral's list has no prices, so the price comes from Requesty's dated `mistral/<id>` entry, which mirrors Mistral's list price. Requesty's `-latest` entries are marked up and are never used. A model with no price yet is not added: it waits for a later run, so no call is ever left unpriced.
- An existing entry keeps every hand-set field. Only its context length is refreshed (text, code and embedding entries), and a price is filled in when it has none.
- Nothing is removed. Mistral's list leaves out models it still serves, so retiring a model stays a hand edit.

```bash
proviz providers sync-mistral --dry-run   # print the merged file and what would change
proviz providers sync-mistral             # write it and upsert the mistral provider
```

#### Shared model catalog (`providers/model_catalog.json`)

The same model is often hosted by more than one brand (e.g. a model available directly via groq/ovh *and* re-listed by OpenRouter). Rather than re-entering `quality_score`/`category`/context/capability flags per brand, define them once in `providers/model_catalog.json` under a `canonical_key` (convention: the model's HuggingFace `org/model` id), then reference it from any brand's model entry with `"canonical_model": "<canonical_key>"`. Fields the entry itself omits are filled in from the catalog; anything the entry does set always wins.

A typo on either side (a `canonical_model` that doesn't match any `canonical_key`) fails **`cargo build`/`check`/`test`** — see `crates/core/build.rs`. Auto-synced providers (openrouter, requesty) only get a `cargo:warning` for this, since most of their models don't have a curated catalog entry yet and that's expected; every other provider's `models.json` is hand-edited, so a non-match there is treated as a typo and hard-fails the build — catching it before you push, in CI, without needing a separate git hook.

#### Not training on your data (`require_no_training`)

Pass `require_no_training: true` to `/select`/`/complete` (or `SelectRequest.require_no_training` / the Python client's `require_no_training=` kwarg on `select`/`call`/`call_litellm`/`call_litellm_tool_loop`/`complete`) to restrict selection to models the source explicitly confirms don't train on submitted data (`Model.trains_on_data == Some(false)`). Unlike `categories`/`languages`, an **unknown** status is excluded too, not treated as safe — most providers, including OpenRouter, don't report this at all, so without curating it yourself the flag mostly narrows you to Requesty's models with `data_used_for_training: false` (659 of its ~668, as of this writing).

Because OpenRouter reports no per-model training status, per-model filtering can't protect calls routed there — instead, setting the flag also sends OpenRouter's own request-level opt-out (`provider: {"data_collection": "deny", "zdr": true}`) on every call, regardless of which brand actually gets selected (a harmless no-op for providers that don't recognize the field). `call_litellm`/`call_litellm_tool_loop`/`complete` do this automatically; the plain `call()` (where you supply your own `fn`) only applies the model-selection filter — add the `provider` block yourself inside `fn` if it might call OpenRouter directly.
