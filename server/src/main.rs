use std::io::Write;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::Parser;
use proviz_elekto_core::{selector::Selector, storage::CatalogStorage};
use proviz_elekto_storage_pg::PostgresStorage;
use proviz_elekto_storage_sqlite::SqliteStorage;
use tokio::net::TcpListener;
use tracing::{error, info, warn};

use proviz_server::{auth, batch, build_router, AppState};

#[derive(Parser)]
#[command(name = "proviz-server", about = "ProvizElekto LLM model router")]
struct Args {
    #[arg(long, env = "PROVIZ_STORAGE", default_value = "sqlite")]
    storage: String,

    #[arg(long, env = "PROVIZ_DATABASE_URL")]
    database_url: Option<String>,

    #[arg(long, env = "PROVIZ_DB_PATH", default_value = "./proviz.db")]
    db_path: String,

    #[arg(long, env = "PROVIZ_PORT", default_value = "0")]
    port: u16,

    /// Token every caller must send as `Authorization: Bearer <token>`, except on /health and
    /// /metrics. Unset or blank: the server is open to whoever reaches it.
    #[arg(long, env = "PROVIZ_API_TOKEN", hide_env_values = true)]
    api_token: Option<String>,

    /// `false`: requests without the token are only counted
    /// (`proviz_unauthenticated_requests_total`), to roll a token out.
    #[arg(long, env = "PROVIZ_API_TOKEN_REQUIRED", default_value = "true", action = clap::ArgAction::Set)]
    api_token_required: bool,

    /// Seconds to accumulate batch requests before flushing to Mistral's Batch API.
    #[arg(long, env = "PROVIZ_BATCH_WINDOW_SECS", default_value = "60")]
    batch_window_secs: u64,

    /// Maximum batch size before an early flush is triggered.
    #[arg(long, env = "PROVIZ_BATCH_MAX_SIZE", default_value = "100")]
    batch_max_size: usize,

    /// Mistral API base URL for batch operations.
    #[arg(
        long,
        env = "PROVIZ_BATCH_MISTRAL_BASE_URL",
        default_value = "https://api.mistral.ai"
    )]
    batch_mistral_base_url: String,

    /// Directory containing provider subdirectories (brand.json + models.json).
    /// Used for auto-seeding on first start and for POST /catalog/seed.
    #[arg(long, env = "PROVIZ_PROVIDERS_DIR", default_value = "./providers")]
    providers_dir: String,

    /// Seconds between automatic OpenRouter catalog syncs (fetch + upsert + reload). Runs once
    /// immediately at startup, then on this interval. No-op if providers/openrouter/brand.json
    /// isn't present.
    #[arg(long, env = "PROVIZ_OPENROUTER_SYNC_SECS", default_value = "3600")]
    openrouter_sync_secs: u64,

    /// Seconds between automatic Requesty catalog syncs. Same behavior as
    /// PROVIZ_OPENROUTER_SYNC_SECS, for the requesty provider.
    #[arg(long, env = "PROVIZ_REQUESTY_SYNC_SECS", default_value = "3600")]
    requesty_sync_secs: u64,

    /// Seconds between automatic OVHcloud AI Endpoints catalog syncs (public `/models`, no key
    /// needed). Same behavior as PROVIZ_OPENROUTER_SYNC_SECS, for the ovh provider; curated
    /// fields of models already in `providers/ovh/models.json` are kept.
    #[arg(long, env = "PROVIZ_OVH_SYNC_SECS", default_value = "3600")]
    ovh_sync_secs: u64,

    /// Seconds between automatic Mistral catalog syncs (needs MISTRAL_API_KEY): new chat and
    /// embedding models are added once Requesty's mirror gives them a price; curated fields kept,
    /// nothing removed.
    #[arg(long, env = "PROVIZ_MISTRAL_SYNC_SECS", default_value = "3600")]
    mistral_sync_secs: u64,

    /// Seconds between automatic Nous Portal catalog syncs. Same behavior as
    /// PROVIZ_OPENROUTER_SYNC_SECS, for the nousportal provider. No-op if
    /// providers/nousportal/brand.json is missing.
    #[arg(long, env = "PROVIZ_NOUSPORTAL_SYNC_SECS", default_value = "3600")]
    nousportal_sync_secs: u64,

    /// Seconds between automatic OrcaRouter catalog syncs. Same behavior as
    /// PROVIZ_OPENROUTER_SYNC_SECS, for the orcarouter provider. No-op if
    /// providers/orcarouter/brand.json is missing.
    #[arg(long, env = "PROVIZ_ORCAROUTER_SYNC_SECS", default_value = "3600")]
    orcarouter_sync_secs: u64,

    /// Seconds between automatic TokenHub catalog syncs. Same behavior as
    /// PROVIZ_OPENROUTER_SYNC_SECS, for the tokenhub provider. No-op if
    /// providers/tokenhub/brand.json is missing.
    #[arg(long, env = "PROVIZ_TOKENHUB_SYNC_SECS", default_value = "3600")]
    tokenhub_sync_secs: u64,

    /// Account-scoped Cloudflare catalogue sync; no-op without credentials or brand.json.
    #[arg(long, env = "PROVIZ_CLOUDFLARE_SYNC_SECS", default_value = "3600")]
    cloudflare_sync_secs: u64,

    /// Endpoint for FX rate lookups (currency -> USD, for per-brand `price_currency`
    /// normalisation). Frankfurter `base=USD` shape. Fetched once eagerly at startup, then
    /// lazily (at most hourly) whenever a selection finds the rates stale.
    #[arg(
        long,
        env = "PROVIZ_FX_BASE_URL",
        default_value = proviz_elekto_core::fx::DEFAULT_FX_URL
    )]
    fx_base_url: String,
}

/// Hourly: drop `pz_call_usage` rows past their retention (callers reconcile within minutes).
fn spawn_call_usage_purge(selector: Arc<Selector>) {
    tokio::spawn(async move {
        loop {
            let sel = selector.clone();
            match tokio::task::spawn_blocking(move || sel.storage().purge_call_usage()).await {
                Ok(Ok(n)) if n > 0 => tracing::info!(rows = n, "purged old call usage"),
                Ok(Err(e)) => tracing::warn!(error = %e, "call usage purge failed"),
                _ => {}
            }
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
    });
}

/// What one run of a provider's catalog sync reports to the periodic loop.
#[derive(Default)]
struct SyncRun {
    fetched: usize,
    added: usize,
    updated: usize,
    disabled: usize,
    /// The fetch looked truncated and nothing was written: no reload.
    skipped: bool,
    /// Provider-specific detail for the log line (pages scraped, models awaiting a price).
    detail: String,
}

macro_rules! sync_run {
    ($s:expr, $detail:expr) => {
        SyncRun {
            fetched: $s.fetched,
            added: $s.models_added,
            updated: $s.models_updated,
            disabled: $s.models_disabled,
            skipped: $s.skipped_suspicious,
            detail: $detail,
        }
    };
}

static SYNC_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Runs `run` at startup then every `interval_secs`, off the async runtime, and reloads the
/// selector after every run that wrote something. Live catalogs (aggregators, OVH, Mistral, …)
/// change prices and models far more often than the hand-curated providers. No-op unless
/// `providers/{provider}/brand.json` exists, i.e. the deployment uses that provider.
fn spawn_catalog_sync<F>(
    selector: Arc<Selector>,
    providers_dir: String,
    provider: &'static str,
    interval_secs: u64,
    run: F,
) where
    F: Fn(&dyn CatalogStorage, &str) -> Result<SyncRun, String> + Send + Sync + 'static,
{
    let brand_file = std::path::Path::new(&providers_dir)
        .join(provider)
        .join("brand.json");
    if !brand_file.exists() {
        info!(
            provider,
            "provider not onboarded (no brand.json) — skipping auto-sync"
        );
        return;
    }
    let run = Arc::new(run);
    tokio::spawn(async move {
        loop {
            let sel = selector.clone();
            let dir = providers_dir.clone();
            let run = run.clone();
            let result = tokio::task::spawn_blocking(move || {
                // One sync at a time: most reload every provider, and two concurrent reloads
                // insert the same new model twice (unique-key violation, whole sync lost).
                let _one_at_a_time = SYNC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                let outcome = run(sel.storage().as_ref(), &dir)?;
                if !outcome.skipped {
                    sel.reload()
                        .map_err(|e| format!("catalog reload failed: {e}"))?;
                }
                Ok::<_, String>(outcome)
            })
            .await;
            match result {
                Ok(Ok(r)) if r.skipped => warn!(
                    provider,
                    fetched = r.fetched,
                    "catalog sync skipped: suspiciously few models returned"
                ),
                Ok(Ok(r)) => info!(
                    provider,
                    fetched = r.fetched,
                    models_added = r.added,
                    models_updated = r.updated,
                    models_disabled = r.disabled,
                    detail = %r.detail,
                    "catalog synced"
                ),
                Ok(Err(e)) => error!(provider, "catalog sync failed: {e}"),
                Err(_) => error!(provider, "catalog sync task panicked"),
            }
            tokio::time::sleep(Duration::from_secs(interval_secs.max(1))).await;
        }
    });
}

/// Starts every provider's periodic catalog sync (see each `proviz_elekto_core::*_sync`).
fn spawn_catalog_syncs(selector: &Arc<Selector>, providers_dir: &str, args: &Args) {
    use proviz_elekto_core::{
        cloudflare_sync, env_expand::provider_env, mistral_sync, nousportal_sync, openrouter_sync,
        orcarouter_sync, ovh_sync, requesty_sync, tokenhub_sync,
    };
    let spawn = |provider,
                 secs,
                 run: Box<
        dyn Fn(&dyn CatalogStorage, &str) -> Result<SyncRun, String> + Send + Sync,
    >| {
        spawn_catalog_sync(
            selector.clone(),
            providers_dir.to_string(),
            provider,
            secs,
            run,
        )
    };

    if provider_env("CLOUDFLARE_API_KEY").is_ok() && provider_env("CLOUDFLARE_ACCOUNT_ID").is_ok() {
        spawn(
            "cloudflare",
            args.cloudflare_sync_secs,
            Box::new(|st, dir| {
                let s = cloudflare_sync::sync(st, dir, cloudflare_sync::DEFAULT_BASE_URL)?;
                Ok(SyncRun {
                    fetched: s.fetched,
                    added: s.models_added,
                    updated: s.models_updated,
                    disabled: s.models_disabled,
                    ..Default::default()
                })
            }),
        );
    }
    spawn(
        "openrouter",
        args.openrouter_sync_secs,
        Box::new(|st, dir| {
            let s = openrouter_sync::sync(st, dir, openrouter_sync::DEFAULT_BASE_URL)?;
            Ok(sync_run!(s, String::new()))
        }),
    );
    spawn(
        "requesty",
        args.requesty_sync_secs,
        Box::new(|st, dir| {
            let s = requesty_sync::sync(st, dir, requesty_sync::DEFAULT_BASE_URL)?;
            Ok(sync_run!(s, String::new()))
        }),
    );
    spawn(
        "ovh",
        args.ovh_sync_secs,
        Box::new(|st, dir| {
            let s = ovh_sync::sync(st, dir, ovh_sync::DEFAULT_BASE_URL)?;
            Ok(sync_run!(s, String::new()))
        }),
    );
    if provider_env("MISTRAL_API_KEY").is_ok() {
        spawn(
            "mistral",
            args.mistral_sync_secs,
            Box::new(|st, dir| {
                let s = mistral_sync::sync(
                    st,
                    dir,
                    mistral_sync::DEFAULT_BASE_URL,
                    mistral_sync::PRICE_SOURCE_URL,
                )?;
                Ok(SyncRun {
                    fetched: s.fetched,
                    added: s.models_added,
                    updated: s.models_updated,
                    skipped: s.skipped_suspicious,
                    detail: format!("awaiting a price: {:?}", s.awaiting_price),
                    ..Default::default()
                })
            }),
        );
    }
    spawn(
        "nousportal",
        args.nousportal_sync_secs,
        Box::new(|st, dir| {
            let s = nousportal_sync::sync(st, dir, nousportal_sync::DEFAULT_BASE_URL)?;
            Ok(sync_run!(s, String::new()))
        }),
    );
    // OrcaRouter and TokenHub list only basics: capability flags, cache prices (and for TokenHub
    // prices and context) are scraped once per newly-seen model, capped per run.
    spawn(
        "orcarouter",
        args.orcarouter_sync_secs,
        Box::new(|st, dir| {
            let s = orcarouter_sync::sync(
                st,
                dir,
                orcarouter_sync::DEFAULT_BASE_URL,
                orcarouter_sync::enrich_max_from_env(),
            )?;
            Ok(sync_run!(s, format!("enriched {}", s.enriched)))
        }),
    );
    spawn(
        "tokenhub",
        args.tokenhub_sync_secs,
        Box::new(|st, dir| {
            let s = tokenhub_sync::sync(
                st,
                dir,
                tokenhub_sync::DEFAULT_BASE_URL,
                tokenhub_sync::enrich_max_from_env(),
                false,
            )?;
            Ok(sync_run!(s, format!("enriched {}", s.enriched)))
        }),
    );
}

#[tokio::main]
async fn main() {
    dotenvy::dotenv().ok();
    let log_filter = match std::env::var("LOG_LEVEL")
        .unwrap_or_default()
        .to_uppercase()
        .as_str()
    {
        "DEBUG" | "TRACE" => "proviz_server=debug,proviz_elekto_core=debug".to_string(),
        _ => tracing_subscriber::EnvFilter::try_from_default_env()
            .map(|f| f.to_string())
            .unwrap_or_else(|_| "proviz_server=info,proviz_elekto_core=debug".to_string()),
    };
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(log_filter)
        .init();

    let args = Args::parse();

    let providers_dir = args.providers_dir.clone();
    let storage: Arc<dyn CatalogStorage> = match args.storage.as_str() {
        "postgres" | "postgresql" => {
            let url = args
                .database_url
                .clone()
                .expect("PROVIZ_DATABASE_URL required for postgres storage");
            info!("using PostgreSQL storage");
            let pdir = providers_dir.clone();
            let pg = tokio::task::spawn_blocking(move || {
                PostgresStorage::connect_with_providers(&url, &pdir)
                    .expect("failed to connect to PostgreSQL")
            })
            .await
            .expect("postgres connect task panicked");
            Arc::new(pg) as Arc<dyn CatalogStorage>
        }
        _ => {
            info!(path = %args.db_path, "using SQLite storage");
            Arc::new(
                SqliteStorage::open_with_providers(&args.db_path, &providers_dir)
                    .expect("failed to open SQLite"),
            ) as Arc<dyn CatalogStorage>
        }
    };

    // Initial catalog load — run in a blocking thread so postgres storage can call block_on.
    let fx_base_url = args.fx_base_url.clone();
    let selector = tokio::task::spawn_blocking(move || {
        let sel = Selector::new(storage);
        sel.set_fx_url(fx_base_url);
        match sel.reload() {
            Ok((models, rules)) => info!(models, rules, "catalog loaded"),
            Err(e) => error!("catalog load failed: {e}"),
        }
        sel
    })
    .await
    .expect("catalog load task panicked");

    let selector = Arc::new(selector);

    // Eager FX refresh so a fresh server is immediately current; thereafter the lazy
    // per-selection trigger keeps rates fresh (at most one fetch per hour).
    {
        let sel = selector.clone();
        tokio::task::spawn_blocking(move || sel.refresh_fx());
    }

    // A User-Agent on every provider call: Nous Portal's Cloudflare edge answers 403 (an HTML
    // challenge page) to a request without one, and reqwest sends none by default - so no
    // Nous completion had ever succeeded. Same constant the catalog syncs send.
    let http = reqwest::Client::builder()
        .user_agent(proviz_elekto_core::SYNC_USER_AGENT)
        .build()
        .expect("reqwest client");

    let batch_queue = Arc::new(batch::BatchQueue::new(
        args.batch_window_secs,
        args.batch_max_size,
        args.batch_mistral_base_url.clone(),
    ));

    batch::spawn_flush_task(batch_queue.clone(), selector.clone(), http.clone());

    info!(
        window_secs = args.batch_window_secs,
        max_size = args.batch_max_size,
        "batch queue started"
    );

    spawn_call_usage_purge(selector.clone());

    spawn_catalog_syncs(&selector, &providers_dir, &args);

    let state = Arc::new(AppState {
        selector,
        batch_queue,
        started_at: Instant::now(),
        providers_dir,
        http,
    });

    let has_token = args
        .api_token
        .as_deref()
        .is_some_and(|t| !t.trim().is_empty());
    match (has_token, args.api_token_required) {
        (true, true) => info!("API token required"),
        (true, false) => warn!("API token set but not required: requests without it are only counted"),
        (false, _) => warn!("PROVIZ_API_TOKEN not set: any client that reaches this port may read prices and spend credits"),
    }
    let app = auth::protect(build_router(state), args.api_token, args.api_token_required);

    let addr = format!("0.0.0.0:{}", args.port);
    let listener = TcpListener::bind(&addr).await.unwrap();
    let actual_port = listener.local_addr().unwrap().port();
    println!("PROVIZ_PORT={actual_port}");
    std::io::stdout().flush().ok();
    info!(port = actual_port, "listening");
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await
    .unwrap();
}
