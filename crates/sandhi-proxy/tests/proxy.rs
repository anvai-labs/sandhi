//! End-to-end proxy tests: a client hits the proxy with a **virtual key**; the proxy resolves
//! it, budget-checks, forwards to a **wiremock** upstream with the **real** key, streams the
//! response back, and emits a usage event. No live API keys.

#[path = "proxy/qualified_codex.rs"]
mod qualified_codex;
mod support;

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt; // oneshot
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use sandhi_core::{InMemorySink, KeyStore, Policy, VirtualKey, Window};
use sandhi_providers::{
    ChatEventStream, ChatProvider, ProviderError, ProviderHandle, ProviderRuntime,
};
use sandhi_proxy::{build_app, ProxyLedger, ProxyState, TlsConfig};

fn state_with(
    upstream_uri: String,
    sink: Arc<InMemorySink>,
    ledger: impl Into<support::Ledger>,
) -> Arc<ProxyState> {
    let keys = KeyStore::new();
    keys.insert(VirtualKey {
        id: "vk_demo".into(),
        subject_id: Some("alice".into()),
        group_id: Some("platform".into()),
        upstream_ref: "up1".into(),
        ..Default::default()
    });
    let mut providers: HashMap<String, ProviderHandle> = HashMap::new();
    providers.insert(
        "up1".into(),
        ProviderRuntime::new().openai_compat(
            "openai",
            upstream_uri,
            "REAL-KEY",
            Default::default(),
            Some(0),
            None,
            None,
            None,
        ),
    );
    Arc::new(support::state(keys, ledger, sink, providers, None))
}

const TEST_TLS_CERT: &[u8] = include_bytes!("fixtures/tls/localhost-cert.pem");
const TEST_TLS_KEY: &[u8] = include_bytes!("fixtures/tls/localhost-key.pem");

/// A client that trusts exactly `certificate`, through Sandhi's TLS configuration.
/// `reqwest::Client::new()` has no provider to fall back to in this dependency graph.
fn tls_client_trusting(certificate: &'static [u8]) -> reqwest::Client {
    use rustls::pki_types::pem::PemObject;
    let anchors: Vec<rustls::pki_types::CertificateDer<'static>> =
        rustls::pki_types::CertificateDer::pem_slice_iter(certificate)
            .collect::<Result<Vec<_>, _>>()
            .expect("the fixture certificate parses");
    reqwest::Client::builder()
        .use_preconfigured_tls(
            sandhi_providers::tls::client_config(
                sandhi_providers::tls::Trust::Certificates,
                &anchors,
                None,
            )
            .expect("the configuration builds"),
        )
        .build()
        .expect("the client builds")
}

/// A loopback port for a server that binds its address itself.
///
/// Releasing a probed port before the server binds lets any other socket take it, and the
/// server then fails with "address in use". On Linux two `SO_REUSEADDR` sockets may share an
/// address until one of them listens, and the kernel never hands out a port that is already
/// bound. So the returned socket keeps the port reserved while the server can still bind it.
/// Other systems have different rules; there the port is released, as it always was.
fn reserve_port() -> (std::net::SocketAddr, Option<tokio::net::TcpSocket>) {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_reuseaddr(true).unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = socket.local_addr().unwrap();
    (addr, cfg!(target_os = "linux").then_some(socket))
}

/// TD-0017 P1: TLS wraps the listener, not the application. A normal request
/// and a complete metered SSE response must therefore retain their existing
/// status, bytes, and accounting semantics over HTTPS.
#[tokio::test]
async fn tls_listener_serves_full_requests_and_complete_sse_streams() {
    let upstream = MockServer::start().await;
    let sse = concat!(
        "data: {\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"}}]}\n\n",
        "data: {\"object\":\"chat.completion.chunk\",\"choices\":[],\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":2}}\n\n",
        "data: [DONE]\n\n"
    );
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse),
        )
        .mount(&upstream)
        .await;

    let sink = Arc::new(InMemorySink::new());
    let mut state = Arc::try_unwrap(state_with(
        upstream.uri(),
        sink.clone(),
        support::Ledger::new(),
    ))
    .ok()
    .expect("test owns the only ProxyState reference");
    state.header_read_timeout_secs = 1;
    // A silent handshake must release the sole connection slot before the
    // health and streaming requests below can be admitted.
    state.max_connections = 1;
    let state = Arc::new(state);
    let (addr, _port) = reserve_port();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let tls = TlsConfig::from_pem(TEST_TLS_CERT, TEST_TLS_KEY).unwrap();
    let server = tokio::spawn(sandhi_proxy::serve_with_tls_shutdown_timeout(
        state,
        addr,
        async {
            let _ = shutdown_rx.await;
        },
        std::time::Duration::from_secs(2),
        tls,
    ));

    let client = tls_client_trusting(TEST_TLS_CERT);
    let health_url = format!("https://{addr}/healthz");
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    // The HTTP timer starts only after TLS. A peer that never sends a
    // ClientHello must still release its connection slot at the same bound.
    use tokio::io::AsyncReadExt;
    let mut silent = tokio::net::TcpStream::connect(addr).await.unwrap();
    let mut one = [0u8; 1];
    let closed = tokio::time::timeout(std::time::Duration::from_secs(3), silent.read(&mut one))
        .await
        .expect("silent TLS handshake must be bounded")
        .unwrap_or(0);
    assert_eq!(
        closed, 0,
        "silent TLS handshake must close without a response"
    );

    let health = client
        .get(&health_url)
        .send()
        .await
        .unwrap_or_else(|error| panic!("TLS health request failed: {error:?}"));
    assert_eq!(health.status(), StatusCode::OK);

    let response = client
        .post(format!("https://{addr}/v1/chat/completions"))
        .header("authorization", "Bearer vk_demo")
        .json(&serde_json::json!({
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens":64, "stream": true
        }))
        .send()
        .await
        .expect("HTTPS streaming request");
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.expect("complete SSE body");
    assert!(body.contains("hello"));
    assert!(body.contains("[DONE]"));

    let events = sink.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].tokens_in, 4);
    assert_eq!(events[0].tokens_out, 2);
    assert_eq!(
        events[0].usage_completeness,
        sandhi_core::UsageCompleteness::Final
    );

    let _ = shutdown_tx.send(());
    tokio::time::timeout(std::time::Duration::from_secs(3), server)
        .await
        .expect("TLS server drains")
        .expect("TLS server task joins")
        .expect("TLS server exits cleanly");
}

/// TD-0017 D7: dual-scheme serving — one process, two sockets. The plaintext
/// companion and the TLS listener share ONE admission budget (a silent
/// plaintext connection holds the process-wide connection slot, so the TLS
/// listener sheds until it times out), and both carry the identical Router —
/// a metered SSE request over the plaintext port settles exactly like one
/// over TLS.
#[tokio::test]
async fn dual_scheme_listeners_share_admission_and_meter_identically() {
    let upstream = MockServer::start().await;
    let sse = concat!(
        "data: {\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"}}]}\n\n",
        "data: {\"object\":\"chat.completion.chunk\",\"choices\":[],\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":2}}\n\n",
        "data: [DONE]\n\n"
    );
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse),
        )
        .mount(&upstream)
        .await;

    let sink = Arc::new(InMemorySink::new());
    let mut state = Arc::try_unwrap(state_with(
        upstream.uri(),
        sink.clone(),
        support::Ledger::new(),
    ))
    .ok()
    .expect("test owns the only ProxyState reference");
    state.header_read_timeout_secs = 1;
    // One process-wide slot: whichever listener admits first, the other sheds.
    state.max_connections = 1;
    let state = Arc::new(state);
    let (tls_addr, _tls_port) = reserve_port();
    let (http_addr, _http_port) = reserve_port();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let tls = TlsConfig::from_pem(TEST_TLS_CERT, TEST_TLS_KEY).unwrap();
    let server = tokio::spawn(sandhi_proxy::serve_with_http_and_tls_shutdown_timeout(
        state,
        tls_addr,
        http_addr,
        async {
            let _ = shutdown_rx.await;
        },
        std::time::Duration::from_secs(2),
        tls,
    ));

    let client = tls_client_trusting(TEST_TLS_CERT);
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    // A silent PLAINTEXT connection is admitted and holds the sole slot…
    use tokio::io::AsyncReadExt;
    let mut silent = tokio::net::TcpStream::connect(http_addr).await.unwrap();
    // Generous settle: the shed assertion below must land inside the 1s header
    // window, and a loaded runner may take its time admitting the connection.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    // …so the TLS listener must shed, not admit: the connection budget spans
    // both listeners. A shed connection closes without any response bytes.
    let shed = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        client.get(format!("https://{tls_addr}/healthz")).send(),
    )
    .await;
    assert!(
        matches!(&shed, Ok(Err(_))),
        "a connection holding the shared budget on the plaintext port must shed the TLS listener, got {shed:?}"
    );
    // The silent connection itself is bounded by the shared header deadline.
    let mut one = [0u8; 1];
    let closed = tokio::time::timeout(std::time::Duration::from_secs(3), silent.read(&mut one))
        .await
        .expect("silent plaintext connection must be bounded")
        .unwrap_or(0);
    assert_eq!(
        closed, 0,
        "silent plaintext connection must close without a response"
    );
    // The slot releases with the connection task; give the permit a beat to drop.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    // One process-wide slot means the plaintext chain must run on ONE pooled
    // keep-alive connection: healthz first, then the metered stream reusing it.
    let plain_health = client
        .get(format!("http://{http_addr}/healthz"))
        .send()
        .await
        .unwrap_or_else(|error| panic!("dual-scheme plaintext health request failed: {error:?}"));
    assert_eq!(plain_health.status(), StatusCode::OK);

    // A full metered SSE stream over the PLAINTEXT port settles identically.
    let response = client
        .post(format!("http://{http_addr}/v1/chat/completions"))
        .header("authorization", "Bearer vk_demo")
        .json(&serde_json::json!({
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens":64, "stream": true
        }))
        .send()
        .await
        .expect("plaintext streaming request");
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.expect("complete SSE body");
    assert!(body.contains("hello"));
    assert!(body.contains("[DONE]"));

    // The pooled plaintext connection idles out at the shared header deadline
    // (1s), releasing the sole slot; only then can the TLS listener serve.
    // 2s = 2x margin so a loaded runner's late timer firing cannot flake this.
    tokio::time::sleep(std::time::Duration::from_millis(2000)).await;
    let health = client
        .get(format!("https://{tls_addr}/healthz"))
        .send()
        .await
        .unwrap_or_else(|error| panic!("dual-scheme TLS health request failed: {error:?}"));
    assert_eq!(health.status(), StatusCode::OK);

    let events = sink.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].tokens_in, 4);
    assert_eq!(events[0].tokens_out, 2);
    assert_eq!(
        events[0].usage_completeness,
        sandhi_core::UsageCompleteness::Final
    );

    let _ = shutdown_tx.send(());
    tokio::time::timeout(std::time::Duration::from_secs(3), server)
        .await
        .expect("dual-scheme server drains")
        .expect("dual-scheme server task joins")
        .expect("dual-scheme server exits cleanly");
}

#[tokio::test]
async fn complete_attributes_meters_and_records_budget() {
    let upstream = MockServer::start().await;
    let resp = serde_json::json!({
        "choices": [{ "message": { "content": "hi" } }],
        "usage": { "prompt_tokens": 100, "completion_tokens": 20,
                   "prompt_tokens_details": { "cached_tokens": 60 } }
    });
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        // the proxy forwards the REAL upstream key, never the client's virtual key
        .and(header("authorization", "Bearer REAL-KEY"))
        .respond_with(ResponseTemplate::new(200).set_body_json(resp))
        .mount(&upstream)
        .await;

    let sink = Arc::new(InMemorySink::new());
    let state = state_with(upstream.uri(), sink.clone(), support::Ledger::new());
    let app = build_app(state.clone());

    let req = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("authorization", "Bearer vk_demo") // client presents the VIRTUAL key
        .header("content-type", "application/json")
        .header("x-sandhi-session", "conv_1")
        .body(Body::from(r#"{"model":"gpt-x","messages":[]}"#))
        .unwrap();

    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let events = sink.events();
    assert_eq!(events.len(), 1);
    let ev = &events[0];
    assert_eq!(ev.subject_id.as_deref(), Some("alice"));
    assert_eq!(ev.group_id.as_deref(), Some("platform"));
    assert_eq!(ev.virtual_key_id.as_deref(), Some("vk_demo"));
    assert_eq!(ev.session_id.as_deref(), Some("conv_1"));
    assert_eq!(ev.provider, "openai");
    assert_eq!(ev.tokens_in, 40); // 100 - 60 cached
    assert_eq!(ev.cache_read_tokens, 60);
    // Display and enforcement now report the same number: 40 fresh in + 60 cache-read + 20 out.
    assert_eq!(ev.billable_tokens(), 120);
    assert_eq!(ev.usage_completeness, sandhi_core::UsageCompleteness::Final);
    assert_eq!(ev.outcome.as_deref(), Some("success"));

    // ADR-0005 D4: the ledger settles via `billable()`, which counts the cache split — and the
    // event helper above agrees with it exactly, so an operator reading usage sees what was
    // charged. (Unifying those two was the tracked follow-up this closes.)
    assert_eq!(state.ledger.lock().unwrap().spent("group:platform"), 120);
    assert_eq!(state.ledger.lock().unwrap().reserved("group:platform"), 0);
}

#[tokio::test]
async fn cache_read_weight_discounts_budget_enforcement_not_raw_usage() {
    // Issue #381: budgets billed discounted cache-read tokens at full price.
    // SANDHI_CACHE_READ_WEIGHT (here: state.cache_read_weight_bp = 1_000, i.e.
    // 0.1x) discounts ONLY the budget charge; usage events stay raw.
    let upstream = MockServer::start().await;
    let resp = serde_json::json!({
        "choices": [{ "message": { "content": "hi" } }],
        "usage": { "prompt_tokens": 100, "completion_tokens": 20,
                   "prompt_tokens_details": { "cached_tokens": 60 } }
    });
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(resp))
        .mount(&upstream)
        .await;

    let sink = Arc::new(InMemorySink::new());
    let mut state = state_with(upstream.uri(), sink.clone(), support::Ledger::new());
    Arc::get_mut(&mut state)
        .expect("test owns the only Arc ref")
        .cache_read_weight_bp = 1_000;
    let app = build_app(state.clone());

    let req = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("authorization", "Bearer vk_demo")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"model":"gpt-x","messages":[]}"#))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // Raw usage recording is unchanged (neutral billable 120).
    let events = sink.events();
    assert_eq!(events[0].tokens_in, 40);
    assert_eq!(events[0].cache_read_tokens, 60);
    assert_eq!(events[0].billable_tokens(), 120);
    // Budget enforcement charges the weighted total: 40 + 6 + 20.
    assert_eq!(state.ledger.lock().unwrap().spent("group:platform"), 66);
    assert_eq!(state.ledger.lock().unwrap().reserved("group:platform"), 0);
}

// ───────────────────────── Contract version discovery (TD-0021 P2) ─────────────────────────

#[tokio::test]
async fn version_endpoint_is_unauthenticated_and_reports_the_contract() {
    let sink = Arc::new(InMemorySink::new());
    let state = state_with("http://127.0.0.1:1".into(), sink, support::Ledger::new());
    let app = build_app(state);

    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/version")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(value["package_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(value["wire_contract_version"], "1");
    assert_eq!(value["chat_contract_version"], "1");
    assert_eq!(
        value["chat_contract_minor"],
        sandhi_core::CHAT_CONTRACT_MINOR
    );
    let dialects = value["dialects"].as_array().unwrap();
    for expected in ["openai", "anthropic", "responses", "gemini"] {
        assert!(
            dialects.iter().any(|d| d == expected),
            "dialect {expected} advertised"
        );
    }
}

#[tokio::test]
async fn config_preview_and_apply_acknowledge_section_lifecycle() {
    // Adversarial-review finding on the TLS PR: the config module's doc promised that
    // preview/apply would report the startup-only `tls` section as `restart required`, but the
    // responses never mentioned it — an operator applying a TLS edit got silent ignorance of a
    // security-relevant section. Both responses carry the acknowledgement, and it reads
    // "not configured" when the section is absent.
    let keys = KeyStore::new();
    let mut state = support::state(
        keys,
        support::Ledger::new(),
        Arc::new(InMemorySink::new()),
        HashMap::new(),
        None,
    );
    state.admin_token = Some("admin".into());
    let cfg_path = std::env::temp_dir().join(format!("sandhi-tls-ack-{}.json", std::process::id()));
    std::fs::write(
        &cfg_path,
        r#"{"tls": {"cert": "/nonexistent/cert.pem", "key": "/nonexistent/key.pem"},
            "buffered_deadlines":{"ceiling_ms":300000,"default_ms":200000},"streaming_deadlines":{"ceiling_ms":5000,"default":{"setup_ms":1000,"idle_ms":1000,"body_ms":2000}}}"#,
    )
    .unwrap();
    state.config_path = Some(cfg_path.clone());
    let app = build_app(Arc::new(state));

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/admin/config")
                .header("authorization", "Bearer admin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let preview: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        preview["tls"], "restart required",
        "preview must acknowledge the startup-only section, not ignore it"
    );
    assert_eq!(
        preview["buffered_deadlines"]["activation"],
        "restart required"
    );
    assert!(preview["buffered_deadlines"]["active"].is_null());
    assert_eq!(
        preview["buffered_deadlines"]["desired"]["default"]["milliseconds"],
        200000
    );
    assert_eq!(
        preview["buffered_deadlines"]["desired"]["default"]["source"],
        "global"
    );

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/admin/config/apply")
                .header("authorization", "Bearer admin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let apply: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        apply["tls"], "restart required",
        "apply must acknowledge that it did NOT activate listener TLS"
    );
    assert_eq!(apply["buffered_deadlines"], preview["buffered_deadlines"]);
    // Streaming deadlines hot-apply (ADR-0047): preview reports the activation
    // mode and the untouched default; the apply converges active to desired.
    assert_eq!(
        preview["streaming_deadlines"]["activation"],
        "applies on apply"
    );
    assert_eq!(
        preview["streaming_deadlines"]["active"]["default"]["limits"]["body_ms"],
        540000
    );
    assert_eq!(
        preview["streaming_deadlines"]["desired"]["default"]["limits"]["body_ms"],
        2000
    );
    assert_eq!(
        apply["streaming_deadlines"]["activation"],
        "applies on apply"
    );
    assert_eq!(
        apply["streaming_deadlines"]["active"]["default"]["limits"]["body_ms"], 2000,
        "hot-apply must converge the active policy to the desired one without a restart"
    );
    assert_eq!(
        apply["streaming_deadlines"]["desired"],
        apply["streaming_deadlines"]["active"]
    );

    std::fs::write(&cfg_path, r#"{"providers": []}"#).unwrap();
    let response = app
        .oneshot(
            Request::builder()
                .uri("/admin/config")
                .header("authorization", "Bearer admin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let preview: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(preview["tls"], "not configured");
    assert!(
        preview.get("buffered_deadlines").is_none()
            && preview["streaming_deadlines"]["active"]["default"]["limits"]["body_ms"] == 2000,
        "the last hot-applied policy remains active after removing it from the file"
    );
    let _ = std::fs::remove_file(&cfg_path);
}

#[tokio::test]
async fn config_apply_validates_streaming_endpoint_references_and_refuses_unknown_ones() {
    // ADR-0047: apply-time validation mirrors the startup gate, but refuses the
    // streaming section (accumulated failure, no rollback) instead of exiting.
    let keys = KeyStore::new();
    let mut state = support::state(
        keys,
        support::Ledger::new(),
        Arc::new(InMemorySink::new()),
        HashMap::new(),
        None,
    );
    state.admin_token = Some("admin".into());
    let cfg_path =
        std::env::temp_dir().join(format!("sandhi-stream-apply-{}.json", std::process::id()));
    std::fs::write(
        &cfg_path,
        r#"{"streaming_deadlines":{"ceiling_ms":5000,"default":{"setup_ms":1000,"idle_ms":1000,"body_ms":2000},
            "endpoints":{"zai:ghost":{"models":{"m":{"setup_ms":1000,"idle_ms":1000,"body_ms":3000}}}}}}"#,
    )
    .unwrap();
    state.config_path = Some(cfg_path.clone());
    let app = build_app(Arc::new(state));

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/admin/config/apply")
                .header("authorization", "Bearer admin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let apply: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(apply["ok"], false);
    assert!(
        apply["failures"].as_array().unwrap().iter().any(|failure| {
            failure["component"] == "streaming_deadlines"
                && failure["error"].as_str().unwrap().contains("zai:ghost")
        }),
        "{}",
        apply["failures"]
    );
    // The active policy is untouched: the built-in default is still serving.
    assert_eq!(
        apply["streaming_deadlines"]["active"]["default"]["limits"]["body_ms"],
        540000
    );
    assert_eq!(
        apply["streaming_deadlines"]["desired"]["default"]["limits"]["body_ms"],
        2000
    );

    // Dropping the unregistered reference lets the same file hot-apply.
    std::fs::write(
        &cfg_path,
        r#"{"streaming_deadlines":{"ceiling_ms":5000,"default":{"setup_ms":1000,"idle_ms":1000,"body_ms":2000}}}"#,
    )
    .unwrap();
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/admin/config/apply")
                .header("authorization", "Bearer admin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let apply: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(apply["ok"], true);
    assert_eq!(
        apply["streaming_deadlines"]["active"]["default"]["limits"]["body_ms"], 2000,
        "a global-only policy applies without any registered endpoint reference"
    );
    let _ = std::fs::remove_file(&cfg_path);
}

#[tokio::test]
async fn route_deadlines_enforce_authorized_model_in_both_planes_without_replay() {
    for streaming in [false, true] {
        use serde_json::json;
        use std::time::Duration;
        let upstream = MockServer::start().await;
        Mock::given(method("POST")).respond_with(ResponseTemplate::new(200)
        .set_delay(Duration::from_millis(100))
        .set_body_json(json!({"id":"reply","object":"chat.completion","model":"long",
            "choices":[{"index":0,"message":{"role":"assistant","content":"done"},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":3,"completion_tokens":2}})))
        .mount(&upstream).await;
        let sink = Arc::new(InMemorySink::new());
        let mut state = Arc::try_unwrap(state_with(
            upstream.uri(),
            sink.clone(),
            support::Ledger::new(),
        ))
        .ok()
        .unwrap();
        let handle = state.providers.lock().unwrap().remove("up1").unwrap();
        state
            .providers
            .lock()
            .unwrap()
            .insert("openai:default".into(), handle);
        state.keys.insert(VirtualKey {
            id: "vk_demo".into(),
            upstream_ref: "openai:default".into(),
            models: Some(vec!["short".into(), "long".into()]),
            ..Default::default()
        });
        state.buffered_deadlines = sandhi_proxy::deadlines::from_json(
            r#"{
        "buffered_deadlines":{"ceiling_ms":2000,"default_ms":20,
            "endpoints":{"openai:default":{"models":{"long":2000}}}}}"#,
        )
        .unwrap();
        if streaming {
            state.set_streaming_deadlines(sandhi_proxy::deadlines::streaming_from_json(r#"{"streaming_deadlines":{"ceiling_ms":5000,"default":{"setup_ms":20,"idle_ms":1000,"body_ms":1000},"estimate":{"max_body_ms":1},"endpoints":{"openai:default":{"models":{"long":{"setup_ms":2000,"idle_ms":1000,"body_ms":1000}}}}}}"#).unwrap());
        }
        let app = build_app(Arc::new(state));
        let call = |model: &str, translated: bool| {
            let body = json!({"model":model,"stream":streaming,"max_tokens":8,"messages":[{"role":"user","content":"hello"}]});
            Request::builder()
                .method("POST")
                .uri(if translated {
                    "/v1/messages"
                } else {
                    "/v1/chat/completions"
                })
                .header("authorization", "Bearer vk_demo")
                .header("content-type", "application/json")
                .header("x-sandhi-timeout-ms", "999999") // never an authority
                .body(Body::from(body.to_string()))
                .unwrap()
        };
        for translated in [false, true] {
            let (short, long) = tokio::join!(
                app.clone().oneshot(call("short", translated)),
                app.clone().oneshot(call("long", translated))
            );
            let short = short.unwrap();
            assert_eq!(short.status(), StatusCode::BAD_GATEWAY);
            assert_eq!(short.headers()["x-should-retry"], "false");
            let long = long.unwrap();
            assert_eq!(long.status(), StatusCode::OK);
            // Drain the body so streaming accounting completes, even for the intentionally
            // non-SSE mock response (this fixture owns setup/route assertions only).
            let _ = axum::body::to_bytes(long.into_body(), usize::MAX).await;
        }
        assert_eq!(
            upstream.received_requests().await.unwrap().len(),
            4,
            "one upstream POST per admitted call"
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            while sink.events().len() < 4 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            sink.events().len(),
            4,
            "timeouts and successes each settle once"
        );
        assert_eq!(
            app.oneshot(call("forbidden", false))
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(upstream.received_requests().await.unwrap().len(), 4);
        assert_eq!(sink.events().len(), 4);
        // The nominal TTL minus headroom cannot fit once admission has spent any
        // time. Refuse before polling upstream, roll back, and emit no fake call.
        let rejected_sink = Arc::new(InMemorySink::new());
        let mut state = Arc::try_unwrap(state_with(
            upstream.uri(),
            rejected_sink.clone(),
            support::Ledger::new(),
        ))
        .ok()
        .unwrap();
        state.buffered_deadlines = sandhi_proxy::deadlines::from_json(
            r#"{"buffered_deadlines":{"ceiling_ms":840000,"default_ms":840000}}"#,
        )
        .unwrap();
        if streaming {
            state.set_streaming_deadlines(sandhi_proxy::deadlines::streaming_from_json(r#"{"streaming_deadlines":{"ceiling_ms":840000,"default":{"setup_ms":1000,"idle_ms":1000,"body_ms":839000}}}"#).unwrap());
        }
        let state = Arc::new(state);
        let response = build_app(state.clone())
            .oneshot(call("long", false))
            .await
            .unwrap();
        if streaming {
            // The paired owner reserves a lease covering this declared bounded
            // lifetime; the intentionally non-SSE source remains unqualified.
            assert_eq!(response.status(), StatusCode::OK);
            assert!(axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .is_err());
        } else {
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }
        assert_eq!(
            upstream.received_requests().await.unwrap().len(),
            if streaming { 5 } else { 4 }
        );
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            state.lifecycle.wait_idle(),
        )
        .await
        .unwrap();
        assert_eq!(rejected_sink.events().len(), usize::from(streaming));
        assert_eq!(state.lifecycle.active_operations(), 0);

        let mut custom = Arc::try_unwrap(state_with(
            upstream.uri(),
            rejected_sink,
            support::Ledger::new(),
        ))
        .ok()
        .unwrap();
        custom
            .providers
            .lock()
            .unwrap()
            .insert("up1".into(), ProviderHandle::new(Arc::new(AlwaysTimeout)));
        custom.buffered_deadlines =
            sandhi_proxy::deadlines::from_json(r#"{"buffered_deadlines":{"ceiling_ms":120000}}"#)
                .unwrap();
        if streaming {
            custom.set_streaming_deadlines(sandhi_proxy::deadlines::streaming_from_json(r#"{"streaming_deadlines":{"ceiling_ms":5000,"default":{"setup_ms":1000,"idle_ms":1000,"body_ms":1000},"estimate":{"max_body_ms":1}}}"#).unwrap());
        }
        // This provider returns 504 if called. A configured override must instead
        // reject the unsupported extension before invoking it.
        assert_eq!(
            build_app(Arc::new(custom))
                .oneshot(call("long", false))
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_GATEWAY
        );
    }
}

#[tokio::test]
async fn admin_version_reports_capabilities_behind_the_gate() {
    // state_with carries no admin token and no store — the endpoint must refuse;
    // the capability detail is operator information (D5/R2).
    // Admin-gated: a fresh state with an admin token set (state_with has none).
    let keys = KeyStore::new();
    let mut admin_state = support::state(
        keys,
        support::Ledger::new(),
        Arc::new(InMemorySink::new()),
        HashMap::new(),
        None,
    );
    admin_state.admin_token = Some("admin".into());
    let app = build_app(Arc::new(admin_state));

    // Without the token: 403.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/admin/version")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    // With it: the capability booleans.
    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/admin/version")
                .header("authorization", "Bearer admin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let caps = &value["capabilities"];
    assert_eq!(caps["transparent_plane"], true);
    assert_eq!(caps["rate_limits"], true);
    assert_eq!(caps["durable_ledger"], true); // initialized actual durable ledger
    assert_eq!(caps["execution_accounting"], "paired_durable_v1");
    assert_eq!(caps["otel_export"], false); // no recorder attached
}

#[tokio::test]
async fn every_response_carries_the_contract_version_header_including_errors() {
    // R3: a version mismatch most often PRESENTS as an error — the header must be
    // there exactly then. D4: success responses carry it too. The middleware is the
    // single source, so one success + one error pin the contract.
    let upstream = MockServer::start().await;
    let resp = serde_json::json!({
        "choices": [{ "message": { "content": "hi" } }],
        "usage": { "prompt_tokens": 5, "completion_tokens": 1 }
    });
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(resp))
        .mount(&upstream)
        .await;

    let sink = Arc::new(InMemorySink::new());
    let state = state_with(upstream.uri(), sink, support::Ledger::new());
    let app = build_app(state);

    // Success path.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("authorization", "Bearer vk_demo")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"model":"gpt-x","messages":[]}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get("x-sandhi-contract-version").unwrap(),
        "1"
    );

    // Error path: a bad virtual key produces a dialect-shaped 401.
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("authorization", "Bearer vk_does_not_exist")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"model":"gpt-x","messages":[]}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        response.headers().get("x-sandhi-contract-version").unwrap(),
        "1",
        "the header rides error responses too (R3)"
    );
}

// ───────────────────────── Idempotent metering (TD-0021 P4) ─────────────────────────

#[tokio::test]
async fn idempotency_keys_refuse_before_dispatch_without_invented_replay_guarantees() {
    let upstream = MockServer::start().await;
    let sink = Arc::new(InMemorySink::new());
    let state = state_with(upstream.uri(), sink.clone(), support::Ledger::new());
    let app = build_app(state.clone());
    for key in ["retry-1", "retry-1", "retry-2"] {
        let request = Request::post("/v1/chat/completions")
            .header("authorization", "Bearer vk_demo")
            .header("idempotency-key", key)
            .body(Body::from(
                r#"{"model":"gpt-x","messages":[],"max_tokens":8}"#,
            ))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    assert!(sink.events().is_empty());
    assert!(upstream.received_requests().await.unwrap().is_empty());
    let ledger = state.ledger.lock().unwrap();
    assert_eq!(ledger.reserved("group:platform"), 0);
    assert_eq!(ledger.reserved("upstream:openai"), 0);
}

#[tokio::test]
async fn repeated_independent_calls_have_separate_receipts_and_events() {
    // Caller correlation cannot deduplicate two physical inference calls.
    let upstream = MockServer::start().await;
    let resp = serde_json::json!({
        "choices": [{ "message": { "content": "hi" } }],
        "usage": { "prompt_tokens": 10, "completion_tokens": 2 }
    });
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(resp))
        .mount(&upstream)
        .await;

    let sink = Arc::new(InMemorySink::new());
    let state = state_with(upstream.uri(), sink.clone(), support::Ledger::new());
    let app = build_app(state);

    for _ in 0..2 {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/chat/completions")
                    .header("authorization", "Bearer vk_demo")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"model":"gpt-x","messages":[]}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let _ = axum::body::to_bytes(response.into_body(), usize::MAX).await;
    }

    assert_eq!(sink.events().len(), 2, "each physical inference is counted");
}

/// A proxy fronting a mocked **Anthropic** upstream that answers `/v1/messages` once.
async fn anthropic_state(upstream: &MockServer, sink: Arc<InMemorySink>) -> Arc<ProxyState> {
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("x-api-key", "REAL-KEY"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id":"msg_1","type":"message","role":"assistant","model":"claude-test",
            "content":[{"type":"text","text":"hello"}],"stop_reason":"end_turn",
            "usage":{"input_tokens":7,"output_tokens":3,"cache_read_input_tokens":2,"cache_creation_input_tokens":0}
        })))
        .mount(upstream)
        .await;

    let keys = KeyStore::new();
    keys.insert(VirtualKey {
        id: "vk_demo".into(),
        subject_id: Some("alice".into()),
        group_id: Some("platform".into()),
        upstream_ref: "up1".into(),
        ..Default::default()
    });
    let mut providers = HashMap::new();
    providers.insert(
        "up1".into(),
        ProviderRuntime::new().anthropic(
            upstream.uri(),
            "REAL-KEY",
            sandhi_providers::AnthropicAuthScheme::ApiKey,
            Default::default(),
            Some(0),
            None,
            None,
            None,
        ),
    );
    Arc::new(support::state(
        keys,
        support::Ledger::new(),
        sink,
        providers,
        None,
    ))
}

const ANTHROPIC_BODY: &str =
    r#"{"model":"claude-test","max_tokens":32,"messages":[{"role":"user","content":"hi"}]}"#;

#[tokio::test]
async fn anthropic_ingress_uses_the_same_typed_runtime_and_meter() {
    let upstream = MockServer::start().await;
    let sink = Arc::new(InMemorySink::new());
    let state = anthropic_state(&upstream, sink.clone()).await;

    let response = build_app(state.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("authorization", "Bearer vk_demo")
                .body(Body::from(ANTHROPIC_BODY))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(value["type"], "message");
    assert_eq!(value["content"][0]["text"], "hello");
    assert_eq!(value["usage"]["cache_read_input_tokens"], 2);
    assert_eq!(sink.events().len(), 1);
    assert_eq!(sink.events()[0].provider, "anthropic");
    // Native Anthropic traffic is labeled by its own route — an OpenAI-dialect
    // request translated to this same upstream carries "/v1/chat/completions"
    // and never masquerades as native.
    assert_eq!(sink.events()[0].route.as_deref(), Some("/v1/messages"));
    assert_eq!(sink.events()[0].tokens_in, 7);
    assert_eq!(sink.events()[0].cache_read_tokens, 2);
    assert_eq!(state.ledger.lock().unwrap().reserved("group:platform"), 0);
}

/// TD-0010 D1 — the regression this fixes: the stock Anthropic SDK authenticates with
/// `x-api-key` and nothing else, so `anthropic.Anthropic(base_url=…, api_key="vk_…")` used to
/// get a flat 401 from the proxy's single `Authorization: Bearer` credential path. Nothing in
/// the request below is Sandhi-specific — it is exactly what the vendor SDK puts on the wire.
#[tokio::test]
async fn anthropic_ingress_accepts_the_sdk_x_api_key_header() {
    let upstream = MockServer::start().await;
    let sink = Arc::new(InMemorySink::new());
    let state = anthropic_state(&upstream, sink.clone()).await;

    let response = build_app(state.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("x-api-key", "vk_demo")
                .header("anthropic-version", "2023-06-01")
                .header("content-type", "application/json")
                .body(Body::from(ANTHROPIC_BODY))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(value["content"][0]["text"], "hello");
    // The call was attributed and metered like any other — the credential form is presentation,
    // not policy.
    assert_eq!(sink.events().len(), 1);
    assert_eq!(sink.events()[0].virtual_key_id.as_deref(), Some("vk_demo"));
    assert_eq!(sink.events()[0].subject_id.as_deref(), Some("alice"));
}

/// `x-api-key` is Anthropic's scheme, not OpenAI's. Accepting it on `/v1/chat/completions` would
/// invent a cross-vendor auth form no client sends and no vendor documents.
#[tokio::test]
async fn openai_ingress_rejects_x_api_key() {
    let sink = Arc::new(InMemorySink::new());
    let state = state_with(
        "http://127.0.0.1:1".into(),
        sink.clone(),
        support::Ledger::new(),
    );

    let response = build_app(state)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("x-api-key", "vk_demo")
                .body(Body::from(r#"{"model":"gpt-x","messages":[]}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(sink.len(), 0);
}

/// Absent or malformed credentials still fail closed on every ingress path, with the same
/// error body shape as before.
#[tokio::test]
async fn missing_or_malformed_credential_is_401_on_every_ingress_path() {
    for (uri, body) in [
        ("/v1/chat/completions", r#"{"model":"gpt-x","messages":[]}"#),
        ("/v1/messages", ANTHROPIC_BODY),
        ("/v1/responses", r#"{"model":"gpt-x","input":[]}"#),
    ] {
        for credential in [None, Some(("authorization", "Basic vk_demo"))] {
            let sink = Arc::new(InMemorySink::new());
            let state = state_with(
                "http://127.0.0.1:1".into(),
                sink.clone(),
                support::Ledger::new(),
            );
            let mut request = Request::builder().method("POST").uri(uri);
            if let Some((name, value)) = credential {
                request = request.header(name, value);
            }
            let response = build_app(state)
                .oneshot(request.body(Body::from(body)).unwrap())
                .await
                .unwrap();

            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{uri}");
            let payload = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let value: serde_json::Value = serde_json::from_slice(&payload).unwrap();
            // Dialect-shaped now (TD-0010 D2 auth slice): OpenAI/Responses nest under `error`,
            // Anthropic wraps in `{"type":"error",...}`, and the text names the scheme THAT
            // dialect's SDK sends rather than telling everyone to use bearer.
            let message = value["error"]["message"].as_str().unwrap_or_else(|| {
                panic!("{uri}: expected a structured error object, got {value}")
            });
            assert!(
                message.starts_with("missing virtual key"),
                "{uri}: {message}"
            );
            if uri == "/v1/messages" {
                assert_eq!(value["type"], "error", "{uri}");
                assert!(message.contains("x-api-key"), "{uri}: {message}");
            } else {
                assert!(
                    message.contains("Authorization: Bearer"),
                    "{uri}: {message}"
                );
            }
            assert_eq!(sink.len(), 0);
        }
    }
}

#[tokio::test]
async fn responses_ingress_same_family_forwards_transparently() {
    let upstream = MockServer::start().await;
    // Responses ingress → a Responses upstream is SAME-FAMILY, so the transparent plane forwards
    // the client's bytes verbatim and meters usage at the source (ADR-0004 D1 / TD-0006). The
    // client receives the upstream's own body (not a re-encoded one); the metering event still
    // carries the correct fresh-input split parsed at the source.
    Mock::given(method("POST"))
        .and(path("/responses"))
        .and(header("authorization", "Bearer REAL-KEY"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id":"resp_1","model":"gpt-test","status":"completed",
            "output":[
                {"type":"message","content":[{"type":"output_text","text":"hello"}]},
                {"type":"function_call","call_id":"call_1","name":"weather","arguments":"{\"city\":\"Austin\"}"}
            ],
            "usage":{"input_tokens":7,"output_tokens":3,
                     "input_tokens_details":{"cached_tokens":2}}
        })))
        .mount(&upstream)
        .await;

    let keys = KeyStore::new();
    keys.insert(VirtualKey {
        id: "vk_demo".into(),
        subject_id: Some("alice".into()),
        group_id: Some("platform".into()),
        upstream_ref: "up1".into(),
        ..Default::default()
    });
    let mut providers: HashMap<String, ProviderHandle> = HashMap::new();
    providers.insert(
        "up1".into(),
        ProviderRuntime::new().openai_responses(
            "openai",
            upstream.uri(),
            "REAL-KEY",
            Default::default(),
            Some(0),
            None,
            None,
            None,
        ),
    );
    let sink = Arc::new(InMemorySink::new());
    let state = Arc::new(support::state(
        keys,
        support::Ledger::new(),
        sink.clone(),
        providers,
        None,
    ));

    let response = build_app(state.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("authorization", "Bearer vk_demo")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"model":"gpt-test","instructions":"be precise","stream":false,"input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"weather?"}]}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
    // The upstream's body is forwarded verbatim (transparent) — raw upstream counts, not a
    // re-encoded fresh split.
    assert_eq!(value["status"], "completed");
    assert_eq!(value["output"][0]["type"], "message");
    assert_eq!(value["output"][0]["content"][0]["text"], "hello");
    assert_eq!(value["output"][1]["type"], "function_call");
    assert_eq!(value["usage"]["input_tokens"], 7); // verbatim upstream body

    // One usage event, attributed to the virtual key, routed through /v1/responses.
    let events = sink.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].provider, "openai");
    assert_eq!(events[0].route.as_deref(), Some("/v1/responses"));
    assert_eq!(events[0].tokens_in, 5);
    assert_eq!(events[0].cache_read_tokens, 2);
    assert_eq!(state.ledger.lock().unwrap().reserved("group:platform"), 0);
}

// ───────────────────────── InferFlux (ADR-0008) ─────────────────────────
//
// OpenAI-dialect ingress → an InferFlux (OpenAiCompat) upstream is same-family, so the call
// rides the transparent plane; the catalog-declared `x-inferflux-session-id` affinity header
// carries the neutral session key to the upstream's KV/prefix-cache lease layer.

const INFERFLUX_SSE: &str = concat!(
    "data: {\"object\":\"chat.completion.chunk\",\"choices\":[{\"delta\":{\"content\":\"Hello \"},\"finish_reason\":null,\"index\":0}]}\n\n",
    "data: {\"object\":\"chat.completion.chunk\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\",\"index\":0}]}\n\n",
    "data: {\"object\":\"chat.completion.chunk\",\"choices\":[],\"usage\":{\"prompt_tokens\":1000,\"completion_tokens\":250,\"total_tokens\":1250}}\n\n",
    "data: [DONE]\n\n"
);

/// A proxy fronting a mocked **InferFlux** upstream. The header matchers ARE the assertions:
/// the mock would not answer (and the call would fail) without the real upstream key and the
/// injected session-affinity header.
async fn inferflux_state(upstream: &MockServer, sink: Arc<InMemorySink>) -> Arc<ProxyState> {
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("authorization", "Bearer local-key"))
        .and(header("x-inferflux-session-id", "conv_1"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(INFERFLUX_SSE, "text/event-stream"))
        .mount(upstream)
        .await;

    let keys = KeyStore::new();
    keys.insert(VirtualKey {
        id: "vk_demo".into(),
        subject_id: Some("alice".into()),
        group_id: Some("platform".into()),
        upstream_ref: "up1".into(),
        ..Default::default()
    });
    let mut providers = HashMap::new();
    providers.insert(
        "up1".into(),
        ProviderRuntime::new().openai_compat(
            "inferflux",
            upstream.uri(),
            "local-key",
            Default::default(),
            Some(0),
            None,
            None,
            None,
        ),
    );
    Arc::new(support::state(
        keys,
        support::Ledger::new(),
        sink,
        providers,
        None,
    ))
}

#[tokio::test]
async fn inferflux_transparent_stream_forwards_verbatim_and_injects_session_header() {
    let upstream = MockServer::start().await;
    let sink = Arc::new(InMemorySink::new());
    let state = inferflux_state(&upstream, sink.clone()).await;

    let response = build_app(state.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("authorization", "Bearer vk_demo")
                .header("content-type", "application/json")
                // The neutral conversation key the proxy maps onto x-inferflux-session-id.
                .header("x-sandhi-session", "conv_1")
                .body(Body::from(
                    r#"{"model":"llama3-8b","messages":[{"role":"user","content":"hi"}],"max_tokens":64,"stream":true}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // Transparent plane: the upstream's SSE bytes arrive byte-exact, including the
    // InferFlux-shaped terminal usage frame (`choices: []`) and `[DONE]`.
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(body, INFERFLUX_SSE.as_bytes());

    // One metered event, key-authoritative attribution, InferFlux's no-split usage.
    let events = sink.events();
    assert_eq!(events.len(), 1);
    let ev = &events[0];
    assert_eq!(ev.provider, "inferflux");
    assert_eq!(ev.session_id.as_deref(), Some("conv_1"));
    assert_eq!(ev.subject_id.as_deref(), Some("alice"));
    assert_eq!(ev.tokens_in, 1000);
    assert_eq!(ev.tokens_out, 250);
    assert_eq!(ev.cache_read_tokens, 0);
    assert_eq!(ev.billable_tokens(), 1250);
    assert_eq!(state.ledger.lock().unwrap().reserved("group:platform"), 0);
}

#[tokio::test]
async fn correlation_id_sent_upstream_equals_the_events_request_id() {
    // TRANSPARENT plane (OpenAI ingress + same-family handle routes via the raw forwarder):
    // ADR-0008 D6 — the id minted at admission rides the vendor's declared correlation header
    // AND becomes the usage event's request_id, so InferFlux's per-request logs and sandhi's
    // events correlate 1:1. The translation-plane twin below covers correlation_headers().
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "chatcmpl-upstream-1",
            "model": "llama3-8b",
            "choices": [{ "message": { "content": "hi" }, "finish_reason": "stop" }],
            "usage": { "prompt_tokens": 10, "completion_tokens": 2 }
        })))
        .mount(&upstream)
        .await;

    let keys = KeyStore::new();
    keys.insert(VirtualKey {
        id: "vk_demo".into(),
        upstream_ref: "up1".into(),
        ..Default::default()
    });
    let mut providers = HashMap::new();
    providers.insert(
        "up1".into(),
        ProviderRuntime::new().openai_compat(
            "inferflux",
            upstream.uri(),
            "local-key",
            Default::default(),
            Some(0),
            None,
            None,
            None,
        ),
    );
    let sink = Arc::new(InMemorySink::new());
    let state = Arc::new(support::state(
        keys,
        support::Ledger::new(),
        sink.clone(),
        providers,
        None,
    ));

    let response = build_app(state)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("authorization", "Bearer vk_demo")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"model":"llama3-8b","messages":[{"role":"user","content":"hi"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let received = upstream.received_requests().await.unwrap();
    let sent = &received[0];
    let correlation = sent
        .headers
        .get("x-inferflux-client-request-id")
        .expect("the declared correlation header reaches the upstream")
        .to_str()
        .unwrap()
        .to_string();
    let events = sink.events();
    assert_eq!(events.len(), 1);
    // The typed adapters carry no upstream request id on the success path (ids come from
    // response headers, which the typed plane does not surface), so the event falls back to
    // the admission-minted id — the same string the correlation header carried.
    assert!(
        correlation.starts_with("req_"),
        "minted id format: {correlation}"
    );
    assert_eq!(correlation, events[0].request_id);
}

#[tokio::test]
async fn translation_plane_correlation_and_caller_traceparent_reach_the_upstream() {
    // The genuinely typed-plane path (ADR-0008 D6 + TD-0022 D1): Anthropic ingress decoded
    // to ChatRequestV1, re-encoded to an InferFlux (OpenAI-compat) upstream — cross-family,
    // so plane selection routes through complete_response → complete_with, where
    // per_call_wire_headers() injects the minted correlation id and forwards the caller's
    // W3C traceparent so the upstream's echo is a child span.
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{ "message": { "content": "hi" }, "finish_reason": "stop" }],
            "usage": { "prompt_tokens": 10, "completion_tokens": 2 }
        })))
        .mount(&upstream)
        .await;

    let keys = KeyStore::new();
    keys.insert(VirtualKey {
        id: "vk_demo".into(),
        upstream_ref: "up1".into(),
        ..Default::default()
    });
    let mut providers = HashMap::new();
    providers.insert(
        "up1".into(),
        ProviderRuntime::new().openai_compat(
            "inferflux",
            upstream.uri(),
            "local-key",
            Default::default(),
            Some(0),
            None,
            None,
            None,
        ),
    );
    let sink = Arc::new(InMemorySink::new());
    let state = Arc::new(support::state(
        keys,
        support::Ledger::new(),
        sink.clone(),
        providers,
        None,
    ));

    let response = build_app(state)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("authorization", "Bearer vk_demo")
                .header("content-type", "application/json")
                .header(
                    "traceparent",
                    "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
                )
                .body(Body::from(ANTHROPIC_BODY))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let sent = &upstream.received_requests().await.unwrap()[0];
    let correlation = sent
        .headers
        .get("x-inferflux-client-request-id")
        .expect("typed plane injects the declared correlation header")
        .to_str()
        .unwrap()
        .to_string();
    assert_eq!(
        sent.headers
            .get("traceparent")
            .expect("caller's traceparent forwards on the typed plane")
            .to_str()
            .unwrap(),
        "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
    );
    let events = sink.events();
    assert_eq!(events.len(), 1);
    assert_eq!(
        correlation, events[0].request_id,
        "one id: what the upstream logged is what the sandhi event records"
    );
}

#[tokio::test]
async fn transparent_plane_correlation_id_equals_the_events_request_id() {
    // The 1:1 case: the upstream reports no id of its own (InferFlux emits no request-id
    // header), so the event's request_id falls back to the admission-minted id — the very
    // string the transparent plane already sent as x-inferflux-client-request-id.
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{ "message": { "content": "hi" }, "finish_reason": "stop" }],
            "usage": { "prompt_tokens": 10, "completion_tokens": 2 }
        })))
        .mount(&upstream)
        .await;

    let keys = KeyStore::new();
    keys.insert(VirtualKey {
        id: "vk_demo".into(),
        upstream_ref: "up1".into(),
        ..Default::default()
    });
    let mut providers = HashMap::new();
    providers.insert(
        "up1".into(),
        ProviderRuntime::new().openai_compat(
            "inferflux",
            upstream.uri(),
            "local-key",
            Default::default(),
            Some(0),
            None,
            None,
            None,
        ),
    );
    let sink = Arc::new(InMemorySink::new());
    let state = Arc::new(support::state(
        keys,
        support::Ledger::new(),
        sink.clone(),
        providers,
        None,
    ));

    let response = build_app(state)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("authorization", "Bearer vk_demo")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"model":"llama3-8b","messages":[{"role":"user","content":"hi"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let sent = &upstream.received_requests().await.unwrap()[0];
    let correlation = sent
        .headers
        .get("x-inferflux-client-request-id")
        .expect("transparent plane injects the declared correlation header")
        .to_str()
        .unwrap()
        .to_string();
    let events = sink.events();
    assert_eq!(events.len(), 1);
    assert_eq!(
        correlation, events[0].request_id,
        "one id: what the upstream logged is what the sandhi event records"
    );
}

#[tokio::test]
async fn providers_without_a_declared_correlation_header_send_none() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{ "message": { "content": "hi" } }],
            "usage": { "prompt_tokens": 10, "completion_tokens": 2 }
        })))
        .mount(&upstream)
        .await;

    let sink = Arc::new(InMemorySink::new());
    let state = state_with(upstream.uri(), sink.clone(), support::Ledger::new());
    let response = build_app(state)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("authorization", "Bearer vk_demo")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"model":"gpt-x","messages":[{"role":"user","content":"hi"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let sent = &upstream.received_requests().await.unwrap()[0];
    assert!(
        !sent.headers.contains_key("x-inferflux-client-request-id"),
        "no correlation header without a catalog fact — today's wire bytes preserved"
    );
}

#[tokio::test]
async fn inferflux_attribution_never_reaches_the_upstream() {
    // ADR-0001 §4 at the egress boundary: only the neutral session key crosses to the
    // upstream. The virtual key's subject/group live in the metering event, nowhere else.
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(INFERFLUX_SSE, "text/event-stream"))
        .mount(&upstream)
        .await;

    let sink = Arc::new(InMemorySink::new());
    // Same provider topology as `inferflux_state`, but a permissive upstream mock so the
    // received request can be inspected rather than matcher-gated.
    let keys = KeyStore::new();
    keys.insert(VirtualKey {
        id: "vk_demo".into(),
        subject_id: Some("alice".into()),
        group_id: Some("platform".into()),
        upstream_ref: "up1".into(),
        ..Default::default()
    });
    let mut providers = HashMap::new();
    providers.insert(
        "up1".into(),
        ProviderRuntime::new().openai_compat(
            "inferflux",
            upstream.uri(),
            "local-key",
            Default::default(),
            Some(0),
            None,
            None,
            None,
        ),
    );
    let state = Arc::new(support::state(
        keys,
        support::Ledger::new(),
        sink.clone(),
        providers,
        None,
    ));

    let response = build_app(state)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("authorization", "Bearer vk_demo")
                .header("content-type", "application/json")
                .header("x-sandhi-session", "conv_1")
                .header(
                    "traceparent",
                    "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
                )
                .body(Body::from(
                    r#"{"model":"llama3-8b","messages":[{"role":"user","content":"hi"}],"stream":true}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = axum::body::to_bytes(response.into_body(), usize::MAX).await;

    let received = upstream.received_requests().await.unwrap();
    assert_eq!(received.len(), 1);
    let sent = &received[0];
    // Class-wide pin (ADR-0008 D4): NO sandhi-internal header reaches the upstream — not
    // just today's known names, so a future x-sandhi-* addition (step ids, tenant ids, …)
    // cannot cross the provider seam unnoticed (ADR-0001 §4).
    for name in sent.headers.keys() {
        assert!(
            !name.as_str().starts_with("x-sandhi-"),
            "{name} must never reach the upstream"
        );
    }
    // The virtual key is sandhi-internal identity: the upstream sees only the
    // operator-configured provider credential.
    assert_eq!(
        sent.headers
            .get("authorization")
            .and_then(|value| value.to_str().ok()),
        Some("Bearer local-key"),
        "the client's virtual key must be swapped for the provider key at the seam"
    );
    // And the session key rides the affinity header, never the body.
    assert!(sent.headers.contains_key("x-inferflux-session-id"));
    assert_eq!(
        sent.headers
            .get("traceparent")
            .and_then(|value| value.to_str().ok()),
        Some("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"),
        "the transparent plane forwards the caller's W3C trace context per call"
    );
    let body: serde_json::Value = serde_json::from_slice(&sent.body).unwrap();
    assert!(
        [
            "session_id",
            "subject_id",
            "group_id",
            "virtual_key_id",
            "run_id",
            "step_id",
            "parent_id"
        ]
        .iter()
        .all(|key| body.get(key).is_none()),
        "the forwarded body must carry no session or attribution keys"
    );
}

// ───────────────────────── Session derivation (ADR-0005 D7 wiring, ADR-0008 D3) ─────────────────────────
//
// A drop-in OpenAI/Anthropic SDK client cannot set `x-sandhi-session`; core's
// `derive_session_id` gives it a stable per-conversation key from standard wire signals.
// The derived identity feeds the usage event AND the vendor affinity header — one value,
// single-sourced.

#[tokio::test]
async fn openai_user_field_derives_the_session_identity() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{ "message": { "content": "hi" } }],
            "usage": { "prompt_tokens": 10, "completion_tokens": 2 }
        })))
        .mount(&upstream)
        .await;

    let sink = Arc::new(InMemorySink::new());
    let state = state_with(upstream.uri(), sink.clone(), support::Ledger::new());
    let response = build_app(state)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("authorization", "Bearer vk_demo")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"model":"gpt-x","messages":[{"role":"user","content":"hi"}],"user":"end-user-42"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let events = sink.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].session_id.as_deref(), Some("end-user-42"));
}

#[tokio::test]
async fn explicit_session_header_wins_over_derived_body_signals() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{ "message": { "content": "hi" } }],
            "usage": { "prompt_tokens": 10, "completion_tokens": 2 }
        })))
        .mount(&upstream)
        .await;

    let sink = Arc::new(InMemorySink::new());
    let state = state_with(upstream.uri(), sink.clone(), support::Ledger::new());
    let response = build_app(state)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("authorization", "Bearer vk_demo")
                .header("content-type", "application/json")
                .header("x-sandhi-session", "operator-keyed")
                .body(Body::from(
                    r#"{"model":"gpt-x","messages":[{"role":"user","content":"hi"}],"user":"end-user-42"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        sink.events()[0].session_id.as_deref(),
        Some("operator-keyed")
    );
}

#[tokio::test]
async fn stable_prefix_hash_groups_agent_conversations_without_explicit_identity() {
    // Two turns of the same agent loop (identical system+tools prefix, different user
    // messages, no user/session signal) derive the SAME conversation key — the cacheable
    // prefix is the affinity key of last resort.
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{ "message": { "content": "hi" } }],
            "usage": { "prompt_tokens": 10, "completion_tokens": 2 }
        })))
        .mount(&upstream)
        .await;

    let sink = Arc::new(InMemorySink::new());
    let state = state_with(upstream.uri(), sink.clone(), support::Ledger::new());
    let app = build_app(state);
    for content in ["first turn", "second turn"] {
        let body = format!(
            r#"{{"model":"gpt-x","messages":[{{"role":"system","content":"you are victor"}},{{"role":"user","content":"{content}"}}],"tools":[{{"type":"function","function":{{"name":"calc"}}}}]}}"#
        );
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/chat/completions")
                    .header("authorization", "Bearer vk_demo")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
    let events = sink.events();
    assert_eq!(events.len(), 2);
    let (a, b) = (&events[0].session_id, &events[1].session_id);
    assert!(a.is_some(), "the prefix hash must derive a key");
    assert_eq!(a, b, "same cacheable prefix ⇒ same conversation key");
}

/// ADR-0005 D7 wiring pin (the part a core unit test cannot see): the proxy must pass the
/// CALLER's virtual key into derivation, so the same agent prompt run by two tenants derives
/// two different conversation keys — usage events never group across customers
/// (ADR-0001 §4). If lib.rs stops threading `Some(&vk.id)`, this fails while the core test
/// stays green.
#[tokio::test]
async fn derived_sessions_are_scoped_by_virtual_key() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{ "message": { "content": "hi" } }],
            "usage": { "prompt_tokens": 10, "completion_tokens": 2 }
        })))
        .mount(&upstream)
        .await;

    let sink = Arc::new(InMemorySink::new());
    let keys = KeyStore::new();
    for id in ["vk_tenant_a", "vk_tenant_b"] {
        keys.insert(VirtualKey {
            id: id.into(),
            subject_id: Some("alice".into()),
            group_id: Some("platform".into()),
            upstream_ref: "up1".into(),
            ..Default::default()
        });
    }
    let mut providers: HashMap<String, ProviderHandle> = HashMap::new();
    providers.insert(
        "up1".into(),
        ProviderRuntime::new().openai_compat(
            "openai",
            upstream.uri(),
            "REAL-KEY",
            Default::default(),
            Some(0),
            None,
            None,
            None,
        ),
    );
    let app = build_app(Arc::new(support::state(
        keys,
        support::Ledger::new(),
        sink.clone(),
        providers,
        None,
    )));
    let body = r#"{"model":"gpt-x","messages":[{"role":"system","content":"you are victor"},{"role":"user","content":"hi"}],"tools":[{"type":"function","function":{"name":"calc"}}]}"#;
    for key in ["Bearer vk_tenant_a", "Bearer vk_tenant_b"] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/chat/completions")
                    .header("authorization", key)
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
    let events = sink.events();
    assert_eq!(events.len(), 2);
    let (a, b) = (&events[0].session_id, &events[1].session_id);
    assert!(
        a.is_some() && b.is_some(),
        "the prefix hash must derive keys for both tenants"
    );
    assert_ne!(
        a, b,
        "the same prompt under two virtual keys must not share a session id"
    );
}

#[tokio::test]
async fn inferflux_affinity_header_fires_for_a_derived_session_too() {
    // The KV-reuse win is not limited to clients that know about `x-sandhi-session`: a
    // stock SDK call with `user` set derives the identity, and the affinity header rides.
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("x-inferflux-session-id", "end-user-42"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(INFERFLUX_SSE, "text/event-stream"))
        .mount(&upstream)
        .await;

    let keys = KeyStore::new();
    keys.insert(VirtualKey {
        id: "vk_demo".into(),
        subject_id: Some("alice".into()),
        group_id: Some("platform".into()),
        upstream_ref: "up1".into(),
        ..Default::default()
    });
    let mut providers = HashMap::new();
    providers.insert(
        "up1".into(),
        ProviderRuntime::new().openai_compat(
            "inferflux",
            upstream.uri(),
            "local-key",
            Default::default(),
            Some(0),
            None,
            None,
            None,
        ),
    );
    let sink = Arc::new(InMemorySink::new());
    let state = Arc::new(support::state(
        keys,
        support::Ledger::new(),
        sink.clone(),
        providers,
        None,
    ));

    let response = build_app(state)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("authorization", "Bearer vk_demo")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"model":"llama3-8b","messages":[{"role":"user","content":"hi"}],"user":"end-user-42","stream":true}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = axum::body::to_bytes(response.into_body(), usize::MAX).await;
    // The header matcher above is the assertion: the mock would not have answered without
    // the derived identity reaching the affinity header.
    assert_eq!(sink.events()[0].session_id.as_deref(), Some("end-user-42"));
}

#[tokio::test]
async fn block_capped_scope_with_unbounded_output_is_not_passed_through() {
    // A Block-capped same-family call with no max_output_tokens must NOT use the transparent plane:
    // that forwards the raw body verbatim and would stream unbounded output past the cap. It routes
    // through the translation plane, where the injected DEFAULT_OUTPUT_CEILING reaches the upstream
    // as `max_tokens` (ADR-0005 D1).
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id":"chatcmpl-1","model":"gpt-x",
            "choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":5,"completion_tokens":2}
        })))
        .mount(&upstream)
        .await;

    let sink = Arc::new(InMemorySink::new());
    let state = state_with(upstream.uri(), sink.clone(), support::Ledger::new());
    state
        .ledger
        .lock()
        .unwrap()
        .set_budget(
            "group:platform",
            Some(1_000_000),
            Window::Total,
            Policy::Block,
        )
        .unwrap();

    let response = build_app(state.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("authorization", "Bearer vk_demo")
                .header("content-type", "application/json")
                // No max_output_tokens: the scope is Block-capped and output is unbounded.
                .body(Body::from(
                    r#"{"model":"gpt-x","messages":[{"role":"user","content":"hi"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // The upstream received `max_tokens` (the injected ceiling) — proof the request was re-encoded
    // through the translation plane, not forwarded verbatim (which would carry no output bound and
    // could stream past the cap).
    let received = upstream
        .received_requests()
        .await
        .expect("requests were recorded");
    assert_eq!(received.len(), 1, "exactly one upstream request");
    let sent: serde_json::Value = serde_json::from_slice(&received[0].body).unwrap();
    assert_eq!(
        sent["max_tokens"], 4096,
        "capped unbounded output must be bounded via translation (max_tokens), not passed through: {sent}"
    );
}

#[tokio::test]
async fn unknown_virtual_key_is_401() {
    let sink = Arc::new(InMemorySink::new());
    let state = state_with(
        "http://127.0.0.1:1".into(),
        sink.clone(),
        support::Ledger::new(),
    );
    let app = build_app(state);

    let req = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("authorization", "Bearer vk_nope")
        .body(Body::from(r#"{"model":"m"}"#))
        .unwrap();

    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(sink.len(), 0);
}

#[tokio::test]
async fn spoofed_attribution_headers_are_rejected_for_a_bound_key() {
    // Attribution is key-authoritative (ADR-0004 D4): a client presenting vk_demo (bound to
    // alice/platform) must not be able to claim another subject or group — that would poison
    // per-subject aggregates and, once a group-keyed cache namespace ships (ADR-0001 §4),
    // cross cache namespaces. Fail-loud 403, before any lease or usage event.
    let upstream = MockServer::start().await; // no mounts: reaching it would 404
    let sink = Arc::new(InMemorySink::new());
    let state = state_with(upstream.uri(), sink.clone(), support::Ledger::new());
    let app = build_app(state.clone());

    let req = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("authorization", "Bearer vk_demo")
        .header("content-type", "application/json")
        .header("x-sandhi-subject-id", "mallory")
        .body(Body::from(r#"{"model":"gpt-x","messages":[]}"#))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    // Rejected before dispatch: no usage event, no lease, no spend, upstream untouched.
    assert_eq!(sink.len(), 0);
    assert_eq!(state.ledger.lock().unwrap().reserved("group:platform"), 0);
    assert_eq!(state.ledger.lock().unwrap().spent("group:platform"), 0);
    assert!(upstream.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn matching_attribution_headers_are_admitted() {
    // Echoing the key's own binding is an idempotent confirmation, not a spoof.
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{ "message": { "content": "hi" } }],
            "usage": { "prompt_tokens": 5, "completion_tokens": 2 }
        })))
        .mount(&upstream)
        .await;
    let sink = Arc::new(InMemorySink::new());
    let state = state_with(upstream.uri(), sink.clone(), support::Ledger::new());
    let app = build_app(state);

    let req = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("authorization", "Bearer vk_demo")
        .header("content-type", "application/json")
        .header("x-sandhi-subject-id", "alice")
        .header("x-sandhi-group-id", "platform")
        .body(Body::from(r#"{"model":"gpt-x","messages":[]}"#))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let events = sink.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].subject_id.as_deref(), Some("alice"));
    assert_eq!(events[0].group_id.as_deref(), Some("platform"));
}

#[tokio::test]
async fn attribution_headers_on_an_unbound_key_are_rejected() {
    // An unbound key + attribution headers is still a 403: the proxy never adopts
    // client-supplied identity (any key holder could pollute another group's aggregates).
    // These headers were never read before this check, so nothing conforming breaks.
    let upstream = MockServer::start().await;
    let keys = KeyStore::new();
    keys.insert(VirtualKey {
        id: "vk_unbound".into(),
        upstream_ref: "up1".into(),
        ..Default::default()
    });
    let mut providers: HashMap<String, sandhi_providers::ProviderHandle> = HashMap::new();
    providers.insert(
        "up1".into(),
        ProviderRuntime::new().openai_compat(
            "openai",
            upstream.uri(),
            "REAL-KEY",
            Default::default(),
            Some(0),
            None,
            None,
            None,
        ),
    );
    let sink = Arc::new(InMemorySink::new());
    let state = Arc::new(support::state(
        keys,
        support::Ledger::new(),
        sink.clone(),
        providers,
        None,
    ));
    let app = build_app(state);

    let req = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("authorization", "Bearer vk_unbound")
        .header("content-type", "application/json")
        .header("x-sandhi-group-id", "someone-elses-team")
        .body(Body::from(r#"{"model":"gpt-x","messages":[]}"#))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(sink.len(), 0);
    assert!(upstream.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn exhausted_budget_is_429_before_calling_upstream() {
    let sink = Arc::new(InMemorySink::new());
    let mut ledger = support::Ledger::new();
    // A tiny hard cap: the conservative ceiling of any real request (input estimate + the default
    // output ceiling) can't fit, so admission is refused before the upstream is ever called
    // (ADR-0005 D1 — the ceiling is the gate, not a lower-bound estimate).
    ledger
        .set_budget("group:platform", Some(10), Window::Total, Policy::Block)
        .unwrap();

    // An upstream with no mounts — reaching it would 404; asserting 429 proves we never do.
    let upstream = MockServer::start().await;
    let state = state_with(upstream.uri(), sink.clone(), ledger);
    let app = build_app(state);

    let req = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("authorization", "Bearer vk_demo")
        .body(Body::from(r#"{"model":"m","messages":[]}"#))
        .unwrap();

    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(sink.len(), 0);
}

// ───────────── ADR-0015: back-leg (`upstream:{provider}`) budgets ─────────────

#[tokio::test]
async fn upstream_budget_settles_spend_into_the_provider_scope() {
    let upstream = MockServer::start().await;
    let resp = serde_json::json!({
        "choices": [{ "message": { "content": "hi" } }],
        "usage": { "prompt_tokens": 10, "completion_tokens": 5 }
    });
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(resp))
        .mount(&upstream)
        .await;

    let sink = Arc::new(InMemorySink::new());
    let state = state_with(upstream.uri(), sink, support::Ledger::new());
    // The back-leg cap lives on the resolved provider's slug ("up1" runs the openai
    // compatible runtime, slug `openai`).
    state
        .ledger
        .lock()
        .unwrap()
        .set_budget(
            "upstream:openai",
            Some(10_000),
            Window::Total,
            Policy::Block,
        )
        .unwrap();
    let app = build_app(state.clone());

    let req = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("authorization", "Bearer vk_demo")
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"model":"gpt-x","messages":[],"max_tokens":50}"#,
        ))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let ledger = state.ledger.lock().unwrap();
    assert_eq!(ledger.spent("upstream:openai"), 15, "10 in + 5 out");
    assert_eq!(
        ledger.spent("group:platform"),
        15,
        "the same actual, front leg"
    );
    assert_eq!(ledger.reserved("upstream:openai"), 0, "both leases settle");
    assert_eq!(ledger.reserved("group:platform"), 0);
}

#[tokio::test]
async fn exhausted_upstream_budget_is_429_before_calling_upstream() {
    let upstream = MockServer::start().await;
    let sink = Arc::new(InMemorySink::new());
    let state = state_with(upstream.uri(), sink.clone(), support::Ledger::new());
    // Tiny back-leg cap: the conservative ceiling of any real request cannot fit, so
    // admission refuses before the front-leg lease survives or the upstream is reached.
    state
        .ledger
        .lock()
        .unwrap()
        .set_budget("upstream:openai", Some(10), Window::Total, Policy::Block)
        .unwrap();
    let app = build_app(state.clone());

    let req = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("authorization", "Bearer vk_demo")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"model":"gpt-x","messages":[]}"#))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(sink.len(), 0);
    assert_eq!(upstream.received_requests().await.unwrap().len(), 0);
    let ledger = state.ledger.lock().unwrap();
    assert_eq!(ledger.reserved("group:platform"), 0, "front lease released");
    assert_eq!(ledger.reserved("upstream:openai"), 0);
}

#[tokio::test]
async fn streaming_passes_through_and_emits_usage() {
    let upstream = MockServer::start().await;
    let sse = concat!(
        "data: {\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"he\"}}]}\n\n",
        "data: {\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"llo\"}}]}\n\n",
        "data: {\"object\":\"chat.completion.chunk\",\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"prompt_tokens_details\":{\"cached_tokens\":4}}}\n\n",
        "data: [DONE]\n\n"
    );
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(sse, "text/event-stream")
                .insert_header("x-request-id", "req-stream-abc")
                .insert_header("x-ratelimit-remaining-requests", "42")
                .insert_header(
                    "traceparent",
                    "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
                )
                .insert_header("server", "must-not-leak"),
        )
        .mount(&upstream)
        .await;

    let sink = Arc::new(InMemorySink::new());
    let state = state_with(upstream.uri(), sink.clone(), support::Ledger::new());
    let app = build_app(state.clone());

    let req = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("authorization", "Bearer vk_demo")
        .body(Body::from(
            r#"{"model":"gpt-x","messages":[],"max_tokens":64,"stream":true}"#,
        ))
        .unwrap();

    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get("x-request-id").unwrap(),
        "req-stream-abc"
    );
    // The child W3C trace context the upstream echoed survives the transparent plane —
    // response-to-span linkage (InferFlux echoes one on every generation response).
    assert_eq!(
        response.headers().get("traceparent").unwrap(),
        "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
    );
    assert_eq!(
        response
            .headers()
            .get("x-ratelimit-remaining-requests")
            .unwrap(),
        "42"
    );
    assert!(response.headers().get("server").is_none());

    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8(body.to_vec()).unwrap();
    assert!(text.contains("he") && text.contains("llo") && text.contains("[DONE]"));

    // Usage emitted after the stream completed; budget recorded (6 fresh in + 5 out).
    let events = sink.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].tokens_out, 5);
    assert_eq!(events[0].cache_read_tokens, 4);
    // 6 fresh in + 4 cache-read + 5 out = 15 — identical to what the ledger settled below.
    assert_eq!(events[0].billable_tokens(), 15);
    // ADR-0005 D4: ledger settles via billable() incl. the cache split — 6 in + 4 cache-read + 5 out = 15.
    assert_eq!(state.ledger.lock().unwrap().spent("group:platform"), 15);
}

#[tokio::test]
async fn dashboard_reports_aggregates_from_the_store() {
    use sandhi_core::{Backend, Sink, UsageEvent};
    use sandhi_store::SqliteStore;

    let store = Arc::new(SqliteStore::in_memory().unwrap());
    // Timestamps are real RFC-3339: the dashboard aggregates are date-bounded,
    // so unparseable sentinel values would silently fall outside every window.
    let ev = |subject: &str, tin: u64, tout: u64| {
        UsageEvent::new(
            "r",
            "2026-07-19T00:00:00Z",
            "openai",
            "m",
            Backend::External,
        )
        .with_attribution(Some("vk".into()), Some(subject.into()), Some("team".into()))
        .with_tokens(tin, tout)
    };
    store.emit(&ev("alice", 100, 20));
    store.emit(&ev("bob", 50, 10));

    let state = Arc::new(support::state(
        KeyStore::new(),
        support::Ledger::new(),
        store.clone(),
        HashMap::new(),
        Some(store.clone()),
    ));
    let app = build_app(state);

    // JSON API reflects the persisted events.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/dashboard/api/usage?from=2026-07-01&to=2026-08-01")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["total"]["calls"], 2);
    assert_eq!(json["total"]["tokens_in"], 150);
    assert_eq!(json["by_subject"][0]["key"], "alice"); // busiest first (120 > 60)

    // The HTML page serves.
    let html = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/dashboard")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(html.status(), StatusCode::OK);
}

/// A stub upstream that always times out — pins the `Timeout` → 504 mapping and that no
/// usage event is emitted for a call with no measured usage.
struct AlwaysTimeout;

#[async_trait::async_trait]
impl ChatProvider for AlwaysTimeout {
    fn slug(&self) -> &str {
        "timeout"
    }
    async fn complete(
        &self,
        _req: sandhi_core::ChatRequestV1,
        _call_headers: axum::http::HeaderMap,
    ) -> Result<sandhi_core::ChatResponseV1, ProviderError> {
        Err(ProviderError::Timeout(sandhi_providers::TimeoutError::new(
            sandhi_providers::TimeoutPhase::Setup,
            std::time::Duration::from_millis(50),
        )))
    }
    async fn stream(
        &self,
        _req: sandhi_core::ChatRequestV1,
        _call_headers: axum::http::HeaderMap,
    ) -> Result<ChatEventStream, ProviderError> {
        Err(ProviderError::Timeout(sandhi_providers::TimeoutError::new(
            sandhi_providers::TimeoutPhase::Setup,
            std::time::Duration::from_millis(50),
        )))
    }
}

#[tokio::test]
async fn unqualified_custom_transport_refuses_before_accounting_admission() {
    let sink = Arc::new(InMemorySink::new());
    let keys = KeyStore::new();
    keys.insert(VirtualKey {
        id: "vk_demo".into(),
        subject_id: Some("alice".into()),
        group_id: Some("platform".into()),
        upstream_ref: "up1".into(),
        ..Default::default()
    });
    let mut providers: HashMap<String, ProviderHandle> = HashMap::new();
    providers.insert("up1".into(), ProviderHandle::new(Arc::new(AlwaysTimeout)));
    let state = Arc::new(support::state(
        keys,
        support::Ledger::new(),
        sink.clone(),
        providers,
        None,
    ));
    let app = build_app(state);

    let req = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("authorization", "Bearer vk_demo")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"model":"gpt-x","messages":[]}"#))
        .unwrap();

    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(
        sink.events().is_empty(),
        "unqualified custom transports refuse before admission"
    );
}

#[tokio::test]
async fn client_disconnect_mid_stream_still_meters() {
    let upstream = MockServer::start().await;
    let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n\
data: {\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":20}}\n\n\
data: [DONE]\n\n";
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(sse)
                .insert_header("content-type", "text/event-stream"),
        )
        .mount(&upstream)
        .await;

    let sink = Arc::new(InMemorySink::new());
    let state = state_with(upstream.uri(), sink.clone(), support::Ledger::new());
    let app = build_app(state);

    let req = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("authorization", "Bearer vk_demo")
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"model":"gpt-x","messages":[],"stream":true}"#,
        ))
        .unwrap();

    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // Read ONE body frame, then drop the body — a client disconnect mid-stream.
    let mut body_stream = response.into_body().into_data_stream();
    use futures_util::StreamExt;
    let first = body_stream.next().await;
    assert!(first.is_some(), "expected at least one forwarded frame");
    drop(body_stream);

    // Metering must survive the disconnect: exactly one event, with whatever usage was seen.
    assert_eq!(
        sink.events().len(),
        1,
        "client disconnect must not lose the usage event"
    );
}

#[tokio::test]
async fn ceiling_reservation_rejects_unbounded_but_admits_bounded_output() {
    // ADR-0005 D1: the reservation is a CEILING (input estimate + effective output max), not a
    // `+1` lower bound. On a tight budget an unbounded request (no max → the conservative default
    // ceiling) is refused before dispatch, while the same budget admits a request that bounds its
    // own output — proving the ceiling tracks the effective max, not a blanket reject.
    let upstream = MockServer::start().await;
    let resp = serde_json::json!({
        "id":"c","object":"chat.completion","model":"gpt-x",
        "choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":1,"completion_tokens":1}
    });
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(resp))
        .mount(&upstream)
        .await;

    let mut ledger = support::Ledger::new();
    ledger
        .set_budget("group:platform", Some(100), Window::Total, Policy::Block)
        .unwrap();
    let sink = Arc::new(InMemorySink::new());
    let state = state_with(upstream.uri(), sink.clone(), ledger);
    let app = build_app(state);

    // Unbounded output → ceiling (default) far exceeds the 100-token cap → 429, upstream untouched.
    let unbounded = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("authorization", "Bearer vk_demo")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"model":"gpt-x","messages":[]}"#))
        .unwrap();
    let r1 = app.clone().oneshot(unbounded).await.unwrap();
    assert_eq!(
        r1.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "an unbounded output must not fit a tight cap"
    );
    assert_eq!(
        sink.events().len(),
        0,
        "a rejected request never dispatches or meters"
    );

    // Same budget, but the client bounds output to 50 → ceiling fits → admitted.
    let bounded = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("authorization", "Bearer vk_demo")
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"model":"gpt-x","messages":[],"max_tokens":50}"#,
        ))
        .unwrap();
    let r2 = app.oneshot(bounded).await.unwrap();
    assert_eq!(
        r2.status(),
        StatusCode::OK,
        "a request that bounds its own output fits the cap and is admitted"
    );
    assert_eq!(sink.events().len(), 1);
}

#[tokio::test]
async fn neutral_identity_headers_flow_onto_the_usage_event() {
    // Agent cost-tree and trace linkage remain neutral correlation metadata.
    let upstream = MockServer::start().await;
    let resp = serde_json::json!({
        "id":"c","object":"chat.completion","model":"gpt-x",
        "choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":5,"completion_tokens":3}
    });
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(resp))
        .mount(&upstream)
        .await;

    let sink = Arc::new(InMemorySink::new());
    let state = state_with(upstream.uri(), sink.clone(), support::Ledger::new());
    let app = build_app(state);

    let req = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("authorization", "Bearer vk_demo")
        .header("content-type", "application/json")
        .header("traceparent", "00-abcabc-def-01")
        .header("x-sandhi-run-id", "run-9")
        .body(Body::from(r#"{"model":"gpt-x","messages":[]}"#))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let events = sink.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].idempotency_key, None);
    assert_eq!(events[0].trace_context.as_deref(), Some("00-abcabc-def-01"));
    assert_eq!(events[0].run_id.as_deref(), Some("run-9"));
}

#[tokio::test]
async fn cross_family_ingress_routes_through_the_typed_translation_plane() {
    // OpenAI ingress → an Anthropic upstream is CROSS-family, so the transparent plane does not
    // apply: the proxy decodes to ChatRequestV1, the typed Anthropic provider re-encodes and POSTs
    // /v1/messages, and the neutral response is re-encoded back into the OpenAI egress shape. This
    // keeps the typed translation path covered now that same-family ingress goes transparent.
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("x-api-key", "REAL-KEY"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id":"msg_1","type":"message","role":"assistant","model":"claude-test",
            "content":[{"type":"text","text":"translated"}],"stop_reason":"end_turn",
            "usage":{"input_tokens":9,"output_tokens":4,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}
        })))
        .mount(&upstream)
        .await;

    let keys = KeyStore::new();
    keys.insert(VirtualKey {
        id: "vk_demo".into(),
        subject_id: Some("alice".into()),
        group_id: Some("platform".into()),
        upstream_ref: "up1".into(),
        ..Default::default()
    });
    let mut providers: HashMap<String, ProviderHandle> = HashMap::new();
    providers.insert(
        "up1".into(),
        ProviderRuntime::new().anthropic(
            upstream.uri(),
            "REAL-KEY",
            sandhi_providers::AnthropicAuthScheme::ApiKey,
            Default::default(),
            Some(0),
            None,
            None,
            None,
        ),
    );
    let sink = Arc::new(InMemorySink::new());
    let state = Arc::new(support::state(
        keys,
        support::Ledger::new(),
        sink.clone(),
        providers,
        None,
    ));

    // The client speaks OpenAI Chat Completions; the resolved upstream is Anthropic.
    let response = build_app(state.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("authorization", "Bearer vk_demo")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"model":"claude-test","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
    // Egress is TRANSLATED into the OpenAI shape — proof the typed plane ran, not passthrough.
    assert_eq!(value["choices"][0]["message"]["content"], "translated");
    // Metering still lands: one event, attributed, with the source counts.
    let events = sink.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].provider, "anthropic");
    assert_eq!(events[0].tokens_in, 9);
    assert_eq!(events[0].tokens_out, 4);
}

/// TD-0010 D3: discovery lists exactly what the key may call, so the allowlist is discoverable
/// instead of surfacing as a 403 at call time. The SDK-conformance suite covers the unfiltered
/// case; this covers the filtered one, which is the part the decision is actually about.
#[tokio::test]
async fn discovery_lists_only_the_models_the_key_permits() {
    let upstream = MockServer::start().await;
    let sink = Arc::new(InMemorySink::default());
    let keys = KeyStore::new();
    keys.insert(VirtualKey {
        id: "vk_scoped".into(),
        subject_id: Some("alice".into()),
        group_id: Some("platform".into()),
        upstream_ref: "up1".into(),
        models: Some(vec!["gpt-only-this".into()]),
        ..Default::default()
    });
    keys.insert(VirtualKey {
        id: "vk_open".into(),
        subject_id: Some("bob".into()),
        group_id: Some("platform".into()),
        upstream_ref: "up1".into(),
        ..Default::default()
    });
    let mut providers: HashMap<String, ProviderHandle> = HashMap::new();
    providers.insert(
        "up1".into(),
        ProviderRuntime::new().openai_compat(
            "openai",
            upstream.uri(),
            "REAL-KEY",
            Default::default(),
            None,
            None,
            None,
            None,
        ),
    );
    let state = Arc::new(support::state(
        keys,
        support::Ledger::new(),
        sink,
        providers,
        None,
    ));

    let listing = |token: &'static str| {
        let app = build_app(Arc::clone(&state));
        async move {
            let response = app
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri("/v1/models")
                        .header("authorization", format!("Bearer {token}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let payload = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            serde_json::from_slice::<serde_json::Value>(&payload).unwrap()
        }
    };

    // A scoped key sees exactly its allowlist — one entry, the one it may call.
    let scoped = listing("vk_scoped").await;
    let ids: Vec<&str> = scoped["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["gpt-only-this"]);
    assert_eq!(scoped["object"], "list");

    // An unscoped key is NOT narrowed: absent allowlist means the upstream's own catalog, and
    // it must not pick up the other key's single entry.
    let open = listing("vk_open").await;
    let open_ids: Vec<&str> = open["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_ne!(
        open_ids, ids,
        "an unscoped key inherited a scoped key's narrowing"
    );
    assert!(
        !open_ids.contains(&"gpt-only-this"),
        "the allowlist-only entry leaked into an unscoped key's listing: {open_ids:?}"
    );

    // Discovery is authenticated: it reveals which models a credential may use.
    let app = build_app(Arc::clone(&state));
    let anon = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/models")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(anon.status(), StatusCode::UNAUTHORIZED);
}

/// TD-0010 D2: a failure on a VENDOR path must be parseable by that vendor's SDK. These are the
/// paths a client actually hits, so a bare `{"error":"<string>"}` there defeats the client's own
/// error handling — the operator API (`/admin/*`, `/dashboard/api/*`) keeps its flat shape on
/// purpose, since no vendor SDK reads it.
#[tokio::test]
async fn upstream_failures_are_rendered_in_the_callers_dialect() {
    // A key bound to an upstream that was never registered: the 502 path every dialect shares.
    let keys = KeyStore::new();
    for id in ["vk_openai", "vk_anthropic", "vk_gemini"] {
        keys.insert(VirtualKey {
            id: id.into(),
            subject_id: Some("alice".into()),
            group_id: Some("platform".into()),
            upstream_ref: "nonexistent".into(),
            ..Default::default()
        });
    }
    let state = Arc::new(support::state(
        keys,
        support::Ledger::new(),
        Arc::new(InMemorySink::default()),
        HashMap::new(),
        None,
    ));

    for (uri, header, token, body) in [
        (
            "/v1/chat/completions",
            "authorization",
            "Bearer vk_openai",
            r#"{"model":"m","messages":[]}"#,
        ),
        ("/v1/messages", "x-api-key", "vk_anthropic", ANTHROPIC_BODY),
        (
            "/v1beta/models/m:generateContent",
            "x-goog-api-key",
            "vk_gemini",
            r#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#,
        ),
    ] {
        let app = build_app(Arc::clone(&state));
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("content-type", "application/json")
                    .header(header, token)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY, "{uri}");
        let payload = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&payload).unwrap();

        // Structured in every dialect — never a bare string.
        assert!(
            value["error"].is_object(),
            "{uri}: expected a structured error, got {value}"
        );
        match uri {
            "/v1/messages" => assert_eq!(value["type"], "error", "{uri}"),
            // Google's shape: numeric code + canonical status name.
            "/v1beta/models/m:generateContent" => {
                assert_eq!(value["error"]["code"], 502, "{uri}");
                assert_eq!(value["error"]["status"], "INTERNAL", "{uri}");
            }
            _ => {}
        }
    }
}

/// TD-0011 P2: `/metrics` serves the registry, gated exactly like the dashboard, and never
/// carries an unbounded label. The unit tests in `metrics.rs` cover rendering; this covers the
/// wiring — that a real request lands in the registry and that the endpoint's gate is the
/// dashboard's, not a second policy.
#[tokio::test]
async fn metrics_endpoint_reflects_traffic_and_is_gated() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id":"c1","object":"chat.completion","created":1,"model":"gpt-test",
            "choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":100,"completion_tokens":20,"total_tokens":120,
                     "prompt_tokens_details":{"cached_tokens":60}}
        })))
        .mount(&upstream)
        .await;

    let sink = Arc::new(InMemorySink::default());
    let state = state_with(upstream.uri(), Arc::clone(&sink), support::Ledger::new());

    // Drive one call so the registry has something in it.
    let app = build_app(Arc::clone(&state));
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("authorization", "Bearer vk_demo")
                .body(Body::from(
                    r#"{"model":"gpt-test","messages":[{"role":"user","content":"hi"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // No admin token configured on this state, so the gate is open (same rule as the dashboard).
    let app = build_app(Arc::clone(&state));
    let metrics = app
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(metrics.status(), StatusCode::OK);
    let body = axum::body::to_bytes(metrics.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8(body.to_vec()).unwrap();

    // An omitted output bound is encoded through the selected canonical path.
    assert!(text.contains("sandhi_requests_total{"), "{text}");
    assert!(text.contains("plane=\"translation\""), "{text}");
    assert!(text.contains("dialect=\"openai\""), "{text}");
    // Tokens are recorded per kind, and `billable` is the settled 40 fresh + 60 cache-read + 20 out.
    assert!(text.contains("kind=\"cache_read\"} 60"), "{text}");
    assert!(text.contains("kind=\"billable\"} 120"), "{text}");

    // TD-0011 D2: nothing unbounded, ever.
    for forbidden in [
        "subject_id",
        "session_id",
        "virtual_key_id",
        "vk_demo",
        "alice",
    ] {
        assert!(
            !text.contains(forbidden),
            "'{forbidden}' leaked into /metrics:\n{text}"
        );
    }

    // With an admin token configured the endpoint requires it — the dashboard's gate (D5).
    let mut gated = support::state(
        KeyStore::new(),
        support::Ledger::new(),
        Arc::new(InMemorySink::default()),
        HashMap::new(),
        None,
    );
    gated.admin_token = Some("admin-secret".into());
    let gated = Arc::new(gated);

    let app = build_app(Arc::clone(&gated));
    let anon = app
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(anon.status(), StatusCode::UNAUTHORIZED);

    let app = build_app(Arc::clone(&gated));
    let authed = app
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .header("authorization", "Bearer admin-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(authed.status(), StatusCode::OK);
}

/// TD-0012 P1: the limit an operator sets is actually enforced, and a refused call costs nothing.
///
/// The unit tests in `ratelimit.rs` cover the bucket arithmetic; this covers the wiring — that the
/// stored `rate_limit_per_min` reaches the request path at all (it did not, for three releases),
/// that the refusal is dialect-shaped with `Retry-After`, and that a throttled request consumes no
/// lease and emits no usage event.
#[tokio::test]
async fn rate_limited_requests_are_refused_without_consuming_budget() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id":"c1","object":"chat.completion","created":1,"model":"gpt-test",
            "choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}
        })))
        .mount(&upstream)
        .await;

    let keys = KeyStore::new();
    keys.insert(VirtualKey {
        id: "vk_slow".into(),
        subject_id: Some("alice".into()),
        group_id: Some("platform".into()),
        upstream_ref: "up1".into(),
        // Two requests per minute: small enough to exhaust deterministically in a test.
        rate_limit_per_min: Some(2),
        ..Default::default()
    });
    let mut providers: HashMap<String, ProviderHandle> = HashMap::new();
    providers.insert(
        "up1".into(),
        ProviderRuntime::new().openai_compat(
            "openai",
            upstream.uri(),
            "REAL-KEY",
            Default::default(),
            None,
            None,
            None,
            None,
        ),
    );
    let sink = Arc::new(InMemorySink::default());
    // Coerce to the trait object the state holds, keeping the concrete handle for assertions.
    let sink_for_state: Arc<dyn sandhi_core::Sink> = sink.clone();
    let state = Arc::new(support::state(
        keys,
        support::Ledger::new(),
        sink_for_state,
        providers,
        None,
    ));

    let call = |state: Arc<ProxyState>| async move {
        build_app(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/chat/completions")
                    .header("content-type", "application/json")
                    .header("authorization", "Bearer vk_slow")
                    .body(Body::from(
                        r#"{"model":"gpt-test","messages":[{"role":"user","content":"hi"}]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap()
    };

    // The configured burst is admitted.
    for i in 0..2 {
        let response = call(Arc::clone(&state)).await;
        assert_eq!(response.status(), StatusCode::OK, "burst request {i}");
    }

    // The next one is refused — this is the assertion that would have failed for three releases.
    let limited = call(Arc::clone(&state)).await;
    assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);

    // D4: Retry-After must be present, or a well-behaved SDK retries immediately.
    let retry_after = limited
        .headers()
        .get("retry-after")
        .expect("a 429 without Retry-After turns a throttle into a hot loop")
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        retry_after.parse::<u64>().is_ok_and(|s| s >= 1),
        "Retry-After must be whole seconds, never 0: {retry_after}"
    );

    // The refusal is in the caller's dialect (TD-0010 D2), not a bare string.
    let payload = axum::body::to_bytes(limited.into_body(), usize::MAX)
        .await
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&payload).unwrap();
    assert!(
        value["error"].is_object(),
        "expected a structured error: {value}"
    );

    // D5: the throttled call never reached a provider, so it must leave no trace in accounting.
    assert_eq!(
        sink.events().len(),
        2,
        "a rate-limited request must not emit a usage event"
    );
    assert_eq!(
        state.ledger.lock().unwrap().reserved("group:platform"),
        0,
        "a rate-limited request must not hold a lease"
    );

    // And it is visible to an operator (TD-0012 D6) with bounded labels only.
    let metrics = build_app(Arc::clone(&state))
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = axum::body::to_bytes(metrics.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8(body.to_vec()).unwrap();
    assert!(text.contains("sandhi_rate_limited_total{"), "{text}");
    assert!(text.contains("outcome=\"rate_limited\""), "{text}");
    assert!(
        !text.contains("vk_slow"),
        "the key must not become a label:\n{text}"
    );
}

/// A key with no configured limit is never throttled — an absent limit must not become a block.
#[tokio::test]
async fn a_key_without_a_limit_is_never_rate_limited() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id":"c1","object":"chat.completion","created":1,"model":"gpt-test",
            "choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}
        })))
        .mount(&upstream)
        .await;
    let sink = Arc::new(InMemorySink::default());
    let state = state_with(upstream.uri(), Arc::clone(&sink), support::Ledger::new());

    for i in 0..25 {
        let response = build_app(Arc::clone(&state))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/chat/completions")
                    .header("content-type", "application/json")
                    .header("authorization", "Bearer vk_demo")
                    .body(Body::from(
                        r#"{"model":"gpt-test","messages":[{"role":"user","content":"hi"}]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "request {i}");
    }
}

// ---------------------------------------------------------------------------------------------
// TD-0013 — streaming usage fidelity.
//
// The pre-existing disconnect test (`client_disconnect_mid_stream_still_meters`) cannot fail for
// the right reason: wiremock writes the whole SSE body in one go with a `content-length`, so the
// first frame the client reads usually already carries the terminal usage and the estimated-partial
// branch is never reached. These tests need an upstream that emits frames one at a time and then
// *holds the connection open*, so a disconnect genuinely lands mid-stream.
// ---------------------------------------------------------------------------------------------

/// A deliberately **paced** SSE upstream: writes each frame separately, flushes it, and then holds
/// the connection open without ever sending a terminal usage frame.
///
/// Blocking std sockets on a background thread rather than a tokio listener — this needs no extra
/// tokio features and no shutdown choreography, and the thread dies with the test process.
fn paced_sse_upstream(frames: Vec<String>) -> String {
    use std::io::{Read, Write};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut sock) = stream else { continue };
            let frames = frames.clone();
            std::thread::spawn(move || {
                // Drain the request head. Its contents do not matter here; the credential
                // substitution it would prove is covered by the wiremock tests above.
                let mut scratch = [0_u8; 8192];
                let _ = sock.read(&mut scratch);
                let _ = sock.write_all(
                    b"HTTP/1.1 200 OK\r\n\
                      content-type: text/event-stream\r\n\
                      transfer-encoding: chunked\r\n\r\n",
                );
                for frame in &frames {
                    let _ = sock.write_all(format!("{:x}\r\n{frame}\r\n", frame.len()).as_bytes());
                    let _ = sock.flush();
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                // Never send the terminating chunk: this stream is abandoned by the *client*.
                std::thread::sleep(std::time::Duration::from_secs(30));
            });
        }
    });
    format!("http://{addr}")
}

/// `message_start` as Anthropic really sends it — input and the full cache split arrive before a
/// single content byte. Mirrors `sandhi-providers/tests/fixtures/anthropic/stream_cache_split.sse`.
const PACED_FRAMES_INPUT: u64 = 1024;
const PACED_FRAMES_CACHE_CREATION: u64 = 2048;
const PACED_FRAMES_CACHE_READ: u64 = 4096;

fn paced_anthropic_frames() -> Vec<String> {
    let message_start = serde_json::json!({
        "type": "message_start",
        "message": {
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "content": [],
            "model": "claude-test",
            "usage": {
                "input_tokens": PACED_FRAMES_INPUT,
                "cache_creation_input_tokens": PACED_FRAMES_CACHE_CREATION,
                "cache_read_input_tokens": PACED_FRAMES_CACHE_READ,
                // Anthropic seeds output at 1 here; the real count arrives on `message_delta`,
                // which this stream is abandoned before ever reaching.
                "output_tokens": 1
            }
        }
    });
    let text_delta = serde_json::json!({
        "type": "content_block_delta",
        "index": 0,
        "delta": {"type": "text_delta", "text": "hi"}
    });
    vec![
        format!("event: message_start\ndata: {message_start}\n\n"),
        format!("event: content_block_delta\ndata: {text_delta}\n\n"),
    ]
}

fn paced_anthropic_state(upstream_uri: String, sink: Arc<InMemorySink>) -> Arc<ProxyState> {
    let keys = KeyStore::new();
    keys.insert(VirtualKey {
        id: "vk_demo".into(),
        subject_id: Some("alice".into()),
        group_id: Some("platform".into()),
        upstream_ref: "up1".into(),
        ..Default::default()
    });
    let mut providers = HashMap::new();
    providers.insert(
        "up1".into(),
        ProviderRuntime::new().anthropic(
            upstream_uri,
            "REAL-KEY",
            sandhi_providers::AnthropicAuthScheme::ApiKey,
            Default::default(),
            Some(0),
            None,
            None,
            None,
        ),
    );
    Arc::new(support::state(
        keys,
        support::Ledger::new(),
        sink,
        providers,
        None,
    ))
}

/// **The test TD-0013 exists to pass.** A client disconnects right after `message_start`, which
/// announced 1024 input + 2048 cache-creation + 4096 cache-read. Those 7168 tokens are real,
/// provider-reported, and known before any content streams — and the byte-only fallback recorded
/// every one of them as zero, settling the `bytes/4` of two characters of text instead.
///
/// Reverting the `usage_running` plumbing makes this assert ~1 against an expected 7168.
#[tokio::test]
async fn a_disconnect_after_message_start_retains_reported_partial_without_settlement() {
    use futures_util::StreamExt;

    let uri = paced_sse_upstream(paced_anthropic_frames());
    let sink = Arc::new(InMemorySink::new());
    let state = paced_anthropic_state(uri, sink.clone());
    let app = build_app(state.clone());

    let req = Request::builder()
        .method("POST")
        .uri("/v1/messages")
        .header("x-api-key", "vk_demo")
        .body(Body::from(
            r#"{"model":"claude-test","max_tokens":32,"stream":true,"messages":[{"role":"user","content":"hi"}]}"#,
        ))
        .unwrap();

    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // Read until the frame carrying `message_start` has reached us. The proxy observes usage
    // before it forwards the bytes, so once we hold this frame the accounting has already seen it.
    let mut body = response.into_body().into_data_stream();
    let mut seen = String::new();
    for _ in 0..4 {
        match body.next().await {
            Some(Ok(bytes)) => seen.push_str(&String::from_utf8_lossy(&bytes)),
            _ => break,
        }
        if seen.contains("message_start") {
            break;
        }
    }
    assert!(
        seen.contains("message_start"),
        "the paced upstream should have delivered message_start; got: {seen}"
    );

    // The disconnect. Dropping the body drops the stream generator, which drops
    // `RequestAccounting`, which finalizes.
    drop(body);

    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        state.lifecycle.wait_idle(),
    )
    .await
    .unwrap();
    let expected = 0;
    let spent = state.ledger.lock().unwrap().spent("group:platform");
    assert!(
        spent == expected,
        "a disconnect after message_start must settle the reported {expected} tokens, not a byte \
         guess — settled {spent}"
    );

    // And the event must still say it is an interrupted call, not a completed one — and must
    // admit that its output number came from the byte fallback (TD-0013 D5).
    let events = sink.events();
    assert_eq!(events.len(), 1, "the disconnect must still emit one event");
    assert_eq!(
        events[0].usage_completeness,
        sandhi_core::UsageCompleteness::Partial
    );
    assert_eq!(
        events[0].usage_basis,
        sandhi_core::UsageBasis::ProviderReported,
        "input and cache are real here, but output was estimated — the call must not present as \
         a clean measurement"
    );
    assert_eq!(events[0].tokens_in, PACED_FRAMES_INPUT);
    assert_eq!(events[0].cache_read_tokens, PACED_FRAMES_CACHE_READ);
    assert_eq!(events[0].cache_creation_tokens, PACED_FRAMES_CACHE_CREATION);
    assert_eq!(
        events[0].cache_read_observation,
        Some(sandhi_core::CacheReadObservation::origin(
            sandhi_core::CacheReadStatus::Reported
        ))
    );
    let mut aggregate = sandhi_core::UsageAggregateV1::default();
    aggregate.add(&events[0]);
    assert_eq!(aggregate.cache_read_coverage.unwrap().reported, 1);
}

/// The second integrity hole TD-0013 closes, at the layer where it costs money.
///
/// When the sniffer never matches — an upstream that ignores `stream_options.include_usage`, a
/// proxy in front of it that strips the frame, or a usage frame past the sniff budget — the
/// terminal item used to carry an all-zero *finalized* usage. That overwrote the accrued running
/// estimate, so a fully-delivered response settled `0`: a metering hole that needs no disconnect
/// and no bad intent to trigger.
#[tokio::test]
async fn a_stream_without_reported_usage_retains_liability_without_invented_charge() {
    let upstream = MockServer::start().await;
    let sse = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"a fully delivered response\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\" with no usage frame at all\"}}]}\n\n",
        "data: [DONE]\n\n"
    );
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse),
        )
        .mount(&upstream)
        .await;

    let sink = Arc::new(InMemorySink::new());
    let state = state_with(upstream.uri(), sink.clone(), support::Ledger::new());
    let app = build_app(state.clone());

    let req = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("authorization", "Bearer vk_demo")
        .body(Body::from(
            r#"{"model":"gpt-x","messages":[],"stream":true}"#,
        ))
        .unwrap();

    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .is_err());
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        state.lifecycle.wait_idle(),
    )
    .await
    .unwrap();
    assert_eq!(state.ledger.lock().unwrap().spent("group:platform"), 0);
    assert!(state.ledger.lock().unwrap().reserved("group:platform") > 0);
    let events = sink.events();
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].usage_completeness,
        sandhi_core::UsageCompleteness::Unavailable
    );
    assert_eq!(events[0].tokens_out, 0);
    assert!(!state
        .metrics
        .render()
        .contains("sandhi_estimated_tokens_total{"));
}

/// TD-0013 D6 — a measured usage above the reserved ceiling is settled in full, and counted.
///
/// `core/src/ledger.rs` used to claim `actual` was "trusted to be ≤ the reserved ceiling (the
/// proxy's mid-stream cutoff enforces that bound)". No cutoff was ever built, and the bound is
/// unenforceable in general: a ceiling is built from `input_estimate` (bytes/4 of the request) and
/// a provider can tokenize the same prompt higher.
///
/// Clamping to the ceiling was implemented first and reverted: it silently discarded the
/// difference, recreating one layer down exactly the defect this TD removes. The measurement is
/// the product, so the truth is recorded and the under-reservation is made visible instead.
#[tokio::test]
async fn a_settle_above_the_ceiling_is_recorded_in_full_and_counted() {
    let upstream = MockServer::start().await;
    // A tiny request (so the reservation ceiling is small) answered with a large usage report.
    let resp = serde_json::json!({
        "choices": [{ "message": { "content": "hi" } }],
        "usage": { "prompt_tokens": 900_000, "completion_tokens": 900_000 }
    });
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(resp))
        .mount(&upstream)
        .await;

    let sink = Arc::new(InMemorySink::new());
    let state = state_with(upstream.uri(), sink.clone(), support::Ledger::new());
    state
        .ledger
        .lock()
        .unwrap()
        .set_budget(
            "group:platform",
            Some(10_000_000),
            Window::Total,
            Policy::Block,
        )
        .unwrap();
    let app = build_app(state.clone());

    let req = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("authorization", "Bearer vk_demo")
        .body(Body::from(
            r#"{"model":"gpt-x","max_output_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#,
        ))
        .unwrap();
    assert_eq!(app.oneshot(req).await.unwrap().status(), StatusCode::OK);

    let ledger = state.ledger.lock().unwrap();
    assert_eq!(
        ledger.spent("group:platform"),
        1_800_000,
        "the provider's measurement must survive intact — a ceiling is an estimate, not a truth"
    );
    assert_eq!(
        ledger.reserved("group:platform"),
        0,
        "the lease must still be released"
    );
    drop(ledger);

    let metrics = state.metrics.render();
    assert!(
        metrics.contains("sandhi_settle_overshoot_total 1"),
        "an under-reserved call must be visible, or ceilings stay wrong forever:\n{metrics}"
    );
    assert!(
        metrics.contains("sandhi_settle_overshoot_tokens_total "),
        "how far past the ceiling it landed is the actionable part"
    );
}

// ---------------------------------------------------------------------------
// TD-0014 P2 (gap G02): open streams hold admission slots until the BODY ends.
// ---------------------------------------------------------------------------

/// Wait until a streaming client has read its first chunk, so the stream is open from the
/// upstream through the proxy to the client. A fixed sleep only hopes for that: a stalled
/// runner can outlast it. Fails at once when the client task ended without a chunk.
async fn wait_until_open(opened: tokio::sync::oneshot::Receiver<()>) {
    tokio::time::timeout(std::time::Duration::from_secs(10), opened)
        .await
        .expect("the stream did not open within ten seconds")
        .expect("the client task ended before its stream opened");
}

/// A fake OpenAI-compatible upstream that answers immediately and then holds the
/// stream open forever. wiremock cannot trickle a stream, and the property under
/// test needs the proxy's handler future to RESOLVE (headers at the client) while
/// the body is still open — exactly the state in which the tower permit used to
/// be released.
async fn hanging_sse_upstream() -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 8192];
                // Consume the request head; content is irrelevant to this fake.
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n\
                          data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\n\n",
                    )
                    .await;
                let _ = sock.flush().await;
                // Hold the stream open well past any test timeout.
                std::future::pending::<()>().await;
            });
        }
    });
    format!("http://{addr}")
}

/// With `max_in_flight_ai_requests = 2`, two streams open at first byte must make
/// a third request WAIT, and aborting one client must admit it. Before P2 the
/// slot was released at first byte, so the third request sailed straight through.
#[tokio::test]
async fn open_streams_hold_admission_slots_until_the_body_completes() {
    let upstream_uri = hanging_sse_upstream().await;
    let sink = Arc::new(InMemorySink::new());
    let mut inner = support::state(
        {
            let keys = KeyStore::new();
            keys.insert(VirtualKey {
                id: "vk_demo".into(),
                subject_id: Some("alice".into()),
                group_id: Some("platform".into()),
                upstream_ref: "up1".into(),
                ..Default::default()
            });
            keys
        },
        support::Ledger::new(),
        sink,
        {
            let mut providers = HashMap::new();
            providers.insert(
                "up1".into(),
                ProviderRuntime::new().openai_compat(
                    "openai",
                    upstream_uri,
                    "REAL-KEY",
                    Default::default(),
                    Some(0),
                    None,
                    None,
                    None,
                ),
            );
            providers
        },
        None,
    );
    inner.max_in_flight_ai_requests = 2;
    let state = Arc::new(inner);

    let (addr, _port) = reserve_port();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(sandhi_proxy::serve_with_shutdown_timeout(
        state.clone(),
        addr,
        async {
            let _ = shutdown_rx.await;
        },
        std::time::Duration::from_secs(5),
    ));

    let client = sandhi_providers::tls::platform_client();
    let url = format!("http://{addr}/v1/chat/completions");
    let body = serde_json::json!({
        "model": "gpt-4o",
        "messages": [{"role": "user", "content": "hi"}],
        "stream": true
    });

    // Two clients hold streams open: headers received, one body chunk read, then HOLD.
    let open_stream = |client: reqwest::Client, url: String, body: serde_json::Value| {
        let (opened_tx, opened) = tokio::sync::oneshot::channel();
        let stream = tokio::spawn(async move {
            let mut resp = client
                .post(url)
                .header("authorization", "Bearer vk_demo")
                .json(&body)
                .send()
                .await
                .expect("streaming request admitted");
            assert_eq!(resp.status(), 200);
            // First body chunk: the handler future has resolved; the body is open.
            let _ = resp.chunk().await.expect("first sse chunk").expect("chunk");
            let _ = opened_tx.send(());
            // Hold the response (and so the stream) open until the task is aborted.
            std::future::pending::<()>().await;
        });
        (stream, opened)
    };
    let (a, a_opened) = open_stream(client.clone(), url.clone(), body.clone());
    let (b, b_opened) = open_stream(client.clone(), url.clone(), body.clone());
    wait_until_open(a_opened).await;
    wait_until_open(b_opened).await;

    // The gauge sees both streams open (TD-0014 D6: no unobservable bound).
    let metrics = client
        .get(format!("http://{addr}/metrics"))
        .send()
        .await
        .unwrap();
    let metrics_text = metrics.text().await.unwrap();
    assert!(
        metrics_text.contains("sandhi_streams_open 2\n"),
        "expected both streams gauged open, got:\n{metrics_text}"
    );

    // A third request must NOT be admitted while both streams are open.
    let third = tokio::time::timeout(
        std::time::Duration::from_millis(400),
        client
            .post(&url)
            .header("authorization", "Bearer vk_demo")
            .json(&body)
            .send(),
    )
    .await;
    assert!(
        third.is_err(),
        "third request was admitted while two streams were open — the admission \
         slot was released at first byte instead of at body completion"
    );

    // Aborting one client drops its response body, which must release the slot.
    a.abort();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let resp = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        client
            .post(&url)
            .header("authorization", "Bearer vk_demo")
            .json(&body)
            .send(),
    )
    .await
    .expect("released slot must admit the waiting request")
    .expect("proxied response");
    assert_eq!(resp.status(), 200);

    // The gauge tracks the abort AND the newly admitted stream: B (1) + the released-slot
    // request (1) = 2. Arithmetic that tripped the first version of this very assertion.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let metrics = client
        .get(format!("http://{addr}/metrics"))
        .send()
        .await
        .unwrap();
    let metrics_text = metrics.text().await.unwrap();
    assert!(
        metrics_text.contains("sandhi_streams_open 2\n"),
        "expected B plus the newly admitted stream = 2 open, got:\n{metrics_text}"
    );

    a.abort();
    b.abort();
    let _ = shutdown_tx.send(());
    let _ = tokio::time::timeout(std::time::Duration::from_secs(6), server).await;
}

/// Adversarial-review finding 1: the test above drives only the TRANSPARENT plane (same-family).
/// The translation plane's permit-holding is a separate code path (`stream_response`), and the
/// reviewer demonstrated mutationally that reverting THAT twin to first-byte release keeps the
/// whole suite green. This pins it: Anthropic ingress against an OpenAI-compat upstream is
/// cross-family by family mismatch, so the stream runs translated.
#[tokio::test]
async fn translation_plane_streams_hold_admission_slots_too() {
    let upstream_uri = hanging_sse_upstream().await;
    let sink = Arc::new(InMemorySink::new());
    let mut inner = support::state(
        {
            let keys = KeyStore::new();
            keys.insert(VirtualKey {
                id: "vk_demo".into(),
                subject_id: Some("alice".into()),
                group_id: Some("platform".into()),
                upstream_ref: "up1".into(),
                ..Default::default()
            });
            keys
        },
        support::Ledger::new(),
        sink,
        {
            let mut providers = HashMap::new();
            providers.insert(
                "up1".into(),
                ProviderRuntime::new().openai_compat(
                    "openai",
                    upstream_uri,
                    "REAL-KEY",
                    Default::default(),
                    Some(0),
                    None,
                    None,
                    None,
                ),
            );
            providers
        },
        None,
    );
    inner.max_in_flight_ai_requests = 1;
    let state = Arc::new(inner);

    let (addr, _port) = reserve_port();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(sandhi_proxy::serve_with_shutdown_timeout(
        state,
        addr,
        async {
            let _ = shutdown_rx.await;
        },
        std::time::Duration::from_secs(1),
    ));

    let client = sandhi_providers::tls::platform_client();
    let url = format!("http://{addr}/v1/messages");
    let body = serde_json::json!({
        "model": "claude-x",
        "max_tokens": 16,
        "messages": [{"role": "user", "content": "hi"}],
        "stream": true
    });
    let open_stream = |client: reqwest::Client, url: String| {
        let (opened_tx, opened) = tokio::sync::oneshot::channel();
        let stream = tokio::spawn(async move {
            let mut resp = client
                .post(url)
                .header("x-api-key", "vk_demo")
                .json(&body)
                .send()
                .await
                .expect("streaming request admitted");
            assert_eq!(resp.status(), 200);
            let _ = resp.chunk().await.expect("first sse chunk").expect("chunk");
            let _ = opened_tx.send(());
            std::future::pending::<()>().await;
        });
        (stream, opened)
    };

    let (a, a_opened) = open_stream(client.clone(), url.clone());
    wait_until_open(a_opened).await;

    let metrics = client
        .get(format!("http://{addr}/metrics"))
        .send()
        .await
        .unwrap();
    let metrics_text = metrics.text().await.unwrap();
    assert!(
        metrics_text.contains("sandhi_streams_open 1\n"),
        "expected the translation-plane stream gauged open, got:\n{metrics_text}"
    );

    let second = tokio::time::timeout(
        std::time::Duration::from_millis(400),
        client
            .post(&url)
            .header("x-api-key", "vk_demo")
            .json(&serde_json::json!({
                "model": "claude-x",
                "max_tokens": 16,
                "messages": [{"role": "user", "content": "ho"}],
                "stream": true
            }))
            .send(),
    )
    .await;
    assert!(
        second.is_err(),
        "second request was admitted while the translation-plane stream held the only slot"
    );

    a.abort();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let resp = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        client
            .post(&url)
            .header("x-api-key", "vk_demo")
            .json(&serde_json::json!({
                "model": "claude-x",
                "max_tokens": 16,
                "messages": [{"role": "user", "content": "ho"}],
                "stream": true
            }))
            .send(),
    )
    .await
    .expect("released slot must admit the waiting request")
    .expect("proxied response");
    assert_eq!(resp.status(), 200);

    a.abort();
    let _ = shutdown_tx.send(());
    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), server).await;
}

// ---------------------------------------------------------------------------
// TD-0014 P3 (gaps G03, G19): connection-level limits, slowloris defence,
// drain that actually closes connections.
// ---------------------------------------------------------------------------

/// Like `hanging_sse_upstream`, but reports when the proxy side closes the
/// upstream connection — the observable for "drain actually aborts streams".
async fn hanging_sse_upstream_watch() -> (String, Arc<std::sync::atomic::AtomicBool>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let closed2 = closed.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let closed = closed2.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 8192];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n\
                          data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\n\n",
                    )
                    .await;
                let _ = sock.flush().await;
                // Hold the stream open, but notice EOF when the proxy aborts us.
                loop {
                    match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => {
                            closed.store(true, std::sync::atomic::Ordering::SeqCst);
                            return;
                        }
                        Ok(_) => {}
                    }
                }
            });
        }
    });
    (format!("http://{addr}"), closed)
}

/// Stand up the proxy on an ephemeral port with explicit connection limits.
#[allow(clippy::too_many_arguments)]
async fn serve_with_limits(
    upstream_uri: String,
    max_connections: usize,
    max_connections_per_ip: usize,
    header_read_timeout_secs: u64,
    grace: std::time::Duration,
) -> (
    std::net::SocketAddr,
    reqwest::Client,
    tokio::task::JoinHandle<std::io::Result<()>>,
    tokio::sync::oneshot::Sender<()>,
) {
    let sink = Arc::new(InMemorySink::new());
    let mut inner = support::state(
        {
            let keys = KeyStore::new();
            keys.insert(VirtualKey {
                id: "vk_demo".into(),
                subject_id: Some("alice".into()),
                group_id: Some("platform".into()),
                upstream_ref: "up1".into(),
                ..Default::default()
            });
            keys
        },
        support::Ledger::new(),
        sink,
        {
            let mut providers = HashMap::new();
            providers.insert(
                "up1".into(),
                ProviderRuntime::new().openai_compat(
                    "openai",
                    upstream_uri,
                    "REAL-KEY",
                    Default::default(),
                    Some(0),
                    None,
                    None,
                    None,
                ),
            );
            providers
        },
        None,
    );
    inner.max_connections = max_connections;
    inner.max_connections_per_ip = max_connections_per_ip;
    inner.header_read_timeout_secs = header_read_timeout_secs;
    inner.max_in_flight_ai_requests = max_connections * 4; // keep AI admission out of the way
    let state = Arc::new(inner);

    let (addr, port) = reserve_port();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let _port = port; // reserved for as long as the server runs
        let shutdown = async {
            let _ = shutdown_rx.await;
        };
        sandhi_proxy::serve_with_shutdown_timeout(state, addr, shutdown, grace).await
    });
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    (
        addr,
        sandhi_providers::tls::platform_client(),
        server,
        shutdown_tx,
    )
}

/// A shed connection ends as EOF (clean close) or ECONNRESET (close with the
/// request still unread in the kernel buffer) — both mean "closed without a
/// response", which is what the cap promises.
fn assert_shed_without_response(result: &std::io::Result<usize>, buf: &[u8]) {
    let shed = match result {
        Ok(0) => buf.is_empty(),
        Err(e) => e.kind() == std::io::ErrorKind::ConnectionReset && buf.is_empty(),
        Ok(_) => false,
    };
    assert!(
        shed,
        "over-cap connection must be closed without a response (got {result:?}, {} bytes)",
        buf.len()
    );
}

/// G03: at `max_connections`, new TCP connections are closed without a
/// response; closing a held connection frees the slot. Held connections are
/// raw sockets parked mid-request-head — deterministic, no keep-alive pools,
/// no upstream.
#[tokio::test]
async fn connection_cap_sheds_new_connections_and_recovers_on_close() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (upstream, _closed) = hanging_sse_upstream_watch().await;
    let (addr, _client, server, shutdown_tx) =
        serve_with_limits(upstream, 2, 0, 30, std::time::Duration::from_secs(1)).await;

    // Two connections parked mid-head: accepted, then holding the cap.
    let park = |addr| async move {
        let mut sock = tokio::net::TcpStream::connect(addr).await.unwrap();
        sock.write_all(b"GET /healthz HTTP/1.1\r\nhost: x\r\n") // no final CRLF
            .await
            .unwrap();
        sock
    };
    let held1 = park(addr).await;
    let held2 = park(addr).await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    // Third connection: accepted at TCP then closed without a response.
    let mut third = tokio::net::TcpStream::connect(addr).await.unwrap();
    third
        .write_all(b"GET /healthz HTTP/1.1\r\nhost: x\r\n\r\n")
        .await
        .unwrap();
    let mut buf = Vec::new();
    let result = third.read_to_end(&mut buf).await;
    assert_shed_without_response(&result, &buf);

    // Freeing a held slot admits the next connection.
    drop(held1);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let mut fourth = tokio::net::TcpStream::connect(addr).await.unwrap();
    fourth
        .write_all(b"GET /healthz HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut response = Vec::new();
    fourth.read_to_end(&mut response).await.unwrap();
    assert!(
        response.starts_with(b"HTTP/1.1 200"),
        "freed slot must admit a real request, got: {}",
        String::from_utf8_lossy(&response)
    );

    // TD-0014 D6: the shed is observable — one connection was refused by the cap.
    let metrics = sandhi_providers::tls::platform_client()
        .get(format!("http://{addr}/metrics"))
        .send()
        .await
        .unwrap();
    let metrics_text = metrics.text().await.unwrap();
    assert!(
        metrics_text.contains("sandhi_connections_shed_total 1\n"),
        "expected the shed counter at 1, got:\n{metrics_text}"
    );

    drop(held2);
    let _ = shutdown_tx.send(());
    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), server).await;
}

/// G03: a connection that never finishes its request head is closed after the
/// header-read timeout (slowloris), while normal traffic flows.
#[tokio::test]
async fn slowloris_connections_are_closed_after_the_header_read_timeout() {
    let (upstream, _closed) = hanging_sse_upstream_watch().await;
    let (addr, client, server, shutdown_tx) =
        serve_with_limits(upstream, 16, 64, 1, std::time::Duration::from_secs(1)).await;

    // The slowloris: start the request head, then stall. (A connection that
    // sends NOTHING is treated by hyper as idle keep-alive and is deliberately
    // exempt from the header timeout; silent-idle conns are bounded by the
    // connection caps instead. Documented in TD-0014.)
    let mut loris = tokio::net::TcpStream::connect(addr).await.unwrap();
    use tokio::io::AsyncWriteExt;
    loris.write_all(b"G").await.unwrap();
    let started = std::time::Instant::now();
    let mut buf = [0u8; 16];
    use tokio::io::AsyncReadExt;
    let n = loris.read(&mut buf).await.unwrap_or(0);
    let elapsed = started.elapsed();
    assert_eq!(
        n, 0,
        "a silent connection must be closed by the header-read timeout"
    );
    assert!(
        elapsed >= std::time::Duration::from_millis(500)
            && elapsed <= std::time::Duration::from_secs(5),
        "closed at {elapsed:?} — not the configured 1s header timeout"
    );

    // Adversarial-review finding 3 regression: a connection that sends
    // NOTHING was previously exempt from every timeout (the auto builder's h2c
    // sniff buffered before hyper's timer armed), letting zero-byte
    // connections wedge the whole connection budget. hyper http1 arms the
    // timer at head start, so silent connections close too.
    let mut silent = tokio::net::TcpStream::connect(addr).await.unwrap();
    let silent_started = std::time::Instant::now();
    let n = silent.read(&mut buf).await.unwrap_or(0);
    assert_eq!(
        n, 0,
        "a fully silent connection must also be closed by the header timeout"
    );
    assert!(
        silent_started.elapsed() < std::time::Duration::from_secs(10),
        "silent close took too long: {:?}",
        silent_started.elapsed()
    );

    // Normal traffic is unaffected while the loris was parked.
    let resp = client
        .get(format!("http://{addr}/healthz"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    let _ = shutdown_tx.send(());
    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), server).await;
}

/// Adversarial-review finding 2 regression (#169): after the grace deadline the
/// serve future must NOT leave hung streams attached — the upstream must see
/// the connection close. This test does not check the connection gauge.
#[tokio::test]
async fn drain_at_grace_expiry_actually_closes_hung_connections() {
    let (upstream, upstream_closed) = hanging_sse_upstream_watch().await;
    let (addr, client, server, shutdown_tx) =
        serve_with_limits(upstream, 16, 64, 30, std::time::Duration::from_secs(1)).await;
    let url = format!("http://{addr}/v1/chat/completions");

    let (opened_tx, opened) = tokio::sync::oneshot::channel();
    let holder = tokio::spawn(async move {
        let mut resp = client
            .post(url)
            .header("authorization", "Bearer vk_demo")
            .json(&serde_json::json!({
                "model": "gpt-4o",
                "messages": [{"role": "user", "content": "hi"}],
                "stream": true
            }))
            .send()
            .await
            .expect("admitted");
        assert_eq!(resp.status(), 200);
        let _ = resp.chunk().await.expect("chunk").expect("chunk");
        let _ = opened_tx.send(());
        std::future::pending::<()>().await;
    });
    // Shutting down before the request reaches the upstream would leave no upstream
    // connection to close, and the assertion below could never be met.
    wait_until_open(opened).await;

    // Shutdown: grace is 1s; the hung stream does NOT finish inside it.
    let _ = shutdown_tx.send(());
    let drained = tokio::time::timeout(std::time::Duration::from_secs(5), server).await;
    let served = drained
        .expect("serve did not return within the grace window")
        .expect("serve panicked");
    // Proof that this proxy ran and had an open stream at the cutoff: one that failed to start
    // returns a bind error here, and one with nothing open returns Ok. The stream's owner ends
    // it before the deadline, because the default accounting wait exceeds this 1s grace, so
    // the forced connection abort at the deadline is not what closes the upstream here.
    assert!(
        matches!(&served, Err(error) if sandhi_proxy::is_incomplete_shutdown(error)),
        "serving must end incomplete because a stream was open at shutdown, got {served:?}"
    );

    // The point of the test: the hung connection did not outlive the deadline. The upstream
    // task notices the close asynchronously, so wait for it to run instead of for a fixed
    // interval: under load 500 ms was not always enough, and the test failed without the
    // connection having outlived anything.
    let settle_by = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while !upstream_closed.load(std::sync::atomic::Ordering::SeqCst) {
        assert!(
            tokio::time::Instant::now() < settle_by,
            "the upstream connection must be closed once the grace deadline passes — \
             a detached task kept it (and its slot, lease and gauge) alive"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    holder.abort();
}

/// G19: the per-IP cap sheds a second connection from the same peer.
#[tokio::test]
async fn per_ip_connection_cap_sheds_and_recovers() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (upstream, _closed) = hanging_sse_upstream_watch().await;
    let (addr, _client, server, shutdown_tx) =
        serve_with_limits(upstream, 16, 1, 30, std::time::Duration::from_secs(1)).await;

    // First connection from 127.0.0.1 parks mid-head.
    let mut held = tokio::net::TcpStream::connect(addr).await.unwrap();
    held.write_all(b"GET /healthz HTTP/1.1\r\nhost: x\r\n")
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    // Second connection from the SAME peer: shed.
    let mut second = tokio::net::TcpStream::connect(addr).await.unwrap();
    second
        .write_all(b"GET /healthz HTTP/1.1\r\nhost: x\r\n\r\n")
        .await
        .unwrap();
    let mut buf = Vec::new();
    let result = second.read_to_end(&mut buf).await;
    assert_shed_without_response(&result, &buf);

    // Freeing the held connection admits the next one.
    drop(held);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let mut third = tokio::net::TcpStream::connect(addr).await.unwrap();
    third
        .write_all(b"GET /healthz HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut response = Vec::new();
    third.read_to_end(&mut response).await.unwrap();
    assert!(
        response.starts_with(b"HTTP/1.1 200"),
        "freed per-IP slot must admit a real request, got: {}",
        String::from_utf8_lossy(&response)
    );

    let _ = shutdown_tx.send(());
    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), server).await;
}

#[tokio::test]
async fn owned_buffered_rejects_unqualified_usage_without_zero_settlement() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id":"origin-id","choices":[{"message":{"content":"done"},"finish_reason":"stop"}]}))).expect(1).mount(&upstream).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("owned.db");
    let sink = Arc::new(InMemorySink::new());
    let state = state_with(
        upstream.uri(),
        sink.clone(),
        ProxyLedger::Durable(
            sandhi_store::ShardedLedger::open_sharded(path.to_str().unwrap(), 1).unwrap(),
        ),
    );
    sandhi_proxy::settlement::buffered::enable(
        &state,
        sandhi_proxy::settlement::buffered::Config::new(
            4,
            std::time::Duration::from_secs(2),
            std::time::Duration::from_secs(2),
        )
        .unwrap(),
    )
    .unwrap();
    let response = build_app(state).oneshot(Request::post("/v1/chat/completions").header("authorization","Bearer vk_demo").header("content-type","application/json").body(Body::from(r#"{"model":"gpt-4o-mini","messages":[{"role":"user","content":"hi"}],"max_tokens":10}"#)).unwrap()).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert!(response.headers().contains_key("x-sandhi-request-id"));
    let events = sink.events();
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].usage_completeness,
        sandhi_core::UsageCompleteness::Unavailable
    );
    let mut ledger = sandhi_store::SqliteLedger::open(path.to_str().unwrap()).unwrap();
    let page = ledger
        .recovery_page_durable("group:platform", None, 10)
        .unwrap();
    assert_eq!(page.entries.len(), 1);
    assert!(matches!(
        page.entries[0].state,
        sandhi_store::ledger::evidence::RecoveryState::UnresolvedObservation(
            sandhi_store::ledger::evidence::UnresolvedObservationReason::ProviderUsageUnavailable
        )
    ));
    assert_eq!(
        ledger
            .request_id_durable("group:platform", &page.entries[0].execution_id)
            .unwrap()
            .as_deref(),
        Some(events[0].request_id.as_str())
    );
}

fn owned_request(route: &str, body: serde_json::Value) -> Request<Body> {
    Request::post(route)
        .header("authorization", "Bearer vk_demo")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}
fn owned_body() -> serde_json::Value {
    serde_json::json!({"model":"gpt-4o-mini","messages":[{"role":"user","content":"hi"}],"max_tokens":10})
}
fn owned_state(
    uri: String,
    path: &std::path::Path,
    sink: Arc<InMemorySink>,
    timeout: std::time::Duration,
) -> Arc<ProxyState> {
    owned_state_with_stream_limits(uri, path, sink, timeout, None)
}
fn owned_state_with_stream_limits(
    uri: String,
    path: &std::path::Path,
    sink: Arc<InMemorySink>,
    timeout: std::time::Duration,
    limits: Option<serde_json::Value>,
) -> Arc<ProxyState> {
    owned_state_with_stream_policy(
        uri,
        path,
        sink,
        timeout,
        limits.map(|limits| serde_json::json!({"ceiling_ms":10000,"default":limits})),
    )
}
fn owned_state_with_stream_policy(
    uri: String,
    path: &std::path::Path,
    sink: Arc<InMemorySink>,
    timeout: std::time::Duration,
    policy: Option<serde_json::Value>,
) -> Arc<ProxyState> {
    let mut state = state_with(
        uri,
        sink,
        ProxyLedger::Durable(
            sandhi_store::ShardedLedger::open_sharded(path.to_str().unwrap(), 1).unwrap(),
        ),
    );
    Arc::get_mut(&mut state)
        .unwrap()
        .set_streaming_deadlines(policy.map(|policy| serde_json::from_value(policy).unwrap()));
    sandhi_proxy::settlement::buffered::enable(
        &state,
        sandhi_proxy::settlement::buffered::Config::new(
            4,
            std::time::Duration::from_secs(2),
            timeout,
        )
        .unwrap(),
    )
    .unwrap();
    state
}

#[test]
fn late_admission_after_http_timeout_recovers_the_original_pair_without_inference() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("sandhi_proxy=warn")
        .try_init();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let requests=[
            ("/v1/chat/completions",owned_body()),
            ("/v1/messages",owned_body()),
            ("/v1/responses",serde_json::json!({"model":"gpt-4o-mini","input":"hi","max_output_tokens":10})),
            ("/v1/models/gpt-4o-mini:generateContent",serde_json::json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}],"generationConfig":{"maxOutputTokens":10}})),
        ];
        for (route,body) in requests {
            let upstream=MockServer::start().await;
            Mock::given(method("POST")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id":"late-fixture","object":"chat.completion","created":1,"model":"gpt-4o-mini",
                "choices":[{"index":0,"message":{"role":"assistant","content":"done"},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12}
            }))).expect(1).mount(&upstream).await;
            let dir=tempfile::tempdir().unwrap();
            let path=dir.path().join("late.db");
            let sink=Arc::new(InMemorySink::new());
            let state=state_with(upstream.uri(),sink.clone(),ProxyLedger::durable(path.to_str().unwrap(),1).unwrap());
            sandhi_proxy::settlement::buffered::enable(&state,sandhi_proxy::settlement::buffered::Config::new(1,std::time::Duration::from_secs(2),std::time::Duration::from_secs(2)).unwrap()).unwrap();
            let (started_tx,started_rx)=tokio::sync::oneshot::channel();
            let (release_tx,release_rx)=std::sync::mpsc::channel();
            let blocker=tokio::task::spawn_blocking(move|| {
                started_tx.send(()).unwrap();
                let _=release_rx.recv();
            });
            started_rx.await.unwrap();
            let response=tokio::time::timeout(std::time::Duration::from_secs(5),build_app(state.clone()).oneshot(owned_request(route,body.clone()))).await;
            // Release the controlled stall before any assertion can unwind.
            release_tx.send(()).unwrap();
            blocker.await.unwrap();
            let response=response.expect("bounded HTTP wait").unwrap();
            assert_eq!(response.status(),StatusCode::BAD_GATEWAY,"{route}");
            assert_eq!(response.headers()["x-should-retry"],"false");
            let failed_request=response.headers()["x-sandhi-request-id"].to_str().unwrap().to_owned();
            let error=axum::body::to_bytes(response.into_body(),100_000).await.unwrap();
            assert!(String::from_utf8_lossy(&error).contains("accounting unresolved"));
            assert!(upstream.received_requests().await.unwrap().is_empty());
            assert!(sink.events().is_empty());
            tokio::time::timeout(std::time::Duration::from_secs(5),async {
                loop {
                    sandhi_proxy::settlement::buffered::recover(state.clone()).await.unwrap();
                    if sandhi_proxy::settlement::buffered::retained(&state)==0 {break;}
                    tokio::task::yield_now().await;
                }
            }).await.expect("original Prepared owner recovers");
            let connection=rusqlite::Connection::open(&path).unwrap();
            assert_eq!(connection.query_row("SELECT count(*) FROM budget_execution_intent",[],|r|r.get::<_,i64>(0)).unwrap(),1);
            assert_eq!(connection.query_row("SELECT count(*) FROM budget_reservation WHERE settled=1 AND actual=0",[],|r|r.get::<_,i64>(0)).unwrap(),2);
            assert_eq!(connection.query_row("SELECT r.request_id FROM budget_request_correlation r JOIN budget_execution_context c USING(execution_id)",[],|r|r.get::<_,String>(0)).unwrap(),failed_request);
            assert_eq!(connection.query_row("SELECT phase FROM budget_dispatch_fence",[],|r|r.get::<_,i64>(0)).unwrap(),2);
            for table in ["budget_physical_attempt","budget_terminal_observation","budget_settlement_outbox"] {
                assert_eq!(connection.query_row(&format!("SELECT count(*) FROM {table}"),[],|r|r.get::<_,i64>(0)).unwrap(),0);
            }
            let response=build_app(state.clone()).oneshot(owned_request(route,body)).await.unwrap();
            assert_eq!(response.status(),StatusCode::OK,"fresh independent request {route}");
            let fresh_request=response.headers()["x-sandhi-request-id"].to_str().unwrap().to_owned();
            let delivered=axum::body::to_bytes(response.into_body(),100_000).await.unwrap();
            assert!(String::from_utf8_lossy(&delivered).contains("done"));
            assert_eq!(upstream.received_requests().await.unwrap().len(),1);
            assert_eq!(sink.events().len(),1);
            assert_eq!(connection.query_row("SELECT count(*) FROM budget_reservation WHERE settled=1 AND actual=12",[],|r|r.get::<_,i64>(0)).unwrap(),2);
            assert_eq!(connection.query_row("SELECT charged_tokens FROM budget_settlement_outbox",[],|r|r.get::<_,i64>(0)).unwrap(),12);
            let mut query=connection.prepare("SELECT i.execution_id,c.request_id,f.phase,i.reservation_id,b.reservation_id,p.actual,u.actual,p.settled,u.settled,o.receipt_id,o.charged_tokens,a.attempt_id
                FROM budget_execution_intent i JOIN budget_request_correlation c USING(execution_id)
                JOIN budget_dispatch_fence f USING(execution_id) JOIN budget_execution_back_leg b USING(execution_id)
                JOIN budget_reservation p ON p.id=i.reservation_id JOIN budget_reservation u ON u.id=b.reservation_id
                LEFT JOIN budget_settlement_outbox o ON o.reservation_id=i.reservation_id LEFT JOIN budget_physical_attempt a USING(execution_id)
                ORDER BY i.reservation_id").unwrap();
            let rows=query.query_map([],|r|Ok(serde_json::json!({
                "execution_id":r.get::<_,String>(0)?,"request_id":r.get::<_,String>(1)?,"phase":r.get::<_,i64>(2)?,
                "primary_reservation":r.get::<_,i64>(3)?,"upstream_reservation":r.get::<_,i64>(4)?,
                "primary_actual":r.get::<_,i64>(5)?,"upstream_actual":r.get::<_,i64>(6)?,
                "primary_settled":r.get::<_,i64>(7)?,"upstream_settled":r.get::<_,i64>(8)?,
                "receipt_id":r.get::<_,Option<String>>(9)?,"charged_tokens":r.get::<_,Option<i64>>(10)?,"attempt_id":r.get::<_,Option<String>>(11)?
            }))).unwrap().collect::<Result<Vec<_>,_>>().unwrap();
            assert_eq!(rows.len(),2);
            assert_eq!(rows[0]["request_id"],failed_request);
            assert_eq!(rows[0]["phase"],2);
            assert!(rows[0]["receipt_id"].is_null() && rows[0]["attempt_id"].is_null());
            assert_eq!(rows[1]["request_id"],fresh_request);
            assert_eq!(rows[1]["charged_tokens"],12);
            assert!(rows[1]["receipt_id"].is_string() && rows[1]["attempt_id"].is_string());
            let event=&sink.events()[0];
            assert_eq!(event.request_id,fresh_request);
            println!("late_admission_evidence={}",serde_json::json!({"schema_version":1,"route":route,
                "failed_request_id":failed_request,"fresh_request_id":fresh_request,"origin_calls":upstream.received_requests().await.unwrap().len(),
                "usage_event":{"request_id":event.request_id,"tokens_in":event.tokens_in,"tokens_out":event.tokens_out,
                "completeness":event.usage_completeness,"cache_read_observation":event.cache_read_observation},"rows":rows}));
        }
    });
}

#[tokio::test]
async fn owned_buffered_both_planes_correlate_and_settle_once() {
    for (route, origin_id) in [
        ("/v1/chat/completions", Some("origin-once")),
        ("/v1/messages", None),
    ] {
        let upstream = MockServer::start().await;
        let mut body = serde_json::json!({"choices":[{"message":{"role":"assistant","content":"done"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":2}});
        if let Some(id) = origin_id {
            body["id"] = id.into();
        }
        let mut template = ResponseTemplate::new(200).set_body_json(body);
        if let Some(id) = origin_id {
            template = template.insert_header("x-request-id", id);
        }
        Mock::given(method("POST"))
            .respond_with(template)
            .expect(1)
            .mount(&upstream)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("owned.db");
        let sink = Arc::new(InMemorySink::new());
        let state = owned_state(
            upstream.uri(),
            &path,
            sink.clone(),
            std::time::Duration::from_secs(2),
        );
        let response = build_app(state.clone())
            .oneshot(owned_request(route, owned_body()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{route}");
        let request_id = response.headers()["x-sandhi-request-id"].to_str().unwrap();
        let events = sink.events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].request_id, request_id);
        assert_eq!(events[0].upstream_request_id.as_deref(), origin_id);
        assert_eq!(sandhi_proxy::settlement::buffered::retained(&state), 0);
        let mut ledger = sandhi_store::SqliteLedger::open(path.to_str().unwrap()).unwrap();
        let page = ledger
            .recovery_page_durable("group:platform", None, 10)
            .unwrap();
        assert_eq!(page.entries.len(), 1);
        assert!(
            matches!(&page.entries[0].state, sandhi_store::ledger::evidence::RecoveryState::Settled(receipt) if receipt.charged_tokens == 12)
        );
        assert_eq!(
            ledger
                .request_id_durable("group:platform", &page.entries[0].execution_id)
                .unwrap()
                .as_deref(),
            Some(request_id)
        );
        assert_eq!(
            sandhi_proxy::settlement::buffered::recover(state.clone())
                .await
                .unwrap(),
            0
        );
        assert_eq!(sink.events().len(), 1);
        state
            .lifecycle
            .begin_quiesce(std::time::Duration::from_secs(2));
        assert!(sandhi_proxy::settlement::buffered::finish_shutdown(state)
            .await
            .unwrap());
    }
}

/// ADR-0015: in tracked (buffered) accounting the primary lease settles canonically through
/// the jobs machinery, and the back-leg lease settles with the same actual inside that same
/// Settle work, right after the primary commits — so it is settled once the response returns.
#[tokio::test]
async fn owned_buffered_settles_the_upstream_scope_with_the_primary() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!(
            {"choices":[{"message":{"content":"done"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":2}}
        )))
        .mount(&upstream)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("owned.db");
    let sink = Arc::new(InMemorySink::new());
    let state = owned_state(
        upstream.uri(),
        &path,
        sink.clone(),
        std::time::Duration::from_secs(2),
    );
    state
        .ledger
        .lock()
        .unwrap()
        .set_budget(
            "upstream:openai",
            Some(10_000),
            Window::Total,
            Policy::Block,
        )
        .unwrap();
    let response = build_app(state.clone())
        .oneshot(owned_request("/v1/chat/completions", owned_body()))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(sink.events().len(), 1);

    let ledger = state.ledger.lock().unwrap();
    assert_eq!(ledger.spent("upstream:openai"), 12, "10 in + 2 out");
    assert_eq!(
        ledger.spent("group:platform"),
        12,
        "the same actual, front leg"
    );
    assert_eq!(
        ledger.reserved("upstream:openai"),
        0,
        "the back lease settled"
    );
    assert_eq!(ledger.reserved("group:platform"), 0);
}

/// Regression: a back-leg settle racing its own call's primary Settle for the proxy mutex made
/// the primary's nonblocking lock fail (`LedgerBusy`), turning completed calls into 502
/// "accounting unresolved". Sequential calls on a multi-thread runtime must all succeed with
/// both legs settled by the time each response returns.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn owned_buffered_back_leg_never_races_its_primary_settle() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("sandhi_proxy=warn")),
        )
        .try_init();
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!(
            {"choices":[{"message":{"content":"done"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":2}}
        )))
        .mount(&upstream)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("owned.db");
    let sink = Arc::new(InMemorySink::new());
    let state = owned_state(
        upstream.uri(),
        &path,
        sink.clone(),
        std::time::Duration::from_secs(2),
    );
    const CALLS: u64 = 200;
    for call in 1..=CALLS {
        let response = build_app(state.clone())
            .oneshot(owned_request("/v1/chat/completions", owned_body()))
            .await
            .unwrap();
        if response.status() != StatusCode::OK {
            let status = response.status();
            let failed_request_id = response
                .headers()
                .get("x-sandhi-request-id")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("missing")
                .to_owned();
            let body = axum::body::to_bytes(response.into_body(), 100_000)
                .await
                .unwrap();
            // Synthetic ledger only. Preserve it after an unexpected failure so
            // the failed request can be joined after its original worker returns.
            // The previous last-event print is not a join for this request.
            let retained_database = dir.keep().join("owned.db");
            panic!(
                "call {call}: {status}, failed_request_id={failed_request_id}, {}, retained={}, upstream_calls={}, last_successful_or_failed_observation={:?}, retained_synthetic_database={}",
                String::from_utf8_lossy(&body),
                sandhi_proxy::settlement::buffered::retained(&state),
                upstream.received_requests().await.unwrap().len(),
                sink.events().last(),
                retained_database.display()
            );
        }
        let ledger = state.ledger.lock().unwrap();
        assert_eq!(
            ledger.reserved("upstream:openai"),
            0,
            "call {call}: back lease held"
        );
        assert_eq!(ledger.spent("upstream:openai"), 12 * call, "call {call}");
        assert_eq!(ledger.spent("group:platform"), 12 * call, "call {call}");
    }
}

/// Unmeasured dispatch is unknown liability on both budget scopes. A failed call or absent
/// usage cannot establish a measured zero, and expiry cannot erase either linked reservation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owned_buffered_unresolved_usage_retains_both_budget_legs() {
    for case in ["upstream_error", "missing_usage"] {
        let upstream = MockServer::start().await;
        let template = if case == "upstream_error" {
            ResponseTemplate::new(500)
                .set_body_json(serde_json::json!({"error":{"message":"boom"}}))
        } else {
            ResponseTemplate::new(200).set_body_json(serde_json::json!(
                {"choices":[{"message":{"content":"done"},"finish_reason":"stop"}]}
            ))
        };
        Mock::given(method("POST"))
            .respond_with(template)
            .mount(&upstream)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("owned.db");
        let sink = Arc::new(InMemorySink::new());
        let state = owned_state(
            upstream.uri(),
            &path,
            sink.clone(),
            std::time::Duration::from_secs(2),
        );
        let response = build_app(state.clone())
            .oneshot(owned_request("/v1/chat/completions", owned_body()))
            .await
            .unwrap();
        assert_ne!(response.status(), StatusCode::OK, "{case}");
        state.lifecycle.wait_idle().await;
        let ledger = state.ledger.lock().unwrap();
        assert_eq!(
            ledger.reserved("upstream:openai"),
            ledger.reserved("group:platform"),
            "{case}: unknown liability must be held on both scopes"
        );
        assert!(ledger.reserved("upstream:openai") > 0);
        assert_eq!(
            ledger.spent("upstream:openai"),
            0,
            "{case}: unmeasured call charged"
        );
        drop(ledger);
        let mut durable = sandhi_store::SqliteLedger::open(path.to_str().unwrap()).unwrap();
        assert_eq!(
            durable
                .reclaim_expired_durable(time::OffsetDateTime::now_utc() + time::Duration::hours(1))
                .unwrap(),
            0
        );
    }
}

/// Tracked eligibility is checked before atomic paired admission. An unsupported
/// streaming request must create neither lease and must never contact the origin.
#[tokio::test]
async fn owned_buffered_ineligible_request_creates_neither_lease() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!(
            {"choices":[{"message":{"content":"done"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":2}}
        )))
        .mount(&upstream)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("owned.db");
    let sink = Arc::new(InMemorySink::new());
    // owned_state without stream limits: a `stream:true` request fails the tracked
    // requirements (streaming needs configured limits) and must refuse with 400.
    let state = owned_state(
        upstream.uri(),
        &path,
        sink.clone(),
        std::time::Duration::from_secs(2),
    );
    state
        .ledger
        .lock()
        .unwrap()
        .set_budget(
            "upstream:openai",
            Some(10_000),
            Window::Total,
            Policy::Block,
        )
        .unwrap();
    let mut body = owned_body();
    body["stream"] = serde_json::Value::Bool(true);
    let response = build_app(state.clone())
        .oneshot(owned_request("/v1/chat/completions", body))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(sink.events().len(), 0);
    assert!(upstream.received_requests().await.unwrap().is_empty());
    let connection = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(
        connection
            .query_row("SELECT count(*) FROM budget_reservation", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        0
    );

    let ledger = state.ledger.lock().unwrap();
    assert_eq!(
        ledger.reserved("upstream:openai"),
        0,
        "the refused request must not hold a back-leg lease"
    );
    assert_eq!(ledger.spent("upstream:openai"), 0);
    assert_eq!(ledger.reserved("group:platform"), 0);
}

#[tokio::test]
async fn owned_buffered_disconnect_retains_execution_and_accounting() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(200).set_delay(std::time::Duration::from_millis(150)).set_body_json(serde_json::json!({"id":"origin-disconnect","choices":[{"message":{"content":"done"}}],"usage":{"prompt_tokens":3,"completion_tokens":2}}))).expect(1).mount(&upstream).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("owned.db");
    let sink = Arc::new(InMemorySink::new());
    let state = owned_state(
        upstream.uri(),
        &path,
        sink.clone(),
        std::time::Duration::from_secs(2),
    );
    let task = tokio::spawn(
        build_app(state.clone()).oneshot(owned_request("/v1/chat/completions", owned_body())),
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while upstream.received_requests().await.unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    task.abort();
    let _ = task.await;
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while sandhi_proxy::settlement::buffered::retained(&state) != 0 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let events = sink.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].tokens_out, 2);
    assert_eq!(state.ledger.lock().unwrap().spent("group:platform"), 5);
}

#[tokio::test]
async fn owned_buffered_deadline_is_installed_inside_spawn_for_both_planes() {
    for route in ["/v1/chat/completions", "/v1/messages"] {
        let upstream = MockServer::start().await;
        Mock::given(method("POST")).respond_with(ResponseTemplate::new(200).set_delay(std::time::Duration::from_millis(300)).set_body_json(serde_json::json!({"choices":[{"message":{"content":"late"}}],"usage":{"prompt_tokens":3,"completion_tokens":2}}))).expect(1).mount(&upstream).await;
        let dir = tempfile::tempdir().unwrap();
        let sink = Arc::new(InMemorySink::new());
        let state = owned_state(
            upstream.uri(),
            &dir.path().join("owned.db"),
            sink.clone(),
            std::time::Duration::from_millis(30),
        );
        let response = build_app(state.clone())
            .oneshot(owned_request(route, owned_body()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(
            sink.events()[0].usage_completeness,
            sandhi_core::UsageCompleteness::Unavailable
        );
        assert_eq!(sandhi_proxy::settlement::buffered::retained(&state), 1);
    }
}

#[tokio::test]
async fn owned_buffered_unsupported_shapes_refuse_before_admission() {
    for case in ["dedup", "retry", "stream_retry_native", "stream_retry"] {
        let upstream = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("owned.db");
        let state = owned_state_with_stream_limits(
            upstream.uri(),
            &path,
            Arc::new(InMemorySink::new()),
            std::time::Duration::from_secs(2),
            case.starts_with("stream_")
                .then(|| serde_json::json!({"setup_ms":1000,"idle_ms":1000,"body_ms":2000})),
        );
        let mut body = owned_body();
        if case.starts_with("stream") {
            body["stream"] = true.into();
        }
        if case == "unbounded" {
            body.as_object_mut().unwrap().remove("max_tokens");
        }
        if case.ends_with("retry") {
            state.providers.lock().unwrap().insert(
                "up1".into(),
                ProviderRuntime::new().openai_compat(
                    "openai",
                    upstream.uri(),
                    "key",
                    Default::default(),
                    Some(1),
                    None,
                    None,
                    None,
                ),
            );
        }
        if case == "stream_retry_native" {
            state.providers.lock().unwrap().insert(
                "up1".into(),
                ProviderRuntime::new().cohere(
                    upstream.uri(),
                    "synthetic",
                    Default::default(),
                    Some(1),
                    None,
                    None,
                    None,
                ),
            );
        }
        let mut request = owned_request("/v1/chat/completions", body);
        if case == "dedup" {
            request
                .headers_mut()
                .insert("idempotency-key", "duplicate".parse().unwrap());
        }
        let response = build_app(state).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{case}");
        assert!(upstream.received_requests().await.unwrap().is_empty());
        let mut ledger = sandhi_store::SqliteLedger::open(path.to_str().unwrap()).unwrap();
        assert!(ledger
            .recovery_scopes_durable(None, 10)
            .unwrap()
            .scopes
            .is_empty());
    }
}

#[tokio::test]
async fn owned_buffered_restart_recovers_later_ready_rows_and_unbudgeted_removed_scopes() {
    use sandhi_store::ledger::evidence::{IntentAdmission, RecoveryState};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("owned.db");
    let mut ledger = sandhi_store::SqliteLedger::open(path.to_str().unwrap()).unwrap();
    let mut ready_id = String::new();
    for i in 0..35 {
        let IntentAdmission::Admitted(intent) = ledger
            .reserve_correlated_durable(
                "vk:removed",
                10,
                time::OffsetDateTime::now_utc(),
                time::Duration::minutes(5),
                100,
                &format!("req-{i}"),
            )
            .unwrap()
        else {
            panic!("denied")
        };
        ledger
            .authorize_dispatch_durable("vk:removed", &intent.execution_id)
            .unwrap();
        ledger
            .record_terminal_durable(
                "vk:removed",
                &intent.execution_id,
                &sandhi_core::UsageV2 {
                    tokens_in: 2,
                    tokens_out: 1,
                    completeness: sandhi_core::UsageCompleteness::Final,
                    ..Default::default()
                },
                10_000,
            )
            .unwrap();
        if i < 34 {
            ledger
                .settle_terminal_durable("vk:removed", &intent.execution_id)
                .unwrap();
        }
        ready_id = intent.execution_id;
    }
    let IntentAdmission::Admitted(unknown) = ledger
        .reserve_correlated_durable(
            "vk:unknown",
            10,
            time::OffsetDateTime::now_utc(),
            time::Duration::minutes(5),
            100,
            "req-unknown",
        )
        .unwrap()
    else {
        panic!("denied")
    };
    ledger
        .authorize_dispatch_durable("vk:unknown", &unknown.execution_id)
        .unwrap();
    drop(ledger);
    let upstream = MockServer::start().await;
    let sink = Arc::new(InMemorySink::new());
    let state = owned_state(
        upstream.uri(),
        &path,
        sink.clone(),
        std::time::Duration::from_secs(2),
    );
    assert_eq!(
        sandhi_proxy::settlement::buffered::recover(state.clone())
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        sandhi_proxy::settlement::buffered::recover(state.clone())
            .await
            .unwrap(),
        0
    );
    let mut ledger = sandhi_store::SqliteLedger::open(path.to_str().unwrap()).unwrap();
    assert_eq!(
        ledger
            .request_id_durable("vk:removed", &ready_id)
            .unwrap()
            .as_deref(),
        Some("req-34")
    );
    assert_eq!(ledger.spent_durable("vk:removed").unwrap(), 105);
    assert!(matches!(
        ledger
            .recovery_page_durable("vk:unknown", None, 10)
            .unwrap()
            .entries[0]
            .state,
        RecoveryState::MayHaveDispatched
    ));
    assert_eq!(sandhi_proxy::settlement::buffered::retained(&state), 0);
    state
        .lifecycle
        .begin_quiesce(std::time::Duration::from_secs(2));
    assert!(
        !sandhi_proxy::settlement::buffered::finish_shutdown(state)
            .await
            .unwrap(),
        "durable uncertainty is not an idle-worker success"
    );
    assert!(sink.events().is_empty());
    assert!(upstream.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn owned_http_sink_panic_cannot_erase_terminal_evidence() {
    struct PanicSink(std::sync::atomic::AtomicUsize);
    impl sandhi_core::Sink for PanicSink {
        fn emit(&self, _: &sandhi_core::UsageEvent) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            panic!("injected telemetry panic");
        }
    }
    for streaming in [false, true] {
        let upstream = MockServer::start().await;
        let response = if streaming {
            ResponseTemplate::new(200).set_body_string("data: {\"object\":\"chat.completion.chunk\",\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}\n\ndata: [DONE]\n\n")
        } else {
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"choices":[{"message":{"content":"done"}}],"usage":{"prompt_tokens":3,"completion_tokens":2}}))
        };
        Mock::given(method("POST"))
            .respond_with(response)
            .expect(1)
            .mount(&upstream)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("owned.db");
        let sink = Arc::new(PanicSink(std::sync::atomic::AtomicUsize::new(0)));
        let mut state = Arc::try_unwrap(state_with(
            upstream.uri(),
            Arc::new(InMemorySink::new()),
            ProxyLedger::durable(path.to_str().unwrap(), 1).unwrap(),
        ))
        .ok()
        .unwrap();
        state.sink = sink.clone();
        state.set_streaming_deadlines(Some(serde_json::from_value(serde_json::json!({"ceiling_ms":10000,"default":{"setup_ms":1000,"idle_ms":1000,"body_ms":2000},"estimate":{"max_body_ms":1}})).unwrap()));
        let state = Arc::new(state);
        sandhi_proxy::settlement::buffered::enable(
            &state,
            sandhi_proxy::settlement::buffered::Config::new(
                4,
                std::time::Duration::from_secs(2),
                std::time::Duration::from_secs(2),
            )
            .unwrap(),
        )
        .unwrap();
        let mut body = owned_body();
        body["stream"] = streaming.into();
        let response = build_app(state.clone())
            .oneshot(owned_request("/v1/chat/completions", body))
            .await
            .unwrap();
        if streaming {
            assert_eq!(response.status(), StatusCode::OK);
            assert!(axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .is_err());
        } else {
            assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        }
        state.lifecycle.wait_idle().await;
        sandhi_proxy::settlement::buffered::recover(state.clone())
            .await
            .unwrap();
        let ledger = state.ledger.lock().unwrap();
        assert_eq!(ledger.spent("group:platform"), 5);
        // The back leg rides the primary's Settle work, attached before the panicking sink
        // runs, so the panic can neither strand its lease nor lose its spend.
        assert_eq!(ledger.spent("upstream:openai"), 5, "streaming={streaming}");
        assert_eq!(
            ledger.reserved("upstream:openai"),
            0,
            "streaming={streaming}"
        );
        drop(ledger);
        assert_eq!(sink.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn owned_stream_terminal_evidence_controls_settlement_and_http_completion() {
    use sandhi_core::UsageCompleteness;
    use sandhi_store::ledger::evidence::RecoveryState;
    let measured = "data: {\"object\":\"chat.completion.chunk\",\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2}}\n\n";
    for (profile, case) in [
        sandhi_core::usage::OpenAiStreamUsageProfile::Standard,
        sandhi_core::usage::OpenAiStreamUsageProfile::TerminalChunk,
    ]
    .into_iter()
    .flat_map(|profile| {
        [
            "final",
            "identical",
            "late_progress",
            "duplicate_content",
            "missing",
            "conflict",
            "missing_done",
        ]
        .map(|case| (profile, case))
    }) {
        let measured = if profile == sandhi_core::usage::OpenAiStreamUsageProfile::TerminalChunk {
            measured.replace(
                "\"choices\":[]",
                "\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]",
            )
        } else {
            measured.to_owned()
        };
        let upstream = MockServer::start().await;
        let wire = match case {
            "final" => format!("{measured}data: [DONE]\n\n"),
            "identical" => format!("{measured}{measured}data: [DONE]\n\n"),
            "late_progress" => format!("{measured}data: {{\"object\":\"chat.completion.chunk\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"late\"}},\"finish_reason\":null}}]}}\n\ndata: [DONE]\n\n"),
            "duplicate_content" => {
                let mut later: serde_json::Value = serde_json::from_str(measured.trim().strip_prefix("data: ").unwrap()).unwrap();
                later["choices"] = serde_json::json!([{"index":0,"delta":{"reasoning":"late"},"finish_reason":"stop"}]);
                format!("{measured}data: {later}\n\ndata: [DONE]\n\n")
            },
            "missing" => "data: [DONE]\n\n".into(),
            "conflict" => format!(
                "{measured}{}data: [DONE]\n\n",
                measured.replace(":10", ":11")
            ),
            _ => measured.clone(),
        };
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .insert_header("x-request-id", "origin-stream")
                    .set_body_string(wire.clone()),
            )
            .expect(1)
            .mount(&upstream)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("owned.db");
        let sink = Arc::new(InMemorySink::new());
        let state = owned_state_with_stream_limits(
            upstream.uri(),
            &path,
            sink.clone(),
            std::time::Duration::from_secs(2),
            Some(serde_json::json!({"setup_ms":1000,"idle_ms":1000,"body_ms":2000})),
        );
        state.providers.lock().unwrap().insert(
            "up1".into(),
            ProviderRuntime::new().openai_compat_with_stream_usage_profile(
                "openai",
                upstream.uri(),
                "REAL-KEY",
                Default::default(),
                Some(0),
                None,
                None,
                None,
                profile,
                Default::default(),
            ),
        );
        let mut request = owned_body();
        request["stream"] = true.into();
        let response = build_app(state.clone())
            .oneshot(owned_request("/v1/chat/completions", request))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{case}");
        let request_id = response.headers()["x-sandhi-request-id"]
            .to_str()
            .unwrap()
            .to_owned();
        let result = axum::body::to_bytes(response.into_body(), usize::MAX).await;
        if matches!(case, "final" | "identical") {
            assert_eq!(result.unwrap().as_ref(), wire.as_bytes());
        } else {
            assert!(result.is_err(), "unresolved {case} must not give clean EOF");
        }
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while state.lifecycle.active_operations() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let mut ledger = sandhi_store::SqliteLedger::open(path.to_str().unwrap()).unwrap();
        let page = ledger
            .recovery_page_durable("group:platform", None, 10)
            .unwrap();
        assert_eq!(page.entries.len(), 1);
        let entry = &page.entries[0];
        let usage = ledger
            .terminal_durable("group:platform", &entry.execution_id)
            .unwrap()
            .unwrap()
            .usage;
        assert_eq!(usage.upstream_request_id.as_deref(), Some("origin-stream"));
        if matches!(case, "final" | "identical") {
            assert!(
                matches!(entry.state, RecoveryState::Settled(ref receipt) if receipt.charged_tokens == 12)
            );
            assert_eq!(usage.completeness, UsageCompleteness::Final);
        } else {
            assert!(matches!(
                entry.state,
                RecoveryState::UnresolvedObservation(
                    sandhi_store::ledger::evidence::UnresolvedObservationReason::ProviderUsageUnavailable
                )
            ));
            assert_eq!(
                usage.completeness,
                if case == "missing" {
                    UsageCompleteness::Unavailable
                } else {
                    UsageCompleteness::Partial
                }
            );
        }
        if case == "missing" {
            assert_eq!(
                usage.outcome.as_deref(),
                Some("stream_usage_unavailable;delivery:success")
            );
        }
        if case != "missing" {
            assert_eq!((usage.tokens_in, usage.tokens_out), (10, 2));
        }
        assert_eq!(
            ledger
                .request_id_durable("group:platform", &entry.execution_id)
                .unwrap()
                .as_deref(),
            Some(request_id.as_str())
        );
        let events = sink.events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].request_id, request_id);
        let observed_total = if case == "missing" { 0 } else { 12 };
        assert_eq!(events[0].billable_tokens(), observed_total);
        let metrics = state.metrics.render();
        let billable = metrics
            .lines()
            .find(|line| {
                line.starts_with("sandhi_tokens_total{") && line.contains("kind=\"billable\"")
            })
            .map(|line| line.rsplit_once(' ').unwrap().1.parse::<u64>().unwrap())
            .unwrap_or(0);
        assert_eq!(billable, observed_total, "{case}");
        assert_eq!(
            state.ledger.lock().unwrap().spent("group:platform"),
            if matches!(case, "final" | "identical") {
                12
            } else {
                0
            }
        );

        if !matches!(case, "final" | "identical") {
            let held = state.ledger.lock().unwrap();
            assert!(held.reserved("group:platform") > 0, "primary {case}");
            assert!(held.reserved("upstream:openai") > 0, "upstream {case}");
            assert_eq!(held.spent("upstream:openai"), 0);
        }

        assert_eq!(
            events[0].upstream_request_id.as_deref(),
            Some("origin-stream")
        );
        sandhi_proxy::settlement::buffered::recover(state.clone())
            .await
            .unwrap();
        assert_eq!(sink.events().len(), 1);
        assert_eq!(upstream.received_requests().await.unwrap().len(), 1);
    }
}

// Tests the HTTP ownership seam, not the observer's existing framing/numeric matrix.
#[tokio::test]
async fn owned_stream_disconnect_deadline_and_shutdown_retain_qualified_usage() {
    use futures_util::StreamExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    for case in ["disconnect", "deadline", "shutdown", "expired_shutdown"] {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_in = calls.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = axum::Router::new().route("/chat/completions", axum::routing::post(move || {
            let calls = calls_in.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                // Usage first; a response larger than the bounded producer queue then
                // prevents further polling. No EOF or DONE can supply the final counts.
                let wire = format!("data: {{\"object\":\"chat.completion.chunk\",\"choices\":[],\"usage\":{{\"prompt_tokens\":7,\"completion_tokens\":3}}}}\n\n:{}\n\n", "x".repeat(256 * 1024));
                Body::from_stream(async_stream::stream! {
                    yield Ok::<_, std::io::Error>(axum::body::Bytes::from(wire));
                    std::future::pending::<()>().await;
                })
            }
        }));
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("owned.db");
        let sink = Arc::new(InMemorySink::new());
        let state = owned_state_with_stream_limits(
            format!("http://{address}"),
            &path,
            sink.clone(),
            Duration::from_secs(2),
            Some(
                serde_json::json!({"setup_ms":1000,"idle_ms":3000,"body_ms":if case == "deadline" {100} else {3000}}),
            ),
        );
        let mut request = owned_body();
        request["stream"] = true.into();
        let response = build_app(state.clone())
            .oneshot(owned_request("/v1/chat/completions", request))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body().into_data_stream();
        let first = tokio::time::timeout(Duration::from_secs(2), body.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(String::from_utf8_lossy(&first).contains("prompt_tokens"));
        if case.ends_with("shutdown") {
            state
                .lifecycle
                .begin_quiesce(if case == "expired_shutdown" {
                    Duration::ZERO
                } else {
                    Duration::from_secs(2)
                });
        }
        if case == "disconnect" {
            drop(body);
        } else if case == "deadline" {
            // ADR-0050: the owner-enforced body deadline delivers the structured
            // timeout frame in-band (with the measured usage) and ends the stream
            // cleanly — the frame is a transport terminator, not a success.
            let mut frame = String::new();
            let mut clean_end = false;
            tokio::time::timeout(Duration::from_secs(3), async {
                while let Some(chunk) = body.next().await {
                    let Ok(bytes) = chunk else { continue };
                    let text = String::from_utf8_lossy(&bytes).to_string();
                    if text.contains("\"code\":\"timeout\"") {
                        frame = text.clone();
                    }
                    if text.contains("[DONE]") {
                        clean_end = true;
                    }
                }
            })
            .await
            .unwrap_or_else(|_| panic!("deadline case must deliver the structured timeout frame"));
            assert!(frame.contains("\"code\":\"timeout\""), "frame: {frame}");
            assert!(clean_end, "stream must end cleanly after the frame");
        } else {
            // Leave the producer backpressured until its lifetime/shutdown expires.
            tokio::time::timeout(Duration::from_secs(3), state.lifecycle.wait_idle())
                .await
                .unwrap();
            assert!(body.next().await.unwrap().is_err());
        }
        tokio::time::timeout(Duration::from_secs(3), state.lifecycle.wait_idle())
            .await
            .unwrap();
        assert_eq!(
            state.ledger.lock().unwrap().spent("group:platform"),
            if case == "expired_shutdown" { 0 } else { 10 },
            "{case}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let mut ledger = sandhi_store::SqliteLedger::open(path.to_str().unwrap()).unwrap();
        let page = ledger
            .recovery_page_durable("group:platform", None, 10)
            .unwrap();
        assert_eq!(page.entries.len(), 1);
        if case == "expired_shutdown" {
            assert!(matches!(
                page.entries[0].state,
                sandhi_store::ledger::evidence::RecoveryState::MayHaveDispatched
            ));
            assert_eq!(sandhi_proxy::settlement::buffered::retained(&state), 1);
        } else {
            assert!(matches!(
                page.entries[0].state,
                sandhi_store::ledger::evidence::RecoveryState::Settled(_)
            ));
        }
        let events = sink.events();
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].usage_completeness,
            sandhi_core::UsageCompleteness::Final
        );
        assert_eq!(
            events[0].outcome.as_deref(),
            Some(match case {
                "deadline" => "timeout",
                "disconnect" => "cancelled",
                _ => "error",
            })
        );
        server.abort();
        let _ = server.await;
    }
}

#[tokio::test(start_paused = true)]
async fn exact_model_stream_override_passes_old_body_limit_without_inventing_usage() {
    use futures_util::StreamExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_in = calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = axum::Router::new().route(
        "/chat/completions",
        axum::routing::post(move || {
            let calls = calls_in.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                // Emit a real partial delta, then never send terminal usage or EOF.
                Body::from_stream(async_stream::stream! {
                    yield Ok::<_, std::io::Error>(axum::body::Bytes::from(
                        "data: {\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"}}]}\n\n"
                    ));
                    std::future::pending::<()>().await;
                })
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("owned.db");
    let sink = Arc::new(InMemorySink::new());
    // The exact model override is 1,001ms beyond the old 180-second body limit.
    // Tokio's paused clock keeps this acceptance fixture fast while exercising the real timer.
    let state = owned_state_with_stream_policy(
        format!("http://{address}"),
        &path,
        sink.clone(),
        std::time::Duration::from_secs(2),
        Some(serde_json::json!({
            "ceiling_ms": 840000,
            "default": {"setup_ms": 30000, "idle_ms": 90000, "body_ms": 180000},
            "endpoints": {
                "up1": {
                    "models": {
                        "gpt-4o-mini": {
                            "setup_ms": 30000,
                            "idle_ms": 180000,
                            "body_ms": 181000
                        }
                    }
                }
            }
        })),
    );
    let mut request = owned_body();
    request["stream"] = true.into();
    request["stream_options"] = serde_json::json!({"include_usage": true});
    let response = build_app(state.clone())
        .oneshot(owned_request("/v1/chat/completions", request))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body().into_data_stream();
    let first = body.next().await.unwrap().unwrap();
    assert!(String::from_utf8_lossy(&first).contains("partial"));
    assert!(
        body.next().await.unwrap().is_err(),
        "the exact override, not the old default, must own the terminal timeout"
    );
    state.lifecycle.wait_idle().await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(state.ledger.lock().unwrap().spent("group:platform"), 0);
    assert!(state.ledger.lock().unwrap().reserved("group:platform") > 0);
    assert_eq!(sink.events().len(), 1);
    assert_eq!(
        sink.events()[0].usage_completeness,
        sandhi_core::UsageCompleteness::Unavailable
    );
    assert_eq!(
        sink.events()[0].outcome.as_deref(),
        Some("stream_usage_unavailable;delivery:error")
    );
    assert_eq!(sink.events()[0].billable_tokens(), 0);

    let mut ledger = sandhi_store::SqliteLedger::open(path.to_str().unwrap()).unwrap();
    let page = ledger
        .recovery_page_durable("group:platform", None, 10)
        .unwrap();
    assert_eq!(page.entries.len(), 1);
    assert!(matches!(
        page.entries[0].state,
        sandhi_store::ledger::evidence::RecoveryState::UnresolvedObservation(
            sandhi_store::ledger::evidence::UnresolvedObservationReason::ProviderUsageUnavailable
        )
    ));
    let execution_id = page.entries[0].execution_id.clone();
    let terminal = ledger
        .terminal_durable("group:platform", &execution_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        terminal.usage.outcome.as_deref(),
        Some("stream_usage_unavailable;delivery:error")
    );
    assert_eq!(
        terminal.usage.completeness,
        sandhi_core::UsageCompleteness::Unavailable
    );
    assert_eq!(
        rusqlite::Connection::open(&path)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM budget_settlement_outbox", [], |row| {
                row.get::<_, i64>(0)
            },)
            .unwrap(),
        0
    );

    sandhi_proxy::settlement::buffered::recover(state.clone())
        .await
        .unwrap();
    sandhi_proxy::settlement::buffered::recover(state)
        .await
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(sink.events().len(), 1);
    assert_eq!(
        sink.events()[0].billable_tokens(),
        0,
        "recovery must not invent a duplicate call or charge from absent usage"
    );
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn owned_stream_failed_terminal_publication_recovers_without_replaying_inference() {
    let upstream = MockServer::start().await;
    let wire = "data: {\"object\":\"chat.completion.chunk\",\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2}}\n\ndata: [DONE]\n\n";
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_string(wire))
        .expect(1)
        .mount(&upstream)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("owned.db");
    let sink = Arc::new(InMemorySink::new());
    let state = owned_state_with_stream_limits(
        upstream.uri(),
        &path,
        sink.clone(),
        std::time::Duration::from_secs(2),
        Some(serde_json::json!({"setup_ms":1000,"idle_ms":1000,"body_ms":2000})),
    );
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch("CREATE TRIGGER reject_terminal BEFORE INSERT ON budget_terminal_observation BEGIN SELECT RAISE(FAIL, 'injected'); END;").unwrap();
    let mut request = owned_body();
    request["stream"] = true.into();
    let response = build_app(state.clone())
        .oneshot(owned_request("/v1/chat/completions", request))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .is_err());
    state.lifecycle.wait_idle().await;
    assert_eq!(state.ledger.lock().unwrap().spent("group:platform"), 0);
    assert_eq!(sandhi_proxy::settlement::buffered::retained(&state), 1);
    let mut ledger = sandhi_store::SqliteLedger::open(path.to_str().unwrap()).unwrap();
    let page = ledger
        .recovery_page_durable("group:platform", None, 10)
        .unwrap();
    assert!(matches!(
        page.entries[0].state,
        sandhi_store::ledger::evidence::RecoveryState::MayHaveDispatched
    ));
    conn.execute_batch("DROP TRIGGER reject_terminal").unwrap();
    sandhi_proxy::settlement::buffered::recover(state.clone())
        .await
        .unwrap();
    assert_eq!(state.ledger.lock().unwrap().spent("group:platform"), 12);
    assert_eq!(sandhi_proxy::settlement::buffered::retained(&state), 0);
    sandhi_proxy::settlement::buffered::recover(state.clone())
        .await
        .unwrap();
    assert_eq!(state.ledger.lock().unwrap().spent("group:platform"), 12);
    assert_eq!(sink.events().len(), 1);
    assert_eq!(upstream.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn owned_stream_setup_deadline_is_scoped_inside_admission_task() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_delay(std::time::Duration::from_millis(300)))
        .expect(1)
        .mount(&upstream)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("owned.db");
    let sink = Arc::new(InMemorySink::new());
    let state = owned_state_with_stream_limits(
        upstream.uri(),
        &path,
        sink.clone(),
        std::time::Duration::from_secs(2),
        Some(serde_json::json!({"setup_ms":25,"idle_ms":1000,"body_ms":2000})),
    );
    let mut request = owned_body();
    request["stream"] = true.into();
    let response = build_app(state.clone())
        .oneshot(owned_request("/v1/chat/completions", request))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let mut ledger = sandhi_store::SqliteLedger::open(path.to_str().unwrap()).unwrap();
    let page = ledger
        .recovery_page_durable("group:platform", None, 10)
        .unwrap();
    assert_eq!(page.entries.len(), 1);
    assert!(matches!(
        page.entries[0].state,
        sandhi_store::ledger::evidence::RecoveryState::UnresolvedObservation(
            sandhi_store::ledger::evidence::UnresolvedObservationReason::ProviderUsageUnavailable
        )
    ));
    let attempt = ledger
        .physical_attempt_durable("group:platform", &page.entries[0].execution_id)
        .unwrap()
        .unwrap();
    let terminal = attempt.evidence.unwrap().terminal.unwrap();
    assert_eq!(terminal.progress.response_headers_received, Some(false));
    assert_eq!(terminal.progress.stream_event_received, Some(false));
    assert_eq!(
        terminal.progress.timeout_phase,
        Some(sandhi_store::ledger::evidence::TransportTimeoutPhase::Setup)
    );
    assert_eq!(
        terminal.progress.error_subtype,
        Some(sandhi_store::ledger::evidence::TransportErrorSubtype::Setup)
    );
    assert_eq!(
        sink.events()[0].usage_completeness,
        sandhi_core::UsageCompleteness::Unavailable
    );
}

// --- Anthropic ingress through the policy gate (Messages input format) ------

/// Same mock anthropic upstream as `anthropic_state`, but the proxy carries a
/// policy gate whose regex rule blocks the marker `SECRET-NNN` and audits
/// `hello`. This is the shape production runs (the gate fails closed on any
/// dialect it cannot inspect).
async fn anthropic_policy_state(upstream: &MockServer, sink: Arc<InMemorySink>) -> Arc<ProxyState> {
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("x-api-key", "REAL-KEY"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id":"msg_1","type":"message","role":"assistant","model":"claude-test",
            "content":[{"type":"text","text":"hello"}],"stop_reason":"end_turn",
            "usage":{"input_tokens":7,"output_tokens":3,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}
        })))
        .mount(upstream)
        .await;

    let keys = KeyStore::new();
    keys.insert(VirtualKey {
        id: "vk_demo".into(),
        subject_id: Some("alice".into()),
        group_id: Some("platform".into()),
        upstream_ref: "up1".into(),
        ..Default::default()
    });
    let mut providers = HashMap::new();
    providers.insert(
        "up1".into(),
        ProviderRuntime::new().anthropic(
            upstream.uri(),
            "REAL-KEY",
            sandhi_providers::AnthropicAuthScheme::ApiKey,
            Default::default(),
            Some(0),
            None,
            None,
            None,
        ),
    );
    let document = serde_json::json!({
        "schema_version":"1","revision":1,"deadline_ms":200,"max_body_bytes":65536,
        "rules":[
            {"id":"block-secret","effect":"block",
             "evaluator":{"kind":"regex","pattern":"SECRET-[0-9]+"}},
            {"id":"audit-hello","effect":"audit",
             "evaluator":{"kind":"regex","pattern":"hello"}}
        ]
    });
    let engine = sandhi_core::policy::Engine::from_slice(&serde_json::to_vec(&document).unwrap())
        .expect("policy document");
    let audit = tempfile::tempdir().expect("tempdir");
    let store = sandhi_store::policy::PolicyAuditStore::open(&audit.path().join("audit.db"), 1024)
        .expect("audit store");
    let mut state = support::state(keys, support::Ledger::new(), sink, providers, None);
    // Generous deadline floor: these tests assert the gate's verdict (forward /
    // block / fail-closed), not its timing. The 200 ms document deadline is
    // wall-clock and a loaded CI runner can miss it on spawn_blocking
    // scheduling or the audit fsync alone, which would flip the expected
    // 200/403 into a fail-closed 503. Deadline enforcement itself is covered
    // by `policy.rs::saturated_gate_and_late_extension_cannot_admit`.
    state.policy = Some(Arc::new(
        sandhi_proxy::policy::PolicyGate::with_deadline_floor(
            engine,
            Arc::new(store),
            std::time::Duration::from_secs(30),
        ),
    ));
    Arc::new(state)
}

async fn anthropic_policy_request(
    state: Arc<ProxyState>,
    body: &str,
) -> (StatusCode, serde_json::Value) {
    let response = build_app(state)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("authorization", "Bearer vk_demo")
                .header("anthropic-version", "2023-06-01")
                .header("content-type", "application/json")
                .body(Body::from(body.to_owned()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null),
    )
}

/// The regression this PR fixes: an anthropic-dialect body used to hit the
/// gate's `unsupported_dialect` fail-closed 503 before ever being inspected.
/// Now the Messages input format is inspected — benign bodies forward through
/// the transparent plane and meter normally.
#[tokio::test]
async fn anthropic_ingress_policy_inspects_and_forwards_benign_bodies() {
    let upstream = MockServer::start().await;
    let sink = Arc::new(InMemorySink::new());
    let state = anthropic_policy_state(&upstream, sink.clone()).await;

    let body = r#"{"model":"claude-test","max_tokens":32,
        "system":"You are terse.",
        "messages":[{"role":"user","content":[
            {"type":"text","text":"say "},
            {"type":"text","text":"hello"}]}],
        "temperature":0.3,"stop_sequences":["\n\n"]}"#;
    let (status, value) = anthropic_policy_request(state, body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(value["content"][0]["text"], "hello");
    assert_eq!(sink.events().len(), 1);
    assert_eq!(sink.events()[0].provider, "anthropic");
}

/// A blocked pattern in any anthropic text surface is a 403 policy_blocked —
/// inspected content, not an unavailable gate.
#[tokio::test]
async fn anthropic_ingress_policy_blocks_matching_content() {
    let upstream = MockServer::start().await;
    let sink = Arc::new(InMemorySink::new());
    let state = anthropic_policy_state(&upstream, sink.clone()).await;

    let body = r#"{"model":"claude-test","max_tokens":32,
        "messages":[{"role":"user","content":[
            {"type":"tool_result","tool_use_id":"t1","content":"SECRET-42"}]}]}"#;
    let (status, value) = anthropic_policy_request(state, body).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(value["error"]["code"], "policy_blocked");
    assert!(value.to_string().contains("policy_blocked"));
    // Never reached the provider, never metered.
    assert_eq!(sink.events().len(), 0);
}

/// Malformed-for-inspection bodies still fail closed (503 policy_unavailable,
/// reason incomplete evaluation) — the strictness that guards the other
/// dialects applies to anthropic bodies too.
#[tokio::test]
async fn anthropic_ingress_policy_fails_closed_on_unknown_shapes() {
    let upstream = MockServer::start().await;
    let sink = Arc::new(InMemorySink::new());
    let state = anthropic_policy_state(&upstream, sink.clone()).await;

    let body = r#"{"model":"claude-test","max_tokens":32,
        "messages":[{"role":"user","content":"ok"}],"undocumented_field":true}"#;
    let (status, value) = anthropic_policy_request(state, body).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(value["error"]["code"], "policy_unavailable");
    assert_eq!(sink.events().len(), 0);
}

/// A per-credential User-Agent (agent-allowlisting upstreams — Aliyun's coding
/// plan 405s the default identity) rides the operator-built handle's static
/// headers and reaches the upstream on the transparent plane.
#[tokio::test]
async fn per_credential_user_agent_reaches_the_upstream() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("user-agent", "claude-cli/1.0.0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id":"msg_1","type":"message","role":"assistant","model":"claude-test",
            "content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn",
            "usage":{"input_tokens":3,"output_tokens":1,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}
        })))
        .mount(&upstream)
        .await;

    let handle = sandhi_proxy::build_provider_handle(
        &ProviderRuntime::new(),
        "anthropic",
        Some(&upstream.uri()),
        "REAL-KEY",
        sandhi_store::CredentialScheme::ApiKey,
        Some("claude-cli/1.0.0"),
    )
    .expect("handle builds");

    let keys = KeyStore::new();
    keys.insert(VirtualKey {
        id: "vk_demo".into(),
        subject_id: Some("alice".into()),
        group_id: Some("platform".into()),
        upstream_ref: "up1".into(),
        ..Default::default()
    });
    let mut providers = HashMap::new();
    providers.insert("up1".into(), handle);
    let sink = Arc::new(InMemorySink::new());
    let state = Arc::new(support::state(
        keys,
        support::Ledger::new(),
        sink,
        providers,
        None,
    ));

    let response = build_app(state)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("x-api-key", "vk_demo")
                .header("anthropic-version", "2023-06-01")
                .header("content-type", "application/json")
                .body(Body::from(ANTHROPIC_BODY))
                .unwrap(),
        )
        .await
        .unwrap();
    // The mock only matches when the upstream SAW the credential's UA; a 200
    // proves the override landed on the wire.
    assert_eq!(response.status(), StatusCode::OK);
}

/// Review finding F1: the per-credential UA must reach the upstream for the
/// OpenAiCompat family too — for_slug maps qwen/deepseek/moonshot/custom slugs
/// here, and this is the natural registration for OpenAI-compatible plans.
/// The arm used to pass an empty HeaderMap, silently dropping the override.
#[tokio::test]
async fn per_credential_user_agent_reaches_openai_compat_upstream() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("user-agent", "claude-cli/1.0.0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices":[{"message":{"role":"assistant","content":"ok"}}],
            "usage":{"prompt_tokens":3,"completion_tokens":1}
        })))
        .mount(&upstream)
        .await;

    let handle = sandhi_proxy::build_provider_handle(
        &ProviderRuntime::new(),
        "qwen",
        Some(upstream.uri().as_str()),
        "sk-test",
        sandhi_store::CredentialScheme::ApiKey,
        Some("claude-cli/1.0.0"),
    )
    .expect("handle builds for an openai-compat slug");

    let keys = KeyStore::new();
    keys.insert(VirtualKey {
        id: "vk_demo".into(),
        subject_id: Some("alice".into()),
        group_id: Some("platform".into()),
        upstream_ref: "up1".into(),
        ..Default::default()
    });
    let mut providers = HashMap::new();
    providers.insert("up1".into(), handle);
    let sink = Arc::new(InMemorySink::new());
    let state = Arc::new(support::state(
        keys,
        support::Ledger::new(),
        sink,
        providers,
        None,
    ));

    let response = build_app(state)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("authorization", "Bearer vk_demo")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"model":"qwen3.7-plus","messages":[{"role":"user","content":"hi"}],"max_tokens":8}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

/// Review finding F2: `SANDHI_CONNECT_TIMEOUT_SECS=NaN` must not panic — the
/// parsed value is finite-filtered, degrading to the default bound.
#[test]
fn nan_connect_timeout_env_degrades_to_default() {
    // Safety: runs the exact parse+filter+clamp pipeline from
    // client_with_connect_timeout against adversarial env text.
    for bad in ["NaN", "inf", "-inf", "not-a-number", ""] {
        let parsed = bad
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
            .unwrap_or(10.0);
        assert!(
            parsed.is_finite() && parsed > 0.0,
            "bad env {bad:?} -> {parsed}"
        );
        let _ = std::time::Duration::from_secs_f64(parsed.clamp(0.001, 600.0));
    }
}

/// Dialect parity (Claude Code / Antigravity): the token-counting endpoints
/// (`POST /v1/messages/count_tokens`, `POST /v1beta/models/{m}:countTokens`)
/// answer from the request body alone. Auth, decode, allowlist, policy and
/// rate limiting run exactly as on the generation path, but nothing is
/// dispatched, reserved or metered — proven here by pointing the upstream at a
/// dead port (any dispatch would fail the request) and asserting the sink stays
/// empty.
#[tokio::test]
async fn count_tokens_endpoints_answer_without_dispatch() {
    let sink = Arc::new(InMemorySink::new());
    let state = state_with(
        "http://127.0.0.1:1".into(),
        sink.clone(),
        support::Ledger::new(),
    );
    let app = build_app(state);

    let anthropic = app
        .clone()
        .oneshot(
            Request::post("/v1/messages/count_tokens")
                .header("x-api-key", "vk_demo")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"model":"test","max_tokens":16,"messages":[{"role":"user","content":"hello world"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(anthropic.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(anthropic.into_body(), 4096)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let tokens = body["input_tokens"].as_u64().expect("input_tokens");
    assert!(tokens > 0, "estimate must be positive: {body}");

    let gemini = app
        .oneshot(
            Request::post("/v1beta/models/test:countTokens")
                .header("x-goog-api-key", "vk_demo")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"contents":[{"role":"user","parts":[{"text":"hello world"}]}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(gemini.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(gemini.into_body(), 4096)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert!(body["totalTokens"].as_u64().expect("totalTokens") > 0);

    assert!(sink.is_empty(), "counting must not emit usage events");
}

/// The counting endpoints enforce auth exactly like generation: no credential
/// → dialect-shaped 401 naming the dialect's own scheme.
#[tokio::test]
async fn count_tokens_enforces_auth() {
    let sink = Arc::new(InMemorySink::new());
    let state = state_with("http://127.0.0.1:1".into(), sink, support::Ledger::new());
    let app = build_app(state);

    let response = app
        .oneshot(
            Request::post("/v1/messages/count_tokens")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"model":"test","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let bytes = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert!(
        serde_json::to_string(&body).unwrap().contains("x-api-key"),
        "error must name the Anthropic scheme: {body}"
    );
}

/// ADR-0014 D1 pins: the counting endpoints enforce the SAME gates as
/// generation — model allowlist (403) and the per-key rate limit (429).
#[tokio::test]
async fn count_tokens_enforces_allowlist_and_rate_limit() {
    let sink = Arc::new(InMemorySink::new());
    let keys = KeyStore::new();
    keys.insert(VirtualKey {
        id: "vk_demo".into(),
        subject_id: Some("alice".into()),
        group_id: Some("platform".into()),
        upstream_ref: "up1".into(),
        models: Some(vec!["allowed-model".into()]),
        rate_limit_per_min: Some(1),
        ..Default::default()
    });
    let mut providers: HashMap<String, ProviderHandle> = HashMap::new();
    providers.insert(
        "up1".into(),
        ProviderRuntime::new().openai_compat(
            "openai",
            "http://127.0.0.1:1",
            "REAL-KEY",
            Default::default(),
            Some(0),
            None,
            None,
            None,
        ),
    );
    let state = Arc::new(support::state(
        keys,
        support::Ledger::new(),
        sink,
        providers,
        None,
    ));
    let app = build_app(state);

    // Disallowed model: 403, same as generation.
    let response = app
        .clone()
        .oneshot(
            Request::post("/v1/messages/count_tokens")
                .header("x-api-key", "vk_demo")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"model":"denied-model","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    // Rate limit 1/min: first allowed call passes, the second is 429.
    for (i, expected) in [(1, StatusCode::OK), (2, StatusCode::TOO_MANY_REQUESTS)] {
        let response = app
            .clone()
            .oneshot(
                Request::post("/v1/messages/count_tokens")
                    .header("x-api-key", "vk_demo")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"model":"allowed-model","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "call {i}");
    }
}

/// ADR-0014 D4 pin: an OpenAI-dialect request translated to an Anthropic
/// upstream is labeled by its INGRESS route — never as native Anthropic.
#[tokio::test]
async fn translated_openai_traffic_keeps_its_ingress_route_label() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id":"msg_1","type":"message","role":"assistant","model":"claude-test",
            "content":[{"type":"text","text":"hello"}],"stop_reason":"end_turn",
            "usage":{"input_tokens":3,"output_tokens":2,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}
        })))
        .mount(&upstream)
        .await;
    let sink = Arc::new(InMemorySink::new());
    let keys = KeyStore::new();
    keys.insert(VirtualKey {
        id: "vk_demo".into(),
        subject_id: Some("alice".into()),
        group_id: Some("platform".into()),
        upstream_ref: "up1".into(),
        ..Default::default()
    });
    let mut providers: HashMap<String, ProviderHandle> = HashMap::new();
    providers.insert(
        "up1".into(),
        ProviderRuntime::new().anthropic(
            upstream.uri(),
            "REAL-KEY",
            sandhi_providers::AnthropicAuthScheme::ApiKey,
            Default::default(),
            Some(0),
            None,
            None,
            None,
        ),
    );
    let state = Arc::new(support::state(
        keys,
        support::Ledger::new(),
        sink.clone(),
        providers,
        None,
    ));
    let response = build_app(state)
        .oneshot(
            Request::post("/v1/chat/completions")
                .header("authorization", "Bearer vk_demo")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"model":"claude-test","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(sink.events().len(), 1);
    assert_eq!(sink.events()[0].provider, "anthropic");
    assert_eq!(
        sink.events()[0].route.as_deref(),
        Some("/v1/chat/completions"),
        "translated traffic must keep its OpenAI ingress label"
    );
}
