use std::sync::Arc;

use clap::{Parser, Subcommand};
use proviz_elekto_core::{
    models::{Brand, BrandApiKey, Group, GroupMember, Model, SelectRequest, SelectionRule},
    selector::Selector,
    storage::CatalogStorage,
};
use proviz_elekto_storage_pg::PostgresStorage;
use proviz_elekto_storage_sqlite::SqliteStorage;

use uuid::Uuid;

#[derive(Parser)]
#[command(
    name = "proviz",
    about = "ProvizElekto catalog management and dry-run selection"
)]
struct Cli {
    #[arg(long, env = "PROVIZ_STORAGE", default_value = "sqlite")]
    storage: String,

    #[arg(long, env = "PROVIZ_DATABASE_URL")]
    database_url: Option<String>,

    #[arg(long, env = "PROVIZ_DB_PATH", default_value = "./proviz.db")]
    db_path: String,

    /// Running server base URL for reload command (e.g. http://localhost:PORT printed on startup)
    #[arg(long, env = "PROVIZ_SERVER")]
    server: Option<String>,

    #[command(subcommand)]
    cmd: Command,
}

#[derive(Subcommand)]
enum Command {
    Brand {
        #[command(subcommand)]
        action: BrandCmd,
    },
    Model {
        #[command(subcommand)]
        action: ModelCmd,
    },
    Rule {
        #[command(subcommand)]
        action: RuleCmd,
    },
    /// Manage model groups
    Group {
        #[command(subcommand)]
        action: GroupCmd,
    },
    /// Dry-run selection (no state change)
    Select {
        #[arg(long)]
        step: String,
        #[arg(long)]
        tokens: u32,
        #[arg(long)]
        json_mode: bool,
        #[arg(long)]
        fn_call: bool,
        #[arg(long, default_value = "0.0")]
        quality_min: f32,
        /// Restrict selection to a group (by UUID)
        #[arg(long)]
        group_id: Option<Uuid>,
        /// Restrict selection to a group (by slug)
        #[arg(long)]
        group_name: Option<String>,
        /// Only models the source confirms don't train on submitted data
        #[arg(long)]
        require_no_training: bool,
        /// Override the Pass-2 cost-component weight (see SelectRequest.cost_weight)
        #[arg(long)]
        cost_weight: Option<f32>,
        /// Override the Pass-2 latency-component weight (see SelectRequest.latency_weight)
        #[arg(long)]
        latency_weight: Option<f32>,
        /// Override the Pass-2 quality-component weight (see SelectRequest.quality_weight)
        #[arg(long)]
        quality_weight: Option<f32>,
        /// Benchmark hook: pin selection to one model (bypasses group/step rules), matched
        /// case-insensitively on `brand_slug/model_slug` or `canonical_key` (see SelectRequest.pin_model)
        #[arg(long)]
        pin_model: Option<String>,
    },
    /// Hot-reload catalog in running server
    Reload,
    /// Seed catalog from providers directory (brands + models)
    Seed {
        /// Root directory containing provider subdirectories
        #[arg(long, default_value = "./providers")]
        dir: String,
        /// Update rate-limit fields of models that already exist in the DB
        #[arg(long)]
        update_limits: bool,
        /// Disable models that exist in the DB for a brand but are no longer in its models.json
        #[arg(long)]
        disable_missing: bool,
    },
    /// Load provider definitions from a directory of JSON files
    Providers {
        #[command(subcommand)]
        action: ProvidersCmd,
    },
}

#[derive(Subcommand)]
enum ProvidersCmd {
    /// Sync the Cloudflare Workers AI catalogue (requires account ID and API key).
    SyncCloudflare {
        #[arg(long, default_value = "./providers")]
        dir: String,
        #[arg(long)]
        dry_run: bool,
        #[arg(long, default_value = proviz_elekto_core::cloudflare_sync::DEFAULT_BASE_URL)]
        base_url: String,
    },
    /// Add Mistral's new chat/embedding models to providers/mistral/models.json (prices from
    /// Requesty's mirror; an unpriced model waits) and upsert the mistral provider unless
    /// --dry-run. proviz-server runs it hourly when MISTRAL_API_KEY is set.
    SyncMistral {
        #[arg(long, default_value = "./providers")]
        dir: String,
        /// Print the merged models.json to stdout without writing to disk or the DB
        #[arg(long)]
        dry_run: bool,
        #[arg(long, default_value = proviz_elekto_core::mistral_sync::DEFAULT_BASE_URL)]
        base_url: String,
        #[arg(long, default_value = proviz_elekto_core::mistral_sync::PRICE_SOURCE_URL)]
        price_url: String,
    },
    /// Load all providers from a directory (each subdir = one provider)
    Load {
        /// Root directory containing provider subdirectories
        #[arg(long, default_value = "./providers")]
        dir: String,
        /// Update rate-limit fields of models that already exist in the DB
        #[arg(long)]
        update_limits: bool,
        /// Disable models that exist in the DB for a brand but are no longer in its models.json
        #[arg(long)]
        disable_missing: bool,
    },
    /// List provider directories found in a directory
    List {
        #[arg(long, default_value = "./providers")]
        dir: String,
    },
    /// Fetch OpenRouter's live catalog and write providers/openrouter/models.json (then upsert
    /// into the DB unless --dry-run). Run once with --dry-run to review the mapping before the
    /// first real run; after that, proviz-server keeps it current automatically.
    SyncOpenrouter {
        /// Root directory containing provider subdirectories
        #[arg(long, default_value = "./providers")]
        dir: String,
        /// Fetch and print the mapped models.json to stdout without writing to disk or the DB
        #[arg(long)]
        dry_run: bool,
        #[arg(long, default_value = "https://openrouter.ai/api/v1")]
        base_url: String,
    },
    /// Fetch Requesty's live catalog and write providers/requesty/models.json (then upsert
    /// into the DB unless --dry-run). Same workflow as sync-openrouter.
    SyncRequesty {
        /// Root directory containing provider subdirectories
        #[arg(long, default_value = "./providers")]
        dir: String,
        /// Fetch and print the mapped models.json to stdout without writing to disk or the DB
        #[arg(long)]
        dry_run: bool,
        #[arg(long, default_value = "https://router.requesty.ai/v1")]
        base_url: String,
    },
    /// Fetch Nous Portal's live catalog and write providers/nousportal/models.json (then upsert
    /// into the DB unless --dry-run). Same workflow as sync-openrouter. Maps
    /// `pricing.input_cache_read` into `price_cached_input_per_1m`; the privacy stamp on every row
    /// is driven by the NOUS_PORTAL_PRIVACY_MODE env var (see nousportal_sync docs).
    SyncNousportal {
        /// Root directory containing provider subdirectories
        #[arg(long, default_value = "./providers")]
        dir: String,
        /// Fetch and print the mapped models.json to stdout without writing to disk or the DB
        #[arg(long)]
        dry_run: bool,
        #[arg(long, default_value = "https://inference-api.nousresearch.com/v1")]
        base_url: String,
    },
    /// Fetch OrcaRouter's live catalog and write providers/orcarouter/models.json (then upsert
    /// into the DB unless --dry-run). OrcaRouter's /v1/models omits capability flags + cache
    /// pricing, so newly-seen models are scraped once from the SEO model detail page (up to
    /// --enrich-max). Models already in models.json are never re-scraped.
    SyncOrcarouter {
        /// Root directory containing provider subdirectories
        #[arg(long, default_value = "./providers")]
        dir: String,
        /// Fetch and print the mapped models.json to stdout without writing to disk or the DB
        #[arg(long)]
        dry_run: bool,
        /// Max newly-seen models to enrich (scrape the detail page for) this run. The one-time
        /// manual seed wants everything; the server task defaults to 30.
        #[arg(long, default_value = "500")]
        enrich_max: usize,
        #[arg(long, default_value = "https://api.orcarouter.ai/v1")]
        base_url: String,
    },
    /// Fetch TokenHub's model roster and write providers/tokenhub/models.json (then upsert into
    /// the DB unless --dry-run). TokenHub's GET /v1/models (auth'd with TOKENHUB_API_KEY) returns
    /// only model ids, so each model's pricing/context/capabilities is scraped from its
    /// server-rendered detail page. By default only newly-seen models are scraped and known
    /// models are carried forward; pass --refresh to re-scrape everything (e.g. to pick up price
    /// changes).
    SyncTokenhub {
        /// Root directory containing provider subdirectories
        #[arg(long, default_value = "./providers")]
        dir: String,
        /// Fetch and print the mapped models.json to stdout without writing to disk or the DB
        #[arg(long)]
        dry_run: bool,
        /// Re-scrape every model, not just newly-seen ones (picks up price/capability changes)
        #[arg(long)]
        refresh: bool,
        /// Max models to scrape this run. The one-time manual seed wants everything; the server
        /// task defaults to 30.
        #[arg(long, default_value = "500")]
        enrich_max: usize,
        #[arg(long, default_value = "https://us-api.tokenhub.com/v1")]
        base_url: String,
    },
}

#[derive(Subcommand)]
enum BrandCmd {
    Add {
        #[arg(long)]
        slug: String,
        #[arg(long)]
        name: String,
        #[arg(long)]
        api_key_env: Option<String>,
        #[arg(long)]
        base_url: Option<String>,
        /// Selection priority — lower = tried first (default 0)
        #[arg(long, default_value = "0")]
        priority: i16,
        /// Traffic weight for load distribution (default 1.0, higher = more traffic)
        #[arg(long, default_value = "1.0")]
        traffic_weight: f64,
        /// ISO currency the model prices are denominated in (default USD; converted to USD
        /// for scoring/reporting via live FX rates)
        #[arg(long, default_value = "USD")]
        price_currency: String,
    },
    List,
    Disable {
        #[arg(long)]
        slug: String,
    },
    Enable {
        #[arg(long)]
        slug: String,
    },
    /// Set selection priority (lower = tried first, default 0)
    SetPriority {
        #[arg(long)]
        slug: String,
        #[arg(long)]
        priority: i16,
    },
    /// Set traffic weight for load distribution (1.0 = default, higher = more traffic)
    SetTrafficWeight {
        #[arg(long)]
        slug: String,
        #[arg(long)]
        weight: f64,
    },
    /// Manage API keys (multiple accounts) for a brand
    Key {
        #[command(subcommand)]
        action: BrandKeyCmd,
    },
}

#[derive(Subcommand)]
enum BrandKeyCmd {
    /// Add an API key (account) for a brand
    Add {
        /// Brand slug
        #[arg(long)]
        brand: String,
        /// Environment variable name holding the API key secret
        #[arg(long)]
        api_key_env: String,
        /// Selection priority — lower = tried first (default 0)
        #[arg(long, default_value = "0")]
        priority: i16,
    },
    /// List all API keys for a brand
    List {
        #[arg(long)]
        brand: String,
    },
    /// Remove an API key from a brand
    Remove {
        #[arg(long)]
        brand: String,
        /// Environment variable name of the key to remove
        #[arg(long)]
        api_key_env: String,
    },
}

#[derive(Subcommand)]
enum ModelCmd {
    /// Set or clear the concurrent-call cap per model/key.
    SetCap {
        #[arg(long)]
        slug: String,
        #[arg(long)]
        max_in_flight: Option<u32>,
    },
    Add {
        #[arg(long)]
        brand: String,
        #[arg(long)]
        slug: String,
        #[arg(long)]
        display_name: Option<String>,
        #[arg(long)]
        max_ctx: u32,
        #[arg(long)]
        max_output: Option<u32>,
        #[arg(long)]
        price_in: Option<f64>,
        #[arg(long)]
        price_out: Option<f64>,
        #[arg(long)]
        tpm: Option<u32>,
        #[arg(long)]
        rpm: Option<u32>,
        #[arg(long)]
        json_mode: bool,
        #[arg(long)]
        function_calling: bool,
        /// Exact `reasoning_effort` literal to send to the provider for this model (e.g. "none",
        /// "low"). Confirmed per-model — acceptance of the param doesn't mean it's effective, so
        /// this must be the one value known to actually work. Omit if the model doesn't take one.
        #[arg(long)]
        reasoning_effort_value: Option<String>,
        #[arg(long)]
        quality: Option<f64>,
        #[arg(long)]
        latency_ms: Option<u32>,
        #[arg(long)]
        notes: Option<String>,
        /// Category tag: text, code, embedding, vision, audio, moderation
        #[arg(long)]
        category: Option<String>,
        /// Supported language codes (ISO 639-1, comma-separated, e.g. "en,fr"). Omit for
        /// unrestricted (model accepts any language).
        #[arg(long, value_delimiter = ',')]
        languages: Option<Vec<String>>,
    },
    List,
    Disable {
        #[arg(long)]
        slug: String,
    },
    Enable {
        #[arg(long)]
        slug: String,
    },
    /// Bulk import from JSON file
    Import {
        #[arg(long)]
        file: String,
    },
}

#[derive(Subcommand)]
enum RuleCmd {
    Add {
        #[arg(long)]
        step: String,
        #[arg(long)]
        model: String,
        #[arg(long)]
        priority: i16,
        #[arg(long)]
        max_ctx: Option<u32>,
        #[arg(long)]
        fn_call: bool,
    },
    List {
        #[arg(long)]
        step: Option<String>,
    },
    Remove {
        #[arg(long)]
        id: Uuid,
    },
}

#[derive(Subcommand)]
enum GroupCmd {
    /// Set latency ceilings; omitted flags preserve the current setting.
    SetLatency {
        #[arg(long)]
        slug: String,
        #[arg(long)]
        max_latency_ms: Option<u32>,
        #[arg(long)]
        max_latency_ratio: Option<f64>,
        #[arg(long)]
        clear: bool,
    },
    /// Create a new group
    Add {
        #[arg(long)]
        slug: String,
        #[arg(long)]
        name: String,
        #[arg(long)]
        description: Option<String>,
    },
    /// List all groups
    List,
    /// Enable a group (by slug)
    Enable {
        #[arg(long)]
        slug: String,
    },
    /// Disable a group (by slug)
    Disable {
        #[arg(long)]
        slug: String,
    },
    /// Delete a group (by slug; also removes all its members)
    Delete {
        #[arg(long)]
        slug: String,
    },
    /// Set this group's cost/latency/quality scoring-weight overrides (see
    /// `SelectRequest.cost_weight` etc. for the precedence/renormalization contract). A group
    /// represents a stable task (e.g. "detector", "worker") whose quality/speed/price tradeoff
    /// doesn't change per call, so it's configured once here instead of every caller resending
    /// it. Only the flags you pass are changed — omitted ones keep their current value.
    SetWeights {
        #[arg(long)]
        slug: String,
        #[arg(long)]
        cost_weight: Option<f32>,
        #[arg(long)]
        latency_weight: Option<f32>,
        #[arg(long)]
        quality_weight: Option<f32>,
        /// Reset all three overrides to unset (built-in defaults apply), ignoring any of the
        /// three weight flags above if also passed.
        #[arg(long)]
        clear: bool,
    },
    /// Toggle prompt-cache stickiness for this group (see `Group.sticky_model`). When on, the
    /// selector nudges consecutive calls toward the model that served this group's last call, so
    /// a large repeated prompt prefix (e.g. the detector's system prompt) stays cache-warm — a
    /// bounded bonus that still yields to heatroom rotation under load.
    SetSticky {
        #[arg(long)]
        slug: String,
        /// `--enabled` turns it on; omit (or `--enabled=false`) turns it off.
        #[arg(long, action = clap::ArgAction::Set, default_value_t = true)]
        enabled: bool,
    },
    /// Manage models within a group
    Member {
        #[command(subcommand)]
        action: GroupMemberCmd,
    },
}

#[derive(Subcommand)]
enum GroupMemberCmd {
    /// Add a model to a group
    Add {
        /// Group slug or UUID
        #[arg(long)]
        group: String,
        /// Model slug
        #[arg(long)]
        model: String,
        /// Lower = tried first within group (default 0)
        #[arg(long, default_value = "0")]
        priority: i16,
    },
    /// Remove a model from a group
    Remove {
        #[arg(long)]
        group: String,
        #[arg(long)]
        model: String,
    },
    /// List members of a group
    List {
        #[arg(long)]
        group: String,
    },
}

fn open_storage(cli: &Cli) -> Arc<dyn CatalogStorage> {
    match cli.storage.as_str() {
        "postgres" | "postgresql" => {
            let url = cli
                .database_url
                .clone()
                .expect("--database-url required for postgres");
            Arc::new(PostgresStorage::connect(&url).expect("PostgreSQL connect failed"))
        }
        _ => Arc::new(SqliteStorage::open(&cli.db_path).expect("SQLite open failed")),
    }
}

fn find_brand(storage: &Arc<dyn CatalogStorage>, slug: &str) -> Brand {
    storage
        .load_brands()
        .unwrap()
        .into_iter()
        .find(|b| b.slug == slug)
        .unwrap_or_else(|| panic!("brand '{slug}' not found - add it first with: proviz brand add"))
}

fn find_model(storage: &Arc<dyn CatalogStorage>, slug: &str) -> Model {
    storage
        .load_models()
        .unwrap()
        .into_iter()
        .find(|m| m.slug == slug)
        .unwrap_or_else(|| panic!("model '{slug}' not found - add it first with: proviz model add"))
}

fn find_group(storage: &Arc<dyn CatalogStorage>, slug_or_id: &str) -> Group {
    let groups = storage.load_groups().unwrap();
    if let Ok(id) = slug_or_id.parse::<Uuid>() {
        groups
            .into_iter()
            .find(|g| g.id == id)
            .unwrap_or_else(|| panic!("group '{slug_or_id}' not found"))
    } else {
        groups
            .into_iter()
            .find(|g| g.slug == slug_or_id)
            .unwrap_or_else(|| {
                panic!("group '{slug_or_id}' not found - add it with: proviz group add")
            })
    }
}

fn main() {
    dotenvy::dotenv().ok();
    let cli = Cli::parse();
    let storage = open_storage(&cli);

    match cli.cmd {
        Command::Brand { action } => match action {
            BrandCmd::Add {
                slug,
                name,
                api_key_env,
                base_url,
                priority,
                traffic_weight,
                price_currency,
            } => {
                let brand = Brand {
                    id: Uuid::new_v4(),
                    slug: slug.clone(),
                    name: name.clone(),
                    base_url,
                    is_active: true,
                    priority,
                    created_at: chrono::Utc::now(),
                    traffic_weight,
                    endpoints: None,
                    price_currency,
                };
                storage.insert_brand(&brand).unwrap();
                if let Some(env) = api_key_env {
                    storage
                        .insert_brand_api_key(&BrandApiKey {
                            id: Uuid::new_v4(),
                            brand_id: brand.id,
                            api_key_env: env.clone(),
                            priority: 0,
                            is_active: true,
                            created_at: chrono::Utc::now(),
                        })
                        .unwrap();
                    println!("brand '{slug}' added (id={}) with key '{env}'", brand.id);
                } else {
                    println!("brand '{slug}' added (id={})", brand.id);
                }
            }
            BrandCmd::List => {
                let mut brands = storage.load_brands().unwrap();
                brands.sort_by_key(|b| b.priority);
                println!(
                    "{:<36}  {:<15}  {:<20}  {:>4}  {:>7}  active",
                    "id", "slug", "name", "prio", "weight"
                );
                println!("{}", "-".repeat(98));
                for b in brands {
                    println!(
                        "{:<36}  {:<15}  {:<20}  {:>4}  {:>7.2}  {}",
                        b.id, b.slug, b.name, b.priority, b.traffic_weight, b.is_active
                    );
                }
            }
            BrandCmd::Disable { slug } => {
                let b = find_brand(&storage, &slug);
                storage.set_brand_active(b.id, false).unwrap();
                println!("brand '{slug}' disabled");
            }
            BrandCmd::SetPriority { slug, priority } => {
                let mut b = find_brand(&storage, &slug);
                b.priority = priority;
                storage.insert_brand(&b).unwrap();
                println!("brand '{slug}' priority set to {priority}");
            }
            BrandCmd::Enable { slug } => {
                let b = find_brand(&storage, &slug);
                storage.set_brand_active(b.id, true).unwrap();
                println!("brand '{slug}' enabled");
            }
            BrandCmd::SetTrafficWeight { slug, weight } => {
                let mut b = find_brand(&storage, &slug);
                b.traffic_weight = weight;
                storage.insert_brand(&b).unwrap();
                println!("brand '{slug}' traffic_weight set to {weight:.2}");
            }
            BrandCmd::Key { action } => match action {
                BrandKeyCmd::Add {
                    brand,
                    api_key_env,
                    priority,
                } => {
                    let b = find_brand(&storage, &brand);
                    let key = BrandApiKey {
                        id: Uuid::new_v4(),
                        brand_id: b.id,
                        api_key_env: api_key_env.clone(),
                        priority,
                        is_active: true,
                        created_at: chrono::Utc::now(),
                    };
                    storage.insert_brand_api_key(&key).unwrap();
                    println!(
                        "key '{api_key_env}' added for brand '{brand}' (id={}, priority={priority})",
                        key.id
                    );
                }
                BrandKeyCmd::List { brand } => {
                    let b = find_brand(&storage, &brand);
                    let mut keys = storage.load_all_brand_api_keys().unwrap();
                    keys.retain(|k| k.brand_id == b.id);
                    keys.sort_by_key(|k| k.priority);
                    println!("{:<36}  {:<30}  {:>4}  active", "id", "api_key_env", "prio");
                    println!("{}", "-".repeat(80));
                    for k in keys {
                        println!(
                            "{:<36}  {:<30}  {:>4}  {}",
                            k.id, k.api_key_env, k.priority, k.is_active
                        );
                    }
                }
                BrandKeyCmd::Remove { brand, api_key_env } => {
                    let b = find_brand(&storage, &brand);
                    let keys = storage.load_all_brand_api_keys().unwrap();
                    let key = keys
                        .into_iter()
                        .find(|k| k.brand_id == b.id && k.api_key_env == api_key_env)
                        .unwrap_or_else(|| {
                            eprintln!("no key '{api_key_env}' found for brand '{brand}'");
                            std::process::exit(1);
                        });
                    storage.delete_brand_api_key(key.id).unwrap();
                    println!("key '{api_key_env}' removed from brand '{brand}'");
                }
            },
        },

        Command::Model { action } => match action {
            ModelCmd::Add {
                brand,
                slug,
                display_name,
                max_ctx,
                max_output,
                price_in,
                price_out,
                tpm,
                rpm,
                json_mode,
                function_calling,
                reasoning_effort_value,
                quality,
                latency_ms,
                notes,
                category,
                languages,
            } => {
                let brand_rec = find_brand(&storage, &brand);
                let display = display_name.unwrap_or_else(|| slug.clone());
                let model = Model {
                    max_in_flight: None,
                    id: Uuid::new_v4(),
                    brand_id: brand_rec.id,
                    slug: slug.clone(),
                    display_name: display,
                    max_context_tokens: max_ctx,
                    max_output_tokens: max_output,
                    supports_function_calling: function_calling,
                    supports_json_mode: json_mode,
                    reasoning_effort_value,
                    price_input_per_1m: price_in,
                    price_output_per_1m: price_out,
                    tpm_limit: tpm,
                    rpm_limit: rpm,
                    rpd_limit: None,
                    tpd_limit: None,
                    tpm_limit_month: None,
                    rps_limit: None,
                    quality_score: quality,
                    avg_latency_ms: latency_ms,
                    is_enabled: true,
                    notes,
                    category,
                    created_at: chrono::Utc::now(),
                    batch_price_multiplier: None,
                    diarization: None,
                    streaming: None,
                    http_batch: None,
                    word_timestamps: None,
                    base_url: None,
                    supported_languages: languages,
                    canonical_key: None,
                    price_synced_at: None,
                    trains_on_data: None,
                    retains_data: None,
                    price_cached_input_per_1m: None,
                };
                storage.insert_model(&model).unwrap();
                println!("model '{slug}' added (id={})", model.id);
            }
            ModelCmd::SetCap {
                slug,
                max_in_flight,
            } => {
                let model = find_model(&storage, &slug);
                storage.set_model_cap(model.id, max_in_flight).unwrap();
                println!("model cap updated");
            }
            ModelCmd::List => {
                let models = storage.load_models().unwrap();
                let brands: std::collections::HashMap<Uuid, String> = storage
                    .load_brands()
                    .unwrap()
                    .into_iter()
                    .map(|b| (b.id, b.slug))
                    .collect();
                println!(
                    "{:<36}  {:<15}  {:<35}  {:>8}  {:>7}  {:>7}  en",
                    "id", "brand", "slug", "ctx_k", "q", "lat_ms"
                );
                println!("{}", "-".repeat(115));
                for m in models {
                    let brand_slug = brands.get(&m.brand_id).map(|s| s.as_str()).unwrap_or("?");
                    println!(
                        "{:<36}  {:<15}  {:<35}  {:>8}  {:>7}  {:>7}  {}",
                        m.id,
                        brand_slug,
                        m.slug,
                        m.max_context_tokens / 1000,
                        m.quality_score
                            .map(|q| format!("{:.2}", q))
                            .unwrap_or("-".into()),
                        m.avg_latency_ms
                            .map(|v| v.to_string())
                            .unwrap_or("-".into()),
                        if m.is_enabled { "✓" } else { "✗" },
                    );
                }
            }
            ModelCmd::Disable { slug } => {
                let m = find_model(&storage, &slug);
                storage.set_model_enabled(m.id, false).unwrap();
                println!("model '{slug}' disabled");
            }
            ModelCmd::Enable { slug } => {
                let m = find_model(&storage, &slug);
                storage.set_model_enabled(m.id, true).unwrap();
                println!("model '{slug}' enabled");
            }
            ModelCmd::Import { file } => {
                let content =
                    std::fs::read_to_string(&file).unwrap_or_else(|_| panic!("cannot read {file}"));
                let models: Vec<serde_json::Value> = serde_json::from_str(&content).unwrap();
                let brands: std::collections::HashMap<String, Brand> = storage
                    .load_brands()
                    .unwrap()
                    .into_iter()
                    .map(|b| (b.slug.clone(), b))
                    .collect();
                let mut count = 0;
                for v in models {
                    let brand_slug = v["brand"].as_str().unwrap();
                    let brand = brands
                        .get(brand_slug)
                        .unwrap_or_else(|| panic!("brand '{brand_slug}' not found"));
                    let slug = v["slug"].as_str().unwrap().to_string();
                    let model = Model {
                        max_in_flight: v["max_in_flight"].as_u64().map(|v| v as u32),
                        id: Uuid::new_v4(),
                        brand_id: brand.id,
                        slug: slug.clone(),
                        display_name: v["display_name"].as_str().unwrap_or(&slug).to_string(),
                        max_context_tokens: v["max_context_tokens"].as_u64().unwrap() as u32,
                        max_output_tokens: v["max_output_tokens"].as_u64().map(|v| v as u32),
                        supports_function_calling: v["supports_function_calling"]
                            .as_bool()
                            .unwrap_or(false),
                        supports_json_mode: v["supports_json_mode"].as_bool().unwrap_or(false),
                        reasoning_effort_value: v["reasoning_effort_value"]
                            .as_str()
                            .map(|s| s.to_string()),
                        price_input_per_1m: v["price_input_per_1m"].as_f64(),
                        price_output_per_1m: v["price_output_per_1m"].as_f64(),
                        tpm_limit: v["tpm_limit"].as_u64().map(|v| v as u32),
                        rpm_limit: v["rpm_limit"].as_u64().map(|v| v as u32),
                        rpd_limit: v["rpd_limit"].as_u64().map(|v| v as u32),
                        tpd_limit: v["tpd_limit"].as_u64(),
                        tpm_limit_month: v["tpm_limit_month"].as_u64(),
                        rps_limit: v["rps_limit"].as_f64(),
                        quality_score: v["quality_score"].as_f64(),
                        avg_latency_ms: v["avg_latency_ms"].as_u64().map(|v| v as u32),
                        is_enabled: v["is_enabled"].as_bool().unwrap_or(true),
                        notes: v["notes"].as_str().map(|s| s.to_string()),
                        category: v["category"].as_str().map(|s| s.to_string()),
                        created_at: chrono::Utc::now(),
                        batch_price_multiplier: v["batch_price_multiplier"].as_f64(),
                        diarization: v["diarization"].as_bool(),
                        streaming: v["streaming"].as_bool(),
                        http_batch: v["http_batch"].as_bool(),
                        word_timestamps: v["word_timestamps"].as_bool(),
                        base_url: v["base_url"].as_str().map(|s| s.to_string()),
                        supported_languages: v["supported_languages"].as_array().map(|arr| {
                            arr.iter()
                                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                                .collect()
                        }),
                        canonical_key: v["canonical_key"].as_str().map(|s| s.to_string()),
                        price_synced_at: v["price_synced_at"].as_str().and_then(|s| s.parse().ok()),
                        trains_on_data: v["trains_on_data"].as_bool(),
                        retains_data: v["retains_data"].as_bool(),
                        price_cached_input_per_1m: v["price_cached_input_per_1m"].as_f64(),
                    };
                    storage.insert_model(&model).unwrap();
                    count += 1;
                }
                println!("{count} models imported from {file}");
            }
        },

        Command::Rule { action } => match action {
            RuleCmd::Add {
                step,
                model,
                priority,
                max_ctx,
                fn_call,
            } => {
                let m = find_model(&storage, &model);
                let rule = SelectionRule {
                    id: Uuid::new_v4(),
                    step: step.clone(),
                    model_id: m.id,
                    priority,
                    max_ctx_tokens: max_ctx,
                    requires_fn_call: fn_call,
                    is_enabled: true,
                };
                storage.insert_rule(&rule).unwrap();
                println!("rule added for step='{step}' model='{model}' priority={priority}");
            }
            RuleCmd::List { step } => {
                let step_filter = step.as_deref().unwrap_or("*");
                let rules = storage.load_selection_rules(step_filter).unwrap();
                let models: std::collections::HashMap<Uuid, String> = storage
                    .load_models()
                    .unwrap()
                    .into_iter()
                    .map(|m| (m.id, m.slug))
                    .collect();
                println!(
                    "{:<36}  {:<12}  {:<35}  {:>4}  {:>8}  fn_call  en",
                    "id", "step", "model", "prio", "max_ctx"
                );
                println!("{}", "-".repeat(110));
                for r in rules {
                    let model_slug = models.get(&r.model_id).map(|s| s.as_str()).unwrap_or("?");
                    println!(
                        "{:<36}  {:<12}  {:<35}  {:>4}  {:>8}  {:<7}  {}",
                        r.id,
                        r.step,
                        model_slug,
                        r.priority,
                        r.max_ctx_tokens
                            .map(|v| v.to_string())
                            .unwrap_or("-".into()),
                        if r.requires_fn_call { "✓" } else { "✗" },
                        if r.is_enabled { "✓" } else { "✗" },
                    );
                }
            }
            RuleCmd::Remove { id } => {
                storage.delete_rule(id).unwrap();
                println!("rule {id} removed");
            }
        },

        Command::Group { action } => match action {
            GroupCmd::Add {
                slug,
                name,
                description,
            } => {
                let group = Group {
                    max_latency_ms: None,
                    max_latency_ratio: None,
                    id: Uuid::new_v4(),
                    slug: slug.clone(),
                    name: name.clone(),
                    description,
                    is_active: true,
                    created_at: chrono::Utc::now(),
                    cost_weight_override: None,
                    latency_weight_override: None,
                    quality_weight_override: None,
                    sticky_model: false,
                };
                storage.insert_group(&group).unwrap();
                println!("group '{slug}' added (id={})", group.id);
            }
            GroupCmd::SetWeights {
                slug,
                cost_weight,
                latency_weight,
                quality_weight,
                clear,
            } => {
                let g = find_group(&storage, &slug);
                let resolve = |flag: Option<f32>, current: Option<f32>| {
                    if clear {
                        None
                    } else {
                        flag.or(current)
                    }
                };
                storage
                    .set_group_weights(
                        g.id,
                        resolve(cost_weight, g.cost_weight_override),
                        resolve(latency_weight, g.latency_weight_override),
                        resolve(quality_weight, g.quality_weight_override),
                    )
                    .unwrap();
                println!("group '{slug}' weight overrides updated");
            }
            GroupCmd::SetSticky { slug, enabled } => {
                let g = find_group(&storage, &slug);
                storage.set_group_sticky(g.id, enabled).unwrap();
                println!(
                    "group '{slug}' prompt-cache stickiness {}",
                    if enabled { "ENABLED" } else { "disabled" }
                );
            }
            GroupCmd::SetLatency {
                slug,
                max_latency_ms,
                max_latency_ratio,
                clear,
            } => {
                assert!(
                    max_latency_ratio.is_none_or(|v| v.is_finite() && v >= 1.0),
                    "ratio must be >= 1"
                );
                assert!(max_latency_ms != Some(0), "latency must be positive");
                let g = find_group(&storage, &slug);
                storage
                    .set_group_latency(
                        g.id,
                        if clear {
                            None
                        } else {
                            max_latency_ms.or(g.max_latency_ms)
                        },
                        if clear {
                            None
                        } else {
                            max_latency_ratio.or(g.max_latency_ratio)
                        },
                    )
                    .unwrap();
                println!("group latency policy updated");
            }
            GroupCmd::List => {
                let groups = storage.load_groups().unwrap();
                println!("{:<36}  {:<20}  {:<30}  active", "id", "slug", "name");
                println!("{}", "-".repeat(95));
                for g in groups {
                    println!(
                        "{:<36}  {:<20}  {:<30}  {}",
                        g.id, g.slug, g.name, g.is_active
                    );
                }
            }
            GroupCmd::Enable { slug } => {
                let g = find_group(&storage, &slug);
                storage.set_group_active(g.id, true).unwrap();
                println!("group '{slug}' enabled");
            }
            GroupCmd::Disable { slug } => {
                let g = find_group(&storage, &slug);
                storage.set_group_active(g.id, false).unwrap();
                println!("group '{slug}' disabled");
            }
            GroupCmd::Delete { slug } => {
                let g = find_group(&storage, &slug);
                storage.delete_group(g.id).unwrap();
                println!("group '{slug}' deleted");
            }
            GroupCmd::Member { action } => match action {
                GroupMemberCmd::Add {
                    group,
                    model,
                    priority,
                } => {
                    let g = find_group(&storage, &group);
                    let m = find_model(&storage, &model);
                    let member = GroupMember {
                        id: Uuid::new_v4(),
                        group_id: g.id,
                        model_id: m.id,
                        priority,
                        is_enabled: true,
                    };
                    storage.insert_group_member(&member).unwrap();
                    println!("model '{model}' added to group '{group}' (priority={priority})");
                }
                GroupMemberCmd::Remove { group, model } => {
                    let g = find_group(&storage, &group);
                    let m = find_model(&storage, &model);
                    storage.remove_group_member(g.id, m.id).unwrap();
                    println!("model '{model}' removed from group '{group}'");
                }
                GroupMemberCmd::List { group } => {
                    let g = find_group(&storage, &group);
                    let all_members = storage.load_all_group_members().unwrap();
                    let members: Vec<_> = all_members
                        .into_iter()
                        .filter(|m| m.group_id == g.id)
                        .collect();
                    let models: std::collections::HashMap<Uuid, String> = storage
                        .load_models()
                        .unwrap()
                        .into_iter()
                        .map(|m| (m.id, m.slug))
                        .collect();
                    println!(
                        "{:<36}  {:<35}  {:>4}  en",
                        "model_id", "model_slug", "prio"
                    );
                    println!("{}", "-".repeat(85));
                    for member in members {
                        let slug = models
                            .get(&member.model_id)
                            .map(|s| s.as_str())
                            .unwrap_or("?");
                        println!(
                            "{:<36}  {:<35}  {:>4}  {}",
                            member.model_id,
                            slug,
                            member.priority,
                            if member.is_enabled { "✓" } else { "✗" }
                        );
                    }
                }
            },
        },

        Command::Select {
            step,
            tokens,
            json_mode,
            fn_call,
            quality_min,
            group_id,
            group_name,
            require_no_training,
            cost_weight,
            latency_weight,
            quality_weight,
            pin_model,
        } => {
            let selector = Selector::new(storage);
            selector.reload().unwrap();
            let req = SelectRequest {
                estimated_output_tokens: None,
                max_latency_ms: None,
                max_latency_ratio: None,
                pin_wait: false,
                step: step.clone(),
                estimated_tokens: tokens,
                requires_fn_call: fn_call,
                requires_json_mode: json_mode,
                requires_streaming: None,
                quality_min,
                exclude_ids: vec![],
                categories: vec![],
                languages: vec![],
                group_id,
                group_name,
                use_member_priority: true,
                max_wait_ms: None,
                require_no_training,
                cost_weight,
                latency_weight,
                quality_weight,
                pin_model,
            };
            match selector.select(&req) {
                Ok(c) => {
                    println!("selected:");
                    println!("  brand:      {}", c.brand_slug);
                    println!("  model:      {}", c.model_slug);
                    println!("  model_id:   {}", c.model_id);
                    println!(
                        "  api_key_env:{}",
                        c.api_key_env.as_deref().unwrap_or("(none)")
                    );
                    println!("  max_ctx:    {}", c.max_context_tokens);
                    println!("  fn_call:    {}", c.supports_function_calling);
                    println!("  json_mode:  {}", c.supports_json_mode);
                    println!(
                        "  reasoning:  {}",
                        c.reasoning_effort_value.as_deref().unwrap_or("(none)")
                    );
                    if let Some(cost) = c.estimated_input_cost_usd {
                        println!("  est_cost:   ${:.6}", cost);
                    }
                }
                Err(e) => {
                    eprintln!("no model selected: {e}");
                    std::process::exit(1);
                }
            }
        }

        Command::Reload => {
            let base = cli.server.as_deref().unwrap_or_else(|| {
                eprintln!(
                    "error: --server required (use the port printed by proviz-server on startup)"
                );
                eprintln!("       e.g. proviz reload --server http://localhost:43912");
                std::process::exit(1);
            });
            let url = format!("{base}/catalog/reload");
            let resp = reqwest::blocking::Client::new()
                .post(&url)
                .send()
                .unwrap_or_else(|e| panic!("request failed: {e}"));
            println!("{}", resp.text().unwrap());
        }

        Command::Seed {
            dir,
            update_limits,
            disable_missing,
        } => {
            load_providers(&storage, &dir, update_limits, disable_missing);
        }

        Command::Providers { action } => match action {
            ProvidersCmd::Load {
                dir,
                update_limits,
                disable_missing,
            } => {
                load_providers(&storage, &dir, update_limits, disable_missing);
            }
            ProvidersCmd::List { dir } => {
                list_providers(&dir);
            }
            ProvidersCmd::SyncOpenrouter {
                dir,
                dry_run,
                base_url,
            } => {
                if dry_run {
                    match proviz_elekto_core::openrouter_sync::fetch_preview(&base_url) {
                        Ok(entries) => {
                            println!("{}", serde_json::to_string_pretty(&entries).unwrap());
                            eprintln!(
                                "\n{} models fetched (dry run — nothing written)",
                                entries.len()
                            );
                        }
                        Err(e) => {
                            eprintln!("openrouter dry-run fetch failed: {e}");
                            std::process::exit(1);
                        }
                    }
                } else {
                    match proviz_elekto_core::openrouter_sync::sync(storage.as_ref(), &dir, &base_url) {
                        Ok(s) if s.skipped_suspicious => {
                            eprintln!(
                                "openrouter sync: only {} models returned, skipping (nothing written)",
                                s.fetched
                            );
                            std::process::exit(1);
                        }
                        Ok(s) => println!(
                            "openrouter sync: {} fetched, {} brands added, {} models added, {} updated, {} disabled",
                            s.fetched, s.brands_added, s.models_added, s.models_updated, s.models_disabled
                        ),
                        Err(e) => {
                            eprintln!("openrouter sync failed: {e}");
                            std::process::exit(1);
                        }
                    }
                }
            }
            ProvidersCmd::SyncRequesty {
                dir,
                dry_run,
                base_url,
            } => {
                if dry_run {
                    match proviz_elekto_core::requesty_sync::fetch_preview(&base_url) {
                        Ok(entries) => {
                            println!("{}", serde_json::to_string_pretty(&entries).unwrap());
                            eprintln!(
                                "\n{} models fetched (dry run — nothing written)",
                                entries.len()
                            );
                        }
                        Err(e) => {
                            eprintln!("requesty dry-run fetch failed: {e}");
                            std::process::exit(1);
                        }
                    }
                } else {
                    match proviz_elekto_core::requesty_sync::sync(storage.as_ref(), &dir, &base_url) {
                        Ok(s) if s.skipped_suspicious => {
                            eprintln!(
                                "requesty sync: only {} models returned, skipping (nothing written)",
                                s.fetched
                            );
                            std::process::exit(1);
                        }
                        Ok(s) => println!(
                            "requesty sync: {} fetched, {} brands added, {} models added, {} updated, {} disabled",
                            s.fetched, s.brands_added, s.models_added, s.models_updated, s.models_disabled
                        ),
                        Err(e) => {
                            eprintln!("requesty sync failed: {e}");
                            std::process::exit(1);
                        }
                    }
                }
            }
            ProvidersCmd::SyncNousportal {
                dir,
                dry_run,
                base_url,
            } => {
                if dry_run {
                    match proviz_elekto_core::nousportal_sync::fetch_preview(&base_url) {
                        Ok(entries) => {
                            println!("{}", serde_json::to_string_pretty(&entries).unwrap());
                            eprintln!(
                                "\n{} models fetched (dry run — nothing written)",
                                entries.len()
                            );
                        }
                        Err(e) => {
                            eprintln!("nousportal dry-run fetch failed: {e}");
                            std::process::exit(1);
                        }
                    }
                } else {
                    match proviz_elekto_core::nousportal_sync::sync(storage.as_ref(), &dir, &base_url) {
                        Ok(s) if s.skipped_suspicious => {
                            eprintln!(
                                "nousportal sync: only {} models returned, skipping (nothing written)",
                                s.fetched
                            );
                            std::process::exit(1);
                        }
                        Ok(s) => println!(
                            "nousportal sync: {} fetched, {} brands added, {} models added, {} updated, {} disabled",
                            s.fetched, s.brands_added, s.models_added, s.models_updated, s.models_disabled
                        ),
                        Err(e) => {
                            eprintln!("nousportal sync failed: {e}");
                            std::process::exit(1);
                        }
                    }
                }
            }
            ProvidersCmd::SyncOrcarouter {
                dir,
                dry_run,
                enrich_max,
                base_url,
            } => {
                if dry_run {
                    match proviz_elekto_core::orcarouter_sync::fetch_preview(&base_url, enrich_max)
                    {
                        Ok(entries) => {
                            println!("{}", serde_json::to_string_pretty(&entries).unwrap());
                            eprintln!(
                                "\n{} models mapped (dry run — nothing written)",
                                entries.len()
                            );
                        }
                        Err(e) => {
                            eprintln!("orcarouter dry-run fetch failed: {e}");
                            std::process::exit(1);
                        }
                    }
                } else {
                    match proviz_elekto_core::orcarouter_sync::sync(
                        storage.as_ref(),
                        &dir,
                        &base_url,
                        enrich_max,
                    ) {
                        Ok(s) if s.skipped_suspicious => {
                            eprintln!(
                                "orcarouter sync: only {} models returned, skipping (nothing written)",
                                s.fetched
                            );
                            std::process::exit(1);
                        }
                        Ok(s) => println!(
                            "orcarouter sync: {} fetched, {} brands added, {} models added, {} updated, {} disabled, {} enriched",
                            s.fetched, s.brands_added, s.models_added, s.models_updated, s.models_disabled, s.enriched
                        ),
                        Err(e) => {
                            eprintln!("orcarouter sync failed: {e}");
                            std::process::exit(1);
                        }
                    }
                }
            }
            ProvidersCmd::SyncMistral {
                dir,
                dry_run,
                base_url,
                price_url,
            } => {
                use proviz_elekto_core::mistral_sync;
                let outcome = if dry_run {
                    mistral_sync::preview(&dir, &base_url, &price_url).map(|(entries, s)| {
                        println!("{}", serde_json::to_string_pretty(&entries).unwrap());
                        s
                    })
                } else {
                    mistral_sync::sync(storage.as_ref(), &dir, &base_url, &price_url)
                };
                match outcome {
                    Ok(s) if s.skipped_suspicious => {
                        eprintln!(
                            "mistral sync: only {} models returned, nothing written",
                            s.fetched
                        );
                        std::process::exit(1);
                    }
                    Ok(s) => eprintln!(
                        "mistral sync{}: {} fetched, {} added, {} updated, awaiting a price: {:?}",
                        if dry_run { " (dry run)" } else { "" },
                        s.fetched,
                        s.models_added,
                        s.models_updated,
                        s.awaiting_price
                    ),
                    Err(e) => {
                        eprintln!("mistral sync failed: {e}");
                        std::process::exit(1);
                    }
                }
            }
            ProvidersCmd::SyncCloudflare {
                dir,
                dry_run,
                base_url,
            } => {
                if dry_run {
                    match proviz_elekto_core::cloudflare_sync::fetch_preview(&base_url) {
                        Ok(entries) => {
                            println!("{}", serde_json::to_string_pretty(&entries).unwrap())
                        }
                        Err(e) => {
                            eprintln!("cloudflare preview failed: {e}");
                            std::process::exit(1);
                        }
                    }
                } else {
                    match proviz_elekto_core::cloudflare_sync::sync(
                        storage.as_ref(),
                        &dir,
                        &base_url,
                    ) {
                        Ok(s) => println!(
                            "cloudflare sync: {} models, {} added, {} updated, {} disabled",
                            s.fetched, s.models_added, s.models_updated, s.models_disabled
                        ),
                        Err(e) => {
                            eprintln!("cloudflare sync failed: {e}");
                            std::process::exit(1);
                        }
                    }
                }
            }
            ProvidersCmd::SyncTokenhub {
                dir,
                dry_run,
                refresh,
                enrich_max,
                base_url,
            } => {
                if dry_run {
                    match proviz_elekto_core::tokenhub_sync::fetch_preview(&base_url, enrich_max) {
                        Ok(entries) => {
                            println!("{}", serde_json::to_string_pretty(&entries).unwrap());
                            eprintln!(
                                "\n{} models mapped (dry run — nothing written)",
                                entries.len()
                            );
                        }
                        Err(e) => {
                            eprintln!("tokenhub dry-run fetch failed: {e}");
                            std::process::exit(1);
                        }
                    }
                } else {
                    match proviz_elekto_core::tokenhub_sync::sync(
                        storage.as_ref(),
                        &dir,
                        &base_url,
                        enrich_max,
                        refresh,
                    ) {
                        Ok(s) if s.skipped_suspicious => {
                            eprintln!(
                                "tokenhub sync: only {} models returned, skipping (nothing written)",
                                s.fetched
                            );
                            std::process::exit(1);
                        }
                        Ok(s) => println!(
                            "tokenhub sync: {} fetched, {} brands added, {} models added, {} updated, {} disabled, {} scraped",
                            s.fetched, s.brands_added, s.models_added, s.models_updated, s.models_disabled, s.enriched
                        ),
                        Err(e) => {
                            eprintln!("tokenhub sync failed: {e}");
                            std::process::exit(1);
                        }
                    }
                }
            }
        },
    }
}

fn list_providers(dir: &str) {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("cannot read {dir}: {e}");
            return;
        }
    };
    println!("{:<20}  brand.json  models.json", "provider");
    println!("{}", "-".repeat(50));
    for entry in entries.flatten() {
        if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let path = entry.path();
        let has_brand = path.join("brand.json").exists();
        let has_models = path.join("models.json").exists();
        println!(
            "{:<20}  {:<10}  {}",
            name,
            if has_brand { "✓" } else { "✗" },
            if has_models { "✓" } else { "✗" }
        );
    }
}

fn load_providers(
    storage: &Arc<dyn CatalogStorage>,
    dir: &str,
    update_limits: bool,
    disable_missing: bool,
) {
    match proviz_elekto_core::builtin_providers::load_from_dir(
        storage.as_ref(),
        dir,
        update_limits,
        disable_missing,
    ) {
        Ok(s) => println!(
            "providers loaded: {} brands added, {} models added, {} updated, {} skipped, {} disabled",
            s.brands_added, s.models_added, s.models_updated, s.models_skipped, s.models_disabled
        ),
        Err(e) => eprintln!("error loading providers: {e}"),
    }
}
