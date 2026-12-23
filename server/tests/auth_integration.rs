//! PROVIZ_API_TOKEN over HTTP, on the server's real routes.

use std::sync::Arc;
use std::time::Instant;

use proviz_elekto_core::{selector::Selector, storage::CatalogStorage};
use proviz_elekto_storage_sqlite::SqliteStorage;
use proviz_server::{auth, batch, build_router, AppState};
use reqwest::StatusCode;

const TOKEN: &str = "test-token";

async fn serve(token: Option<&str>, required: bool) -> String {
    let storage = SqliteStorage::open_in_memory().expect("in-memory db");
    let state = Arc::new(AppState {
        selector: Arc::new(Selector::new(Arc::new(storage) as Arc<dyn CatalogStorage>)),
        batch_queue: Arc::new(batch::BatchQueue::new(60, 100, "http://127.0.0.1:1".into())),
        started_at: Instant::now(),
        providers_dir: "./providers".into(),
        http: reqwest::Client::new(),
    });
    let app = auth::protect(build_router(state), token.map(str::to_string), required);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

async fn get(url: String, authorization: Option<&str>) -> reqwest::Response {
    let mut req = reqwest::Client::new().get(url);
    if let Some(value) = authorization {
        req = req.header("authorization", value);
    }
    req.send().await.unwrap()
}

#[tokio::test]
async fn a_required_token_guards_everything_but_probes_and_metrics() {
    let base = serve(Some(TOKEN), true).await;
    for wrong in [
        None,
        Some("Bearer nope"),
        Some("Bearer test-tokem"),
        Some("Bearer "),
        Some(TOKEN),
    ] {
        let res = get(format!("{base}/catalog/models"), wrong).await;
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "{wrong:?}");
        assert_eq!(
            res.json::<serde_json::Value>().await.unwrap()["error"],
            "unauthorized"
        );
    }
    let http = reqwest::Client::new();
    for path in [
        "/complete",
        "/select",
        "/usage",
        "/report",
        "/catalog/reload",
        "/batch/submit",
    ] {
        let res = http
            .post(format!("{base}{path}"))
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "{path}");
    }
    for path in ["/health", "/metrics"] {
        assert_eq!(
            get(format!("{base}{path}"), None).await.status(),
            StatusCode::OK,
            "{path}"
        );
    }
    let ok = get(format!("{base}/catalog/models"), Some("Bearer test-token")).await;
    assert_eq!(ok.status(), StatusCode::OK);
}

#[tokio::test]
async fn a_token_not_yet_required_only_counts_the_callers_without_it() {
    let base = serve(Some(TOKEN), false).await;
    assert_eq!(
        get(format!("{base}/fx/rates"), None).await.status(),
        StatusCode::OK
    );
    let metrics = get(format!("{base}/metrics"), None)
        .await
        .text()
        .await
        .unwrap();
    assert!(
        metrics.contains(
            r#"proviz_unauthenticated_requests_total{route="/fx/rates",outcome="allowed"} 1"#
        ),
        "{metrics}"
    );
}

#[tokio::test]
async fn without_a_token_the_server_is_open_and_no_web_page_may_read_it() {
    for blank in [None, Some("  ")] {
        let base = serve(blank, true).await;
        let res = reqwest::Client::new()
            .get(format!("{base}/catalog/models"))
            .header("origin", "https://example.org")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert!(res.headers().get("access-control-allow-origin").is_none());
    }
}
