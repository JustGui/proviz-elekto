# Changelog

## 0.26.0 — 2026-12-24

- `/complete`: `requires_json_mode` without a `response_format` now sends `{"type":"json_object"}` to the provider; it only filtered the models before. Not sent with tools, nor when no message mentions JSON. A model that refuses it is retried once without it and remembered; an answer the provider rejects as invalid JSON (Groq `json_validate_failed`) is retried without it for that call only.

## 0.25.0 — 2026-12-23

- Add `PROVIZ_API_TOKEN`: when set, every endpoint except `/health` and `/metrics` needs `Authorization: Bearer <token>`. The Python client sends it from the same variable or `api_token=`. `PROVIZ_API_TOKEN_REQUIRED=false` only counts the requests without it (`proviz_unauthenticated_requests_total`), to roll a token out. Unset: open, as before.
- Remove the permissive CORS headers: any web page open in a browser that could reach the gateway could read it and spend its credits.
- Add new Mistral models automatically (`PROVIZ_MISTRAL_SYNC_SECS`, `proviz providers sync-mistral`). Models come from Mistral's `/v1/models` and prices from Requesty's mirror of Mistral's list price. An unpriced model waits, curated fields are kept and nothing is removed. Add `mistral-5-flash` and `mistral-5-nano`.
- `/complete`: when a provider refuses a model's `temperature`/`top_p` (reasoning models whose sampling is fixed, such as Mistral 5), retry that model once without them and stop sending them for it.
- Run every provider's periodic catalog sync through one server loop, one sync at a time: concurrent startup syncs each reloaded every provider and inserted the same new model twice, losing the whole sync (unique-key violation). Keep the key order of hand-written `models.json` files when a sync rewrites them.
- Auto-sync the OVHcloud AI Endpoints catalog (`PROVIZ_OVH_SYNC_SECS`, public `/models`): prices and limits refreshed, new models added, curated fields kept; add the models OVH listed since the last hand update.
- Add Gradium STT (`gradium/default`, batch and streaming; no diarization, price unset) and an explicit `stt_format` on `/stt/model-info` (`openai_compatible` is now true only for `stt_format = "openai"`).
- Classify provider failures (`credits_exhausted`, `quota`, `rate_limited`, `auth`, …) and return the reason on `/complete` 502/409 bodies.
- Add Prometheus `GET /metrics` with per-brand/model/step/group call, failure-reason and `/complete` result counters.
- Stop forwarding provider error bodies in `detail` or logs (status, reason and provider code only); stop logging request URLs on connection errors.
- Back the whole key off when a provider reports an empty balance.

## 0.24.0 — 2026-10-08

- Add opt-in group/request latency ceilings before scoring, with fast overflow and a logged fastest-available fallback.
- Persist decaying size-aware latency samples per model/key across restarts.
- Add atomic per-model/key concurrency caps and preference for capped prepaid endpoints.
- Learn unknown RPM limits after 429s; honour Retry-After and organisation-wide quota failures.
- Expose candidate score components in DEBUG logs and model latency/429/in-flight metrics.
- Add explicit pinned-call waiting, CLI configuration, Python support, and SQLite/PostgreSQL migrations.
