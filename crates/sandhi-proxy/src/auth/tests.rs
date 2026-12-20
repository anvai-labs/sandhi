use super::*;
use serde_json::json;

fn config() -> Config {
    serde_json::from_value(json!({
        "issuer": "https://sso.example.test/oauth2/openid/sandhi",
        "client_id": "sandhi", "redirect_url": "https://gateway.example.test/auth/callback",
        "subjects": {"viewer-id": {"role":"viewer"}, "operator-id": {"role":"operator"},
            "accounting-id": {"role":"viewer", "allow_diagnostics":true},
            "diagnostics-id": {"allow_diagnostics":true},
            "admin-id": {"role":"admin"}, "agent-id": {"grants": {"local": {
                "upstream": "inferflux:local", "models": ["qwen3-coder-30b"], "group": "team-a"
            }}}}
    }))
    .unwrap()
}

#[test]
fn configuration_rejects_ambiguous_or_insecure_authority() {
    let c = config();
    assert!(c.validate().is_ok());
    for (field, value) in [
        ("issuer", "http://sso.example.test"),
        ("issuer", "https://user:password@sso.example.test"),
        ("redirect_url", "http://localhost/auth/callback"),
        ("redirect_url", "https://gateway.example.test/elsewhere"),
        ("client_id", ""),
    ] {
        let mut data = serde_json::to_value(&c).unwrap();
        data[field] = json!(value);
        assert!(
            serde_json::from_value::<Config>(data)
                .unwrap()
                .validate()
                .is_err(),
            "{field}={value}"
        );
    }
    let mut data = serde_json::to_value(&c).unwrap();
    data["subjects"]["agent-id"]["grants"]["local"]["models"] = json!([]);
    assert!(serde_json::from_value::<Config>(data)
        .unwrap()
        .validate()
        .is_err());
    let mut data = serde_json::to_value(&c).unwrap();
    data["allow_insecure"] = json!(true);
    assert!(serde_json::from_value::<Config>(data).is_err());
    let mut data = serde_json::to_value(&c).unwrap();
    data["subjects"]["accounting-id"]["allow_diagnostics"] = json!("true");
    assert!(serde_json::from_value::<Config>(data).is_err());
}

#[test]
fn configuration_rejects_an_upstream_prefixed_grant_budget_scope() {
    // ADR-0015: `upstream:` is the gateway's reserved back-leg scope prefix. A config-authored
    // grant scope flows into BOTH the live OIDC-derived key (`grant_groups`) and the durable
    // subject-key mint (`MintRequest`), so a misconfigured grant must fail startup validation,
    // not mint double-counting keys. (The subject-key re-delegation path derives
    // `group:`/`vk:` for the live key, but the durable record still carries the config scope.)
    let c = config();
    assert!(c.validate().is_ok());
    let mut data = serde_json::to_value(&c).unwrap();
    data["subjects"]["agent-id"]["grants"]["local"]["budget_scope"] = json!("upstream:inferflux");
    let error = serde_json::from_value::<Config>(data)
        .unwrap()
        .validate()
        .expect_err("reserved prefix must fail at startup");
    assert!(
        error.contains("reserved 'upstream:' prefix"),
        "error must name the reserved prefix: {error}"
    );
}

#[test]
fn configuration_validates_model_budget_scope_templates() {
    let original = serde_json::to_value(config()).unwrap();
    let set_scope = |value: serde_json::Value| {
        let mut data = original.clone();
        data["subjects"]["agent-id"]["grants"]["local"]["model_budget_scope"] = value;
        serde_json::from_value::<Config>(data).unwrap().validate()
    };

    assert!(set_scope(json!("coding/{model}")).is_ok());
    for template in [
        json!("coding/model"),
        json!("coding/{model}/{model}"),
        json!("coding/{scope}"),
        json!("coding/{ model }"),
        json!("coding/{model} extra"),
        json!(""),
        json!("upstream:{model}"),
    ] {
        assert!(
            set_scope(template.clone()).is_err(),
            "unexpectedly accepted {template}"
        );
    }
}

#[test]
fn configuration_rejects_a_materialized_reserved_model_scope() {
    let mut oidc = offline_oidc();
    let grant = oidc
        .config
        .subjects
        .get_mut("agent-id")
        .unwrap()
        .grants
        .get_mut("local")
        .unwrap();
    grant.models = vec!["upstream:primary".into()];
    grant.model_budget_scope = Some("{model}".into());
    assert!(oidc.config.validate().is_err());
}

#[test]
fn legacy_fixed_budget_scopes_do_not_become_model_templates() {
    let mut oidc = offline_oidc();
    let grant = oidc
        .config
        .subjects
        .get_mut("agent-id")
        .unwrap()
        .grants
        .get_mut("local")
        .unwrap();
    grant.budget_scope = Some("literal/{model}".into());
    oidc.config.validate().unwrap();
    let direct = oidc
        .config
        .grant("agent-id", Some("local"))
        .expect("legacy fixed-scope grant");
    assert_eq!(direct.budget_scope.as_deref(), Some("literal/{model}"));
    assert!(direct.model_budget_scope.is_none());
}

#[tokio::test]
async fn model_budget_templates_flow_to_direct_and_delegated_oidc_keys() {
    let mut oidc = offline_oidc();
    oidc.config.allow_delegated_keys = true;
    oidc.config
        .subjects
        .get_mut("agent-id")
        .unwrap()
        .grants
        .get_mut("local")
        .unwrap()
        .model_budget_scope = Some("coding/{model}".into());
    oidc.config.validate().unwrap();

    let direct = oidc
        .config
        .grant("agent-id", Some("local"))
        .expect("direct OIDC inference grant");
    assert!(direct.budget_scope.is_none());
    assert_eq!(direct.model_budget_scope.as_deref(), Some("coding/{model}"));

    let store = Arc::new(sandhi_store::VirtualKeyStore::in_memory().unwrap());
    let mut state = ProxyState::new(
        sandhi_core::KeyStore::new(),
        crate::ProxyLedger::in_memory(),
        Arc::new(sandhi_core::InMemorySink::new()),
        HashMap::new(),
        None,
    );
    state.vkeys = Some(store.clone());
    let minted = store
        .mint_delegated(
            sandhi_store::MintRequest {
                subject_id: Some("agent-id".into()),
                group_id: Some("team-a".into()),
                upstream_ref: "inferflux:local".into(),
                models: vec!["qwen3-coder-30b".into()],
                budget_scope: None,
                model_budget_scope: Some("coding/{model}".into()),
                expires_at: Some("2090-01-01T00:00:00Z".into()),
                rate_limit_per_min: None,
            },
            &serde_json::to_string(&Delegation {
                issuer: oidc.config.issuer.clone(),
                identity: Identity {
                    groups_known: false,
                    subject: "agent-id".into(),
                    groups: vec![],
                    expires_at: unix_now() + 60,
                },
                grant: "local".into(),
                subject_key: false,
            })
            .unwrap(),
        )
        .unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(
        "authorization",
        format!("Bearer {}", minted.secret).parse().unwrap(),
    );
    let (delegated, _) = oidc
        .delegated_key(&state, &minted.secret, &headers)
        .await
        .unwrap();
    assert_eq!(delegated.budget_scope.as_deref(), Some("group:team-a"));
    assert_eq!(
        delegated.model_budget_scope.as_deref(),
        Some("coding/{model}")
    );
}

#[test]
fn access_token_audience_configuration_requires_an_exact_bounded_string() {
    let original = serde_json::to_value(config()).unwrap();
    for audience in [
        json!("https://sandhi.example.test/resource"),
        json!("a".repeat(512)),
    ] {
        let mut value = original.clone();
        value["access_token_audience"] = audience;
        assert!(serde_json::from_value::<Config>(value)
            .unwrap()
            .validate()
            .is_ok());
    }
    for audience in [
        json!(""),
        json!(" "),
        json!(" resource"),
        json!("resource "),
        json!("a\nb"),
        json!("a\u{0000}b"),
        json!("*"),
        json!("resource/*"),
        json!("a".repeat(513)),
    ] {
        let mut value = original.clone();
        value["access_token_audience"] = audience;
        assert!(serde_json::from_value::<Config>(value)
            .unwrap()
            .validate()
            .is_err());
    }
    for audience in [Value::Null, json!(false), json!(3), json!([]), json!({})] {
        let mut value = original.clone();
        value["access_token_audience"] = audience;
        assert!(serde_json::from_value::<Config>(value).is_err());
    }
}

#[test]
fn access_token_resource_audience_is_independent_of_the_oauth_client() {
    let mut oidc = offline_oidc();
    let legacy = serde_json::to_value(&oidc.config).unwrap();
    assert!(legacy.get("access_token_audience").is_none());
    assert!(serde_json::from_value::<Config>(legacy)
        .unwrap()
        .access_token_audience
        .is_none());
    let mut token = json!({"active":true,"iss":oidc.config.issuer,"aud":"sandhi",
        "sub":"agent-id","exp":unix_now()+300,"token_type":"Bearer","client_id":"victor-origin"});
    assert!(
        oidc.introspection_subject(&token).is_some(),
        "legacy audience defaults to client_id"
    );
    let mut value = serde_json::to_value(&oidc.config).unwrap();
    value["access_token_audience"] = json!("https://sandhi.example.test/resource");
    oidc.config = serde_json::from_value(value).unwrap();
    assert!(oidc.config.validate().is_ok());
    assert_eq!(oidc.config.client_id, "sandhi");
    for audience in [
        json!("https://sandhi.example.test/resource"),
        json!(["other", "https://sandhi.example.test/resource"]),
    ] {
        token["aud"] = audience;
        assert!(oidc.introspection_subject(&token).is_some());
    }
    for audience in [
        json!("sandhi"),
        json!("victor-origin"),
        json!("https://sandhi.example.test/resource/"),
        json!("HTTPS://sandhi.example.test/resource"),
        json!(["https://sandhi.example.test/resource", 3]),
        Value::Null,
    ] {
        token["aud"] = audience;
        assert!(oidc.introspection_subject(&token).is_none());
    }
}

#[test]
fn roles_are_explicit_and_inference_does_not_imply_operator_access() {
    let c = config();
    for (subject, expected) in [
        ("viewer-id", vec![true, false, false, false]),
        ("operator-id", vec![true, true, false, false]),
        ("admin-id", vec![true, true, true, true]),
        ("accounting-id", vec![true, false, false, true]),
        ("diagnostics-id", vec![false, false, false, true]),
        ("agent-id", vec![false, false, false, false]),
        ("unknown", vec![false, false, false, false]),
    ] {
        let actual: Vec<_> = [
            Permission::Read,
            Permission::Operate,
            Permission::Admin,
            Permission::Diagnostics,
        ]
        .into_iter()
        .map(|p| c.permits(subject, p))
        .collect();
        assert_eq!(actual, expected, "{subject}");
    }
    assert!(c.grant("viewer-id", None).is_none());
    assert!(c.grant("accounting-id", None).is_none());
    assert!(c.grant("diagnostics-id", None).is_none());
    let first = c.grant("agent-id", None).unwrap();
    assert_eq!(first, c.grant("agent-id", None).unwrap());
    assert!(first.permits_attribution(Some("agent-id"), Some("team-a")));
    assert!(!first.permits_attribution(Some("admin-id"), Some("team-a")));
    assert!(!first.permits_model("glm-5.3"));
}
fn offline_oidc() -> Oidc {
    Oidc {
        config: config(),
        http: sandhi_providers::tls::platform_client(),
        secret: None,
        introspection_url: "https://sso.example.test/introspect".into(),
        userinfo_url: None,
        introspection_client_auth: false,
        sessions: Mutex::new(Sessions {
            pending: HashMap::new(),
            active: HashMap::new(),
        }),
        permits: tokio::sync::Semaphore::new(16),
    }
}
fn app_state(oidc: Oidc) -> Arc<ProxyState> {
    let store = Arc::new(sandhi_store::SqliteStore::in_memory().unwrap());
    let mut state = ProxyState::new(
        sandhi_core::KeyStore::new(),
        crate::ProxyLedger::in_memory(),
        store.clone(),
        HashMap::new(),
        Some(store),
    );
    state.oidc = Some(Arc::new(oidc));
    state.dashboard_public = true; // Stale compatibility setting must not bypass SSO.
    Arc::new(state)
}
#[tokio::test]
async fn oidc_overrides_legacy_public_dashboard_and_missing_admin_token() {
    use tower::ServiceExt;
    let app = crate::build_app(app_state(offline_oidc()));
    for path in [
        "/dashboard/api/usage",
        "/dashboard/api/keys",
        "/dashboard/api/budgets",
        "/dashboard/api/alerts",
        "/metrics",
        "/admin/usage",
    ] {
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri(path)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
    }
}
#[tokio::test]
async fn dashboard_roles_and_csrf_are_enforced_at_real_handlers() {
    use tower::ServiceExt;
    for (subject, expected_write) in [
        ("viewer-id", StatusCode::FORBIDDEN),
        ("accounting-id", StatusCode::FORBIDDEN),
        ("operator-id", StatusCode::OK),
        ("admin-id", StatusCode::OK),
    ] {
        let oidc = offline_oidc();
        oidc.sessions.lock().unwrap().active.insert(
            digest("session"),
            Session {
                subject: subject.into(),
                groups: Vec::new(),
                csrf: "proof".into(),
                expires: unix_now() + 60,
            },
        );
        let app = crate::build_app(app_state(oidc));
        for (method, path, body, csrf, expected) in [
            ("GET", "/auth/session", "", false, StatusCode::OK),
            ("GET", "/dashboard/api/usage", "", false, StatusCode::OK),
            (
                "GET",
                "/admin/config",
                "",
                false,
                if subject == "admin-id" {
                    StatusCode::NOT_FOUND
                } else {
                    StatusCode::FORBIDDEN
                },
            ),
            (
                "POST",
                "/admin/usage/diagnostics",
                r#"{"selector":{"kind":"run","value":"run-test"}}"#,
                false,
                StatusCode::FORBIDDEN,
            ),
            (
                "POST",
                "/admin/usage/diagnostics",
                r#"{"selector":{"kind":"run","value":"run-test"}}"#,
                true,
                if matches!(subject, "admin-id" | "accounting-id") {
                    StatusCode::OK
                } else {
                    StatusCode::FORBIDDEN
                },
            ),
            (
                "POST",
                "/admin/budget",
                r#"{"scope":"user:test","limits":{"total":{"limit_tokens":100,"policy":"block"}}}"#,
                false,
                StatusCode::FORBIDDEN,
            ),
            (
                "POST",
                "/admin/budget",
                r#"{"scope":"user:test","limits":{"total":{"limit_tokens":100,"policy":"block"}}}"#,
                true,
                expected_write,
            ),
        ] {
            let mut request = axum::http::Request::builder()
                .method(method)
                .uri(path)
                .header("cookie", format!("{SESSION_COOKIE}=session"))
                .header("content-type", "application/json");
            if csrf {
                request = request
                    .header("origin", "https://gateway.example.test")
                    .header("x-sandhi-csrf", "proof");
            }
            let response = app
                .clone()
                .oneshot(request.body(axum::body::Body::from(body)).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), expected, "{subject} {path} csrf={csrf}");
            if path == "/auth/session" {
                let bytes = axum::body::to_bytes(response.into_body(), 4096)
                    .await
                    .unwrap();
                let session: Value = serde_json::from_slice(&bytes).unwrap();
                let expected_permissions = match subject {
                    "viewer-id" => json!(["read"]),
                    "accounting-id" => json!(["read", "diagnostics"]),
                    "operator-id" => json!(["read", "operate"]),
                    "admin-id" => json!(["read", "operate", "admin"]),
                    _ => unreachable!(),
                };
                assert_eq!(session["permissions"], expected_permissions);
            }
        }
    }
}

// A real HTTPS mock authority with signed ID tokens; no verifier override or token fixtures
// accepted without cryptographic validation. Reuses the existing test-only TLS identity.
struct Authority {
    config: Config,
    state: Arc<Mutex<IdpState>>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Authority {
    fn drop(&mut self) {
        self.task.abort();
    }
}
struct IdpState {
    issuer: String,
    jwks: Value,
    tokens: HashMap<String, Value>,
    codes: HashMap<String, Value>,
    verifier: Option<String>,
    introspection_auth: Option<String>,
    introspection_client_id: Option<String>,
    introspection_status: Option<StatusCode>,
    token_failure: Option<(StatusCode, String)>,
    token_delay: Duration,
    introspection_methods: Value,
    required_user_agent: Option<String>,
}
impl Authority {
    async fn start() -> Self {
        Self::start_with_tls_delay(Duration::ZERO).await
    }
    async fn start_with_tls_delay(handshake_delay: Duration) -> Self {
        use openidconnect::{core::CoreRsaPrivateSigningKey, PrivateSigningKey};
        use rsa::{pkcs1::EncodeRsaPrivateKey, pkcs8::DecodePrivateKey};
        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tls");
        let key = rsa::RsaPrivateKey::from_pkcs8_pem(
            &std::fs::read_to_string(fixture.join("localhost-key.pem")).unwrap(),
        )
        .unwrap();
        let signing = CoreRsaPrivateSigningKey::from_pem(
            &key.to_pkcs1_pem(rsa::pkcs1::LineEnding::LF).unwrap(),
            None,
        )
        .unwrap();
        let jwks =
            serde_json::to_value(CoreJsonWebKeySet::new(vec![signing.as_verification_key()]))
                .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = config();
        config.issuer = format!(
            "https://localhost:{}/oidc",
            listener.local_addr().unwrap().port()
        );
        config.ca_file = Some(fixture.join("localhost-cert.pem"));
        let state = Arc::new(Mutex::new(IdpState {
            issuer: config.issuer.clone(),
            jwks,
            tokens: HashMap::new(),
            codes: HashMap::new(),
            verifier: None,
            introspection_auth: None,
            introspection_client_id: None,
            introspection_status: None,
            token_failure: None,
            token_delay: Duration::ZERO,
            introspection_methods: json!(["none"]),
            required_user_agent: None,
        }));
        let app = axum::Router::new()
            .route(
                "/oidc/.well-known/openid-configuration",
                axum::routing::get(idp_metadata),
            )
            .route("/jwks", axum::routing::get(idp_jwks))
            .route("/token", axum::routing::post(idp_token))
            .route("/introspect", axum::routing::post(idp_introspect))
            .route("/userinfo", axum::routing::get(idp_userinfo))
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                idp_agent_gate,
            ))
            .with_state(state.clone());
        let tls = crate::TlsConfig::from_pem_files(
            fixture.join("localhost-cert.pem"),
            fixture.join("localhost-key.pem"),
        )
        .unwrap();
        let task = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                let accept = tls.acceptor.clone();
                let app = app.clone();
                connections.spawn(async move {
                    tokio::time::sleep(handshake_delay).await;
                    if let Ok(stream) = accept.accept(socket).await {
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(
                                hyper_util::rt::TokioIo::new(stream),
                                hyper_util::service::TowerToHyperService::new(app),
                            )
                            .await;
                    }
                });
            }
        });
        Self {
            config,
            state,
            task,
        }
    }
    fn issue_es256(&self, code: &str, nonce: &str) -> String {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
        use p256::ecdsa::{signature::Signer, Signature, SigningKey};
        // Fixed synthetic fixture key, never a deployment credential. Align the
        // signing fixture with the verifier's patched 0.14 curve family.
        let key = SigningKey::from_slice(&[1u8; 32]).unwrap();
        let point = key.verifying_key().to_sec1_point(false);
        let jwk = json!({"kty":"EC","crv":"P-256","alg":"ES256","use":"sig",
            "x":URL_SAFE_NO_PAD.encode(point.x().unwrap()),"y":URL_SAFE_NO_PAD.encode(point.y().unwrap())});
        self.state.lock().unwrap().jwks = json!({"keys":[jwk]});
        let payload = json!({"iss":self.config.issuer,"aud":["sandhi"],"sub":"admin-id","exp":unix_now()+300,"iat":unix_now(),"nonce":nonce});
        let signing_input = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(br#"{"alg":"ES256"}"#),
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap())
        );
        let signature: Signature = key.sign(signing_input.as_bytes());
        let token = format!(
            "{signing_input}.{}",
            URL_SAFE_NO_PAD.encode(signature.to_bytes())
        );
        self.state.lock().unwrap().codes.insert(code.into(),json!({"access_token":"access","token_type":"Bearer","id_token":token,"expires_in":300}));
        token
    }
    fn issue(&self, code: &str, nonce: &str, overrides: Value) -> String {
        use openidconnect::{
            core::{
                CoreIdToken, CoreIdTokenClaims, CoreJwsSigningAlgorithm, CoreRsaPrivateSigningKey,
            },
            AccessToken,
        };
        use rsa::{pkcs1::EncodeRsaPrivateKey, pkcs8::DecodePrivateKey};
        let key = rsa::RsaPrivateKey::from_pkcs8_pem(include_str!(
            "../../tests/fixtures/tls/localhost-key.pem"
        ))
        .unwrap();
        let signing = CoreRsaPrivateSigningKey::from_pem(
            &key.to_pkcs1_pem(rsa::pkcs1::LineEnding::LF).unwrap(),
            None,
        )
        .unwrap();
        let mut claims = json!({"iss":self.config.issuer,"aud":["sandhi"],"sub":"admin-id","exp":unix_now()+300,"iat":unix_now(),"nonce":nonce});
        for (k, v) in overrides.as_object().unwrap() {
            claims[k] = v.clone();
        }
        let claims: CoreIdTokenClaims = serde_json::from_value(claims).unwrap();
        let mut token = CoreIdToken::new(
            claims,
            &signing,
            CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha256,
            Some(&AccessToken::new(
                if overrides.get("at_hash").is_some() {
                    "different-access"
                } else {
                    "access"
                }
                .into(),
            )),
            None,
        )
        .unwrap()
        .to_string();
        if overrides.get("bad_signature").is_some() {
            let i = token.rfind('.').unwrap() + 1;
            token.replace_range(i..i + 1, if &token[i..i + 1] == "A" { "B" } else { "A" });
        }
        self.state.lock().unwrap().codes.insert(code.into(),json!({"access_token":"access","token_type":"Bearer","id_token":token,"expires_in":300}));
        token
    }
}

#[tokio::test]
async fn slow_authority_connection_uses_the_bounded_request_deadline() {
    let authority = Authority::start_with_tls_delay(Duration::from_millis(3200)).await;
    assert!(Oidc::new(authority.config.clone()).await.is_ok());
    let stalled = Authority::start_with_tls_delay(Duration::from_secs(30)).await;
    let bounded =
        tokio::time::timeout(Duration::from_secs(15), Oidc::new(stalled.config.clone())).await;
    assert!(bounded
        .expect("authority deadline exceeded outer bound")
        .is_err());
}
async fn idp_metadata(State(state): State<Arc<Mutex<IdpState>>>) -> Json<Value> {
    let state = state.lock().unwrap();
    let root = state.issuer.trim_end_matches("/oidc");
    let mut metadata = json!({"issuer":state.issuer,"authorization_endpoint":format!("{root}/authorize"),"token_endpoint":format!("{root}/token?diagnostic=fixture-secret"),
        "jwks_uri":format!("{root}/jwks"),"userinfo_endpoint":format!("{root}/userinfo"),"introspection_endpoint":format!("{root}/introspect"),"introspection_endpoint_auth_methods_supported":state.introspection_methods,"response_types_supported":["code"],
        "subject_types_supported":["public"],"id_token_signing_alg_values_supported":["RS256","ES256"],"code_challenge_methods_supported":["S256"]});
    if state.introspection_methods.is_null() {
        metadata
            .as_object_mut()
            .unwrap()
            .remove("introspection_endpoint_auth_methods_supported");
    }
    Json(metadata)
}
async fn idp_jwks(State(state): State<Arc<Mutex<IdpState>>>) -> Json<Value> {
    Json(state.lock().unwrap().jwks.clone())
}
async fn idp_token(
    State(state): State<Arc<Mutex<IdpState>>>,
    axum::Form(data): axum::Form<HashMap<String, String>>,
) -> Response {
    let delay = state.lock().unwrap().token_delay;
    tokio::time::sleep(delay).await;
    let mut state = state.lock().unwrap();
    state.verifier = data.get("code_verifier").cloned();
    if let Some((status, error)) = &state.token_failure {
        return (*status, Json(json!({"error":error}))).into_response();
    }
    match data.get("code").and_then(|code| state.codes.remove(code)) {
        Some(v) => Json(v).into_response(),
        None => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"invalid_grant"})),
        )
            .into_response(),
    }
}
async fn idp_introspect(
    State(state): State<Arc<Mutex<IdpState>>>,
    headers: HeaderMap,
    axum::Form(data): axum::Form<HashMap<String, String>>,
) -> Response {
    if state
        .lock()
        .unwrap()
        .introspection_client_id
        .as_deref()
        .is_some_and(|client_id| {
            data.get("client_id").map(String::as_str) != Some(client_id)
                || data.get("token_type_hint").map(String::as_str) != Some("access_token")
        })
    {
        return unauthorized();
    }
    if let Some(status) = state.lock().unwrap().introspection_status {
        return (status, Json(json!({"error":"authority_failure"}))).into_response();
    }
    if state
        .lock()
        .unwrap()
        .introspection_auth
        .as_deref()
        .is_some_and(|expected| {
            headers.get("authorization").and_then(|v| v.to_str().ok()) != Some(expected)
        })
    {
        return unauthorized();
    }
    Json(
        data.get("token")
            .and_then(|token| state.lock().unwrap().tokens.get(token).cloned())
            .unwrap_or_else(|| json!({"active":false})),
    )
    .into_response()
}

#[tokio::test]
async fn confidential_introspection_encodes_oauth_client_credentials() {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let mut authority = Authority::start().await;
    authority.config.client_id = "client:name".into();
    let mut oidc = Oidc::new(authority.config.clone()).await.unwrap();
    oidc.secret = Some(ClientSecret::new("a+b %".into()));
    authority.state.lock().unwrap().introspection_methods = json!(["client_secret_basic"]);
    {
        let mut state = authority.state.lock().unwrap();
        state.introspection_auth = Some(format!(
            "Basic {}",
            STANDARD.encode("client%3Aname:a%2Bb+%25")
        ));
        state.introspection_client_id = Some("client:name".into());
        state.tokens.insert(
            "access".into(),
            json!({"active":true,"iss":authority.config.issuer,
        "aud":"client:name","sub":"agent-id","exp":unix_now()+60,"token_type":"Bearer"}),
        );
    }
    let (_, url, client_auth, _) = oidc.discover().await.unwrap();
    oidc.introspection_url = url;
    oidc.introspection_client_auth = client_auth;
    assert!(client_auth);
    assert!(oidc.inference("access", &HeaderMap::new()).await.is_ok());
    // The resource audience and originating client do not replace the consuming
    // application's Basic identity or form client_id.
    oidc.config.access_token_audience = Some("https://sandhi.example.test/resource".into());
    {
        let mut state = authority.state.lock().unwrap();
        let token = state.tokens.get_mut("access").unwrap();
        token["aud"] = json!("https://sandhi.example.test/resource");
        token["client_id"] = json!("victor-origin");
    }
    assert!(oidc.inference("access", &HeaderMap::new()).await.is_ok());
    assert_eq!(oidc.config.client_id, "client:name");
    authority.state.lock().unwrap().introspection_status = Some(StatusCode::UNAUTHORIZED);
    assert_eq!(
        oidc.inference("access", &HeaderMap::new())
            .await
            .unwrap_err()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    // A confidential login client can still advertise public introspection.
    authority.state.lock().unwrap().introspection_methods = json!(["none"]);
    let (_, _, client_auth, _) = oidc.discover().await.unwrap();
    assert!(!client_auth);
    oidc.introspection_client_auth = client_auth;
    assert_eq!(
        oidc.inference("bad", &HeaderMap::new())
            .await
            .unwrap_err()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    for methods in [
        json!([]),
        json!(["private_key_jwt"]),
        json!([42]),
        json!(null),
    ] {
        authority.state.lock().unwrap().introspection_methods = methods;
        assert!(oidc.discover().await.is_err());
    }
}
async fn start_login(app: &axum::Router) -> (String, HashMap<String, String>) {
    use tower::ServiceExt;
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/auth/login")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert_eq!(response.headers()["referrer-policy"], "no-referrer");
    let cookie = response.headers()["set-cookie"].to_str().unwrap();
    for required in ["__Host-", "Secure", "HttpOnly", "SameSite=Lax", "Path=/"] {
        assert!(cookie.contains(required));
    }
    let params = reqwest::Url::parse(response.headers()["location"].to_str().unwrap())
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect();
    (cookie.split(';').next().unwrap().into(), params)
}
async fn finish_login(app: &axum::Router, cookie: &str, state: &str, code: &str) -> Response {
    use tower::ServiceExt;
    app.clone()
        .oneshot(
            axum::http::Request::builder()
                .uri(format!("/auth/callback?state={state}&code={code}"))
                .header("cookie", cookie)
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}
#[tokio::test]
async fn signed_oidc_login_pkce_csrf_logout_and_one_use_callback() {
    for algorithm in ["RS256", "ES256"] {
        verify_signed_login(algorithm).await;
    }
}
async fn verify_signed_login(algorithm: &str) {
    use tower::ServiceExt;
    let mut authority = Authority::start().await;
    // Browser ID tokens remain addressed to the OAuth client, not this resource.
    authority.config.access_token_audience = Some("https://sandhi.example.test/resource".into());
    let app = crate::build_app(app_state(
        Oidc::new(authority.config.clone()).await.unwrap(),
    ));
    let (cookie, query) = start_login(&app).await;
    assert_eq!(query["code_challenge_method"], "S256");
    assert_eq!(query["client_id"], "sandhi");
    let id_token = if algorithm == "ES256" {
        authority.issue_es256("good", &query["nonce"])
    } else {
        authority.issue("good", &query["nonce"], json!({}))
    };
    let response = finish_login(&app, &cookie, &query["state"], "good").await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()["location"], "/dashboard");
    let actual_verifier = authority.state.lock().unwrap().verifier.clone().unwrap();
    assert_eq!(
        PkceCodeChallenge::from_code_verifier_sha256(&PkceCodeVerifier::new(actual_verifier))
            .as_str(),
        query["code_challenge"]
    );
    let session_cookie = response
        .headers()
        .get_all("set-cookie")
        .iter()
        .map(|v| v.to_str().unwrap())
        .find(|v| v.starts_with(SESSION_COOKIE))
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    assert_eq!(
        finish_login(&app, &cookie, &query["state"], "good")
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let request = || axum::http::Request::builder().header("cookie", &session_cookie);
    let response = app
        .clone()
        .oneshot(
            request()
                .uri("/auth/session")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    assert!(!String::from_utf8_lossy(&bytes).contains(&id_token));
    let session: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(session["role"], "admin");
    for origin in [None, Some("https://evil.example.test")] {
        let mut req = request()
            .method("POST")
            .uri("/auth/logout")
            .header("x-sandhi-csrf", session["csrf"].as_str().unwrap());
        if let Some(origin) = origin {
            req = req.header("origin", origin);
        }
        assert_eq!(
            app.clone()
                .oneshot(req.body(axum::body::Body::empty()).unwrap())
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
    }
    let logout = request()
        .method("POST")
        .uri("/auth/logout")
        .header("origin", "https://gateway.example.test")
        .header("x-sandhi-csrf", session["csrf"].as_str().unwrap())
        .body(axum::body::Body::empty())
        .unwrap();
    assert_eq!(
        app.clone().oneshot(logout).await.unwrap().status(),
        StatusCode::OK
    );
    assert_eq!(
        app.oneshot(
            request()
                .uri("/dashboard/api/usage")
                .body(axum::body::Body::empty())
                .unwrap()
        )
        .await
        .unwrap()
        .status(),
        StatusCode::UNAUTHORIZED
    );
}
#[tokio::test]
async fn signed_identity_and_browser_binding_fail_closed() {
    let mut authority = Authority::start().await;
    authority.config.access_token_audience = Some("https://sandhi.example.test/resource".into());
    let oidc = Oidc::new(authority.config.clone()).await.unwrap();
    let app = crate::build_app(app_state(oidc));
    for overrides in [
        json!({"iss":"https://evil.example.test"}),
        json!({"aud":["other"]}),
        json!({"aud":["https://sandhi.example.test/resource"]}),
        json!({"exp":unix_now()-1}),
        json!({"nonce":"wrong"}),
        json!({"at_hash":"wrong"}),
        json!({"bad_signature":true}),
        json!({"sub":"unassigned"}),
    ] {
        let (cookie, query) = start_login(&app).await;
        authority.issue("bad", &query["nonce"], overrides.clone());
        let expected = if overrides.get("sub").is_some() {
            StatusCode::FORBIDDEN
        } else {
            StatusCode::UNAUTHORIZED
        };
        assert_eq!(
            finish_login(&app, &cookie, &query["state"], "bad")
                .await
                .status(),
            expected,
            "{overrides}"
        );
    }
    for (status, error, expected) in [
        (
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            StatusCode::UNAUTHORIZED,
        ),
        (
            StatusCode::UNAUTHORIZED,
            "invalid_client",
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            StatusCode::BAD_REQUEST,
            "temporarily_unavailable",
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "invalid_grant",
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            StatusCode::TOO_MANY_REQUESTS,
            "slow_down",
            StatusCode::SERVICE_UNAVAILABLE,
        ),
    ] {
        authority.state.lock().unwrap().token_failure = Some((status, error.into()));
        let (cookie, query) = start_login(&app).await;
        assert_eq!(
            finish_login(&app, &cookie, &query["state"], "failure")
                .await
                .status(),
            expected,
            "{status} {error}"
        );
    }
    authority.state.lock().unwrap().token_failure = None;
    // Exercise a real token-transport timeout and prove URL query secrets do not
    // appear in diagnostics. This extends the existing failed-login owner.
    #[derive(Clone)]
    struct LogCapture(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for LogCapture {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let captured = LogCapture(Arc::new(Mutex::new(Vec::new())));
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    authority.state.lock().unwrap().token_delay = Duration::from_secs(30);
    let (cookie, query) = start_login(&app).await;
    use tracing::instrument::WithSubscriber;
    let response = tokio::time::timeout(
        Duration::from_secs(15),
        finish_login(&app, &cookie, &query["state"], "timeout").with_subscriber(subscriber),
    )
    .await
    .expect("token request exceeded its deadline");
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let logs = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    assert!(logs.contains("OIDC authority request failed"));
    assert!(!logs.contains("fixture-secret"));
    assert!(!logs.contains("https://"));
    authority.state.lock().unwrap().token_delay = Duration::ZERO;
    let (cookie, query) = start_login(&app).await;
    authority.issue("good", &query["nonce"], json!({}));
    assert_eq!(
        finish_login(&app, "", &query["state"], "good")
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        finish_login(&app, &cookie, "wrong", "good").await.status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        finish_login(&app, &cookie, &query["state"], "good")
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
}
#[tokio::test]
async fn introspection_requires_access_token_identity_and_explicit_grant() {
    let authority = Authority::start().await;
    let oidc = Oidc::new(authority.config.clone()).await.unwrap();
    let good = json!({"active":true,"iss":authority.config.issuer,"aud":"sandhi","sub":"agent-id","exp":unix_now()+60,"token_type":"Bearer"});
    authority
        .state
        .lock()
        .unwrap()
        .tokens
        .insert("access".into(), good.clone());
    let grant = oidc.inference("access", &HeaderMap::new()).await.unwrap();
    assert_eq!(grant.subject_id.as_deref(), Some("agent-id"));
    assert_eq!(grant.upstream_ref, "inferflux:local");
    for (field, value) in [
        ("active", json!(false)),
        ("iss", json!("https://evil.example")),
        ("aud", json!("other")),
        ("exp", json!(unix_now())),
        ("exp", json!("bad")),
        ("nbf", json!(unix_now() + 30)),
        ("sub", json!("unknown")),
        ("token_type", json!("id_token")),
    ] {
        let mut invalid = good.clone();
        invalid[field] = value;
        authority
            .state
            .lock()
            .unwrap()
            .tokens
            .insert("invalid".into(), invalid);
        assert!(
            oidc.inference("invalid", &HeaderMap::new()).await.is_err(),
            "{field}"
        );
    }
    let id = authority.issue("code", "nonce", json!({}));
    assert_eq!(
        oidc.inference(&id, &HeaderMap::new())
            .await
            .unwrap_err()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    for status in [
        StatusCode::INTERNAL_SERVER_ERROR,
        StatusCode::SERVICE_UNAVAILABLE,
        StatusCode::TOO_MANY_REQUESTS,
        StatusCode::NOT_FOUND,
    ] {
        authority.state.lock().unwrap().introspection_status = Some(status);
        assert_eq!(
            oidc.inference("access", &HeaderMap::new())
                .await
                .unwrap_err()
                .status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "introspection {status}"
        );
    }
    for status in [StatusCode::BAD_REQUEST, StatusCode::UNAUTHORIZED] {
        authority.state.lock().unwrap().introspection_status = Some(status);
        assert_eq!(
            oidc.inference("malformed", &HeaderMap::new())
                .await
                .unwrap_err()
                .status(),
            StatusCode::UNAUTHORIZED,
            "public introspection {status}"
        );
    }
    authority.state.lock().unwrap().introspection_status = None;
    let permit = oidc.permits.acquire_many(16).await.unwrap();
    assert_eq!(
        oidc.inference("access", &HeaderMap::new())
            .await
            .unwrap_err()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    drop(permit);
    authority.task.abort();
    assert_eq!(
        oidc.inference("access", &HeaderMap::new())
            .await
            .unwrap_err()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
}

#[tokio::test]
async fn diagnostics_access_token_cannot_write_or_infer_and_revocation_is_checked() {
    use tower::ServiceExt;
    let authority = Authority::start().await;
    let state = app_state(Oidc::new(authority.config.clone()).await.unwrap());
    let mut token = json!({"active":true,"iss":authority.config.issuer,"aud":"sandhi","sub":"accounting-id","exp":unix_now()+60,"token_type":"Bearer"});
    authority
        .state
        .lock()
        .unwrap()
        .tokens
        .insert("accounting-access".into(), token.clone());
    let app = crate::build_app(state.clone());
    for (path, body, expected) in [
        (
            "/admin/usage/diagnostics",
            r#"{"selector":{"kind":"run","value":"test-run"}}"#,
            StatusCode::OK,
        ),
        (
            "/admin/budget",
            r#"{"scope":"user:test","limits":{"total":{"limit_tokens":100,"policy":"block"}}}"#,
            StatusCode::FORBIDDEN,
        ),
        (
            "/admin/keys",
            r#"{"provider":"openai","secret":"test-only"}"#,
            StatusCode::FORBIDDEN,
        ),
    ] {
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri(path)
                    .header("authorization", "Bearer accounting-access")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "{path}");
        assert_eq!(response.headers()["cache-control"], "no-store");
    }
    let oidc = state.oidc.as_ref().unwrap();
    assert_eq!(
        oidc.inference("accounting-access", &HeaderMap::new())
            .await
            .unwrap_err()
            .status(),
        StatusCode::FORBIDDEN
    );
    token["active"] = json!(false);
    authority
        .state
        .lock()
        .unwrap()
        .tokens
        .insert("accounting-access".into(), token);
    let mut headers = HeaderMap::new();
    headers.insert("authorization", "Bearer accounting-access".parse().unwrap());
    assert_eq!(
        oidc.authorize(&headers, Permission::Diagnostics, true)
            .await
            .unwrap_err()
            .status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn multi_provider_grants_use_existing_accounting_and_correlation_path() {
    use tower::ServiceExt;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let directory = tempfile::tempdir().unwrap();
    let authority = Authority::start().await;
    authority.state.lock().unwrap().tokens.insert("agent-access".into(),json!({"active":true,"iss":authority.config.issuer,"aud":"sandhi","sub":"agent-id","exp":unix_now()+300,"token_type":"Bearer"}));
    let mut config = authority.config.clone();
    config.subjects.get_mut("agent-id").unwrap().grants.insert(
        "cloud".into(),
        Grant {
            upstream: "zai:cloud".into(),
            models: vec!["glm-5.3".into()],
            group: Some("team-a".into()),
            budget_scope: None,
            model_budget_scope: None,
            rate_limit_per_min: None,
        },
    );
    let upstream = MockServer::start().await;
    Mock::given(method("POST")).and(path("/chat/completions")).and(header("authorization","Bearer provider-only"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id":"chatcmpl-test","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"done"},"finish_reason":"stop"}],"usage":{"prompt_tokens":7,"completion_tokens":3,"total_tokens":10}}))).expect(2).mount(&upstream).await;
    let sink = Arc::new(sandhi_core::InMemorySink::new());
    let mut providers = HashMap::new();
    let runtime = sandhi_providers::ProviderRuntime::new();
    for (reference, provider) in [("inferflux:local", "inferflux"), ("zai:cloud", "zai")] {
        providers.insert(
            reference.into(),
            runtime.openai_compat(
                provider,
                upstream.uri(),
                "provider-only",
                HeaderMap::new(),
                Some(0),
                None,
                None,
                None,
            ),
        );
    }
    let mut state = ProxyState::new(
        sandhi_core::KeyStore::new(),
        crate::ProxyLedger::durable(directory.path().join("original.db").to_str().unwrap(), 1)
            .unwrap(),
        sink.clone(),
        providers,
        None,
    );
    state.oidc = Some(Arc::new(Oidc::new(config).await.unwrap()));
    let state = Arc::new(state);
    let app = crate::build_app(state.clone());
    let request = |grant: Option<&str>, model: &str, spoof: bool| {
        let mut req = axum::http::Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("authorization", "Bearer agent-access")
            .header("content-type", "application/json")
            .header("x-sandhi-run-id", "run-oidc");
        if let Some(grant) = grant {
            req = req
                .header("x-sandhi-grant", grant)
                .header("x-sandhi-session", format!("member-{grant}"))
                .header("x-sandhi-step-id", grant);
        }
        if spoof {
            req = req.header("x-sandhi-subject-id", "admin-id");
        }
        req.body(axum::body::Body::from(
            json!({"model":model,"messages":[{"role":"user","content":"ordinary member task"}]})
                .to_string(),
        ))
        .unwrap()
    };
    for (grant, model, spoof, expected) in [
        (None, "qwen3-coder-30b", false, StatusCode::FORBIDDEN),
        (Some("local"), "glm-5.3", false, StatusCode::FORBIDDEN),
        (
            Some("local"),
            "qwen3-coder-30b",
            true,
            StatusCode::FORBIDDEN,
        ),
        (Some("local"), "qwen3-coder-30b", false, StatusCode::OK),
        (Some("cloud"), "glm-5.3", false, StatusCode::OK),
    ] {
        let response = app
            .clone()
            .oneshot(request(grant, model, spoof))
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
        axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
    }
    let mut ambiguous = request(Some("local"), "qwen3-coder-30b", false);
    ambiguous
        .headers_mut()
        .append("authorization", HeaderValue::from_static("Bearer other"));
    assert_eq!(
        app.oneshot(ambiguous).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    let events = sink.events();
    assert_eq!(events.len(), 2);
    assert_eq!(state.ledger.lock().unwrap().spent("group:team-a"), 20);
    for (event, grant) in events.iter().zip(["local", "cloud"]) {
        assert_eq!(event.subject_id.as_deref(), Some("agent-id"));
        assert_eq!(event.group_id.as_deref(), Some("team-a"));
        assert_eq!(event.run_id.as_deref(), Some("run-oidc"));
        assert_eq!(event.step_id.as_deref(), Some(grant));
        assert_eq!(
            event.session_id.as_deref(),
            Some(format!("member-{grant}").as_str())
        );
    }
    let sent = upstream.received_requests().await.unwrap();
    assert_eq!(
        sent[0].headers["x-inferflux-client-request-id"],
        events[0].request_id
    );
    assert_eq!(sent[0].headers["x-inferflux-session-id"], "member-local");
}

#[tokio::test]
async fn group_grants_and_delegated_keys_share_budget_alerts_and_authority() {
    use tower::ServiceExt;
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };
    let directory = tempfile::tempdir().unwrap();
    let authority = Authority::start().await;
    for (token, sub, groups) in [
        ("member-access", "member-group-only", json!(["engineering"])),
        ("admin-access", "admin-id", json!([])),
    ] {
        authority.state.lock().unwrap().tokens.insert(token.into(),json!({"active":true,"iss":authority.config.issuer,"aud":"sandhi","sub":sub,"groups":groups,"exp":unix_now()+300,"token_type":"Bearer"}));
    }
    let mut document = serde_json::to_value(&authority.config).unwrap();
    document["group_claim"] = json!("groups");
    document["allow_delegated_keys"] = json!(true);
    document["groups"] = json!({"engineering":{"grants":{"cloud":{"upstream":"openai:subscription","models":["allowed"],"group":"engineering","budget_scope":"group:engineering","rate_limit_per_min":20}}}});
    let config: Config = serde_json::from_value(document).expect("group-based configuration");
    let upstream = MockServer::start().await;
    Mock::given(method("POST")).and(path("/chat/completions")).respond_with(ResponseTemplate::new(200).set_body_json(json!({"id":"fixture","model":"allowed","choices":[{"index":0,"message":{"role":"assistant","content":"done"},"finish_reason":"stop"}],"usage":{"prompt_tokens":50,"completion_tokens":35,"total_tokens":85}}))).expect(2).mount(&upstream).await;
    let mut state = ProxyState::new(
        sandhi_core::KeyStore::new(),
        crate::ProxyLedger::durable(directory.path().join("original.db").to_str().unwrap(), 1)
            .unwrap(),
        Arc::new(sandhi_core::InMemorySink::new()),
        HashMap::from([(
            "openai:subscription".into(),
            sandhi_providers::ProviderRuntime::new().openai_compat(
                "openai",
                upstream.uri(),
                "upstream-only",
                HeaderMap::new(),
                Some(0),
                None,
                None,
                None,
            ),
        )]),
        None,
    );
    state.oidc = Some(Arc::new(Oidc::new(config).await.unwrap()));
    state.vkeys = Some(Arc::new(
        sandhi_store::VirtualKeyStore::in_memory().unwrap(),
    ));
    let alert_store = Arc::new(sandhi_store::AlertStore::in_memory().unwrap());
    state.alerts = Some(Arc::new(Mutex::new(crate::rehydrate_alerts(
        alert_store.as_ref(),
    ))));
    state.alert_store = Some(alert_store);
    let state = Arc::new(state);
    let app = crate::build_app(state.clone());
    let req = |route: &str, token: &str, body: Value| {
        axum::http::Request::builder()
            .method("POST")
            .uri(route)
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .unwrap()
    };
    let budget = json!({"scope":"group:engineering","limits":{"total":{"limit_tokens":100,"policy":"warn"}},"alert_thresholds":[80]});
    assert_eq!(
        app.clone()
            .oneshot(req("/admin/budget", "member-access", budget.clone()))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        app.clone()
            .oneshot(req("/admin/budget", "admin-access", budget))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let minted = app
        .clone()
        .oneshot(req(
            "/auth/keys",
            "member-access",
            json!({"grant":"cloud","models":["allowed"]}),
        ))
        .await
        .unwrap();
    assert_eq!(minted.status(), StatusCode::CREATED);
    let minted: Value = serde_json::from_slice(
        &axum::body::to_bytes(minted.into_body(), 8192)
            .await
            .unwrap(),
    )
    .unwrap();
    let key = minted["virtual_key"].as_str().unwrap();
    let body = json!({"model":"allowed","messages":[{"role":"user","content":"hello"}]});
    for token in ["member-access", key] {
        let response = app
            .clone()
            .oneshot(req("/v1/chat/completions", token, body.clone()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap();
    }
    assert_eq!(state.ledger.lock().unwrap().spent("group:engineering"), 170);
    {
        let registry = state.alerts.as_ref().unwrap().lock().unwrap();
        let rule = registry
            .rules()
            .iter()
            .find(|r| r.scope == "group:engineering")
            .unwrap();
        assert!(registry
            .last_fired_at("group:engineering", &rule.id)
            .is_some());
    }
    // Both credentials consume the same group cap; a new key is not a fresh budget.
    assert_eq!(
        app.clone()
            .oneshot(req(
                "/admin/budget",
                "admin-access",
                json!({"scope":"group:engineering","limits":{"total":{"limit_tokens":100,"policy":"block"}}})
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    for token in ["member-access", key] {
        assert_eq!(
            app.clone()
                .oneshot(req("/v1/chat/completions", token, body.clone()))
                .await
                .unwrap()
                .status(),
            StatusCode::TOO_MANY_REQUESTS
        );
    }
    assert_eq!(
        app.clone()
            .oneshot(req("/auth/keys", key, json!({"grant":"cloud"})))
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        app.clone()
            .oneshot(req(
                "/admin/budget",
                key,
                json!({"scope":"x","limits":{"total":{"limit_tokens":1,"policy":"block"}}})
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let overbroad = app
        .clone()
        .oneshot(req(
            "/auth/keys",
            "member-access",
            json!({"grant":"cloud","models":["forbidden"]}),
        ))
        .await
        .unwrap();
    assert_eq!(overbroad.status(), StatusCode::FORBIDDEN);
    authority
        .state
        .lock()
        .unwrap()
        .tokens
        .get_mut("member-access")
        .unwrap()["groups"] = json!([]);
    assert_eq!(
        app.clone()
            .oneshot(req("/auth/keys", "member-access", json!({"grant":"cloud"})))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    // Explicit local revocation immediately denies the delegated credential.
    state
        .vkeys
        .as_ref()
        .unwrap()
        .revoke(minted["id"].as_str().unwrap())
        .unwrap();
    assert_eq!(
        app.oneshot(req("/v1/chat/completions", key, body))
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn delegated_keys_use_configured_model_spelling_for_budgets() {
    use tower::ServiceExt;
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };

    let authority = Authority::start().await;
    authority.state.lock().unwrap().tokens.insert(
        "member-access".into(),
        json!({"active":true,"iss":authority.config.issuer,"aud":"sandhi","sub":"agent-id","groups":[],"exp":unix_now()+300,"token_type":"Bearer"}),
    );
    let mut document = serde_json::to_value(&authority.config).unwrap();
    document["allow_delegated_keys"] = json!(true);
    document["subjects"]["agent-id"]["grants"]["local"] = json!({
        "upstream": "openai:subscription",
        "models": ["Agent"],
        "group": "engineering",
        "model_budget_scope": "coding/{model}",
        "rate_limit_per_min": 20
    });
    let config: Config = serde_json::from_value(document).expect("model-based configuration");
    config.validate().unwrap();
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id":"fixture","model":"Agent",
            "choices":[{"index":0,"message":{"role":"assistant","content":"done"},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":50,"completion_tokens":35,"total_tokens":85}
        })))
        .expect(1)
        .mount(&upstream)
        .await;
    let directory = tempfile::tempdir().unwrap();
    let sink = Arc::new(sandhi_core::InMemorySink::new());
    let mut state = ProxyState::new(
        sandhi_core::KeyStore::new(),
        crate::ProxyLedger::durable(directory.path().join("usage.db").to_str().unwrap(), 1)
            .unwrap(),
        sink,
        HashMap::from([(
            "openai:subscription".into(),
            sandhi_providers::ProviderRuntime::new().openai_compat(
                "openai",
                upstream.uri(),
                "upstream-only",
                HeaderMap::new(),
                Some(0),
                None,
                None,
                None,
            ),
        )]),
        None,
    );
    state
        .ledger
        .lock()
        .unwrap()
        .set_budget(
            "coding/Agent",
            Some(85),
            sandhi_core::Window::Total,
            sandhi_core::Policy::Block,
        )
        .unwrap();
    state.oidc = Some(Arc::new(Oidc::new(config).await.unwrap()));
    state.vkeys = Some(Arc::new(
        sandhi_store::VirtualKeyStore::in_memory().unwrap(),
    ));
    let state = Arc::new(state);
    let app = crate::build_app(state.clone());
    let request = |route: &str, token: &str, body: Value| {
        axum::http::Request::builder()
            .method("POST")
            .uri(route)
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .unwrap()
    };
    let body =
        json!({"model":"aGeNt","max_tokens":35,"messages":[{"role":"user","content":"hello"}]});
    let direct = app
        .clone()
        .oneshot(request(
            "/v1/chat/completions",
            "member-access",
            body.clone(),
        ))
        .await
        .unwrap();
    assert_eq!(direct.status(), StatusCode::OK);
    axum::body::to_bytes(direct.into_body(), 8192)
        .await
        .unwrap();

    let minted = app
        .clone()
        .oneshot(request(
            "/auth/keys",
            "member-access",
            json!({"grant":"local","models":["AGENT"],"ttl_seconds":60}),
        ))
        .await
        .unwrap();
    assert_eq!(minted.status(), StatusCode::CREATED);
    let minted: Value = serde_json::from_slice(
        &axum::body::to_bytes(minted.into_body(), 8192)
            .await
            .unwrap(),
    )
    .unwrap();
    let key = minted["virtual_key"].as_str().unwrap();
    let delegated = app
        .oneshot(request("/v1/chat/completions", key, body))
        .await
        .unwrap();
    assert_eq!(delegated.status(), StatusCode::TOO_MANY_REQUESTS);
    axum::body::to_bytes(delegated.into_body(), 8192)
        .await
        .unwrap();

    {
        let ledger = state.ledger.lock().unwrap();
        assert_eq!(ledger.spent("coding/Agent"), 85);
        assert_eq!(ledger.spent("coding/AGENT"), 0);
    }
    assert_eq!(
        upstream.received_requests().await.unwrap().len(),
        1,
        "the delegated call must be refused by the same model budget"
    );
}

#[test]
fn group_claims_are_strict_and_conflicting_policy_does_not_escalate() {
    let mut oidc = offline_oidc();
    oidc.config.group_claim = Some("groups".into());
    let mut claims = json!({"active":true,"iss":oidc.config.issuer,"aud":"sandhi","sub":"user","exp":unix_now()+600,"token_type":"Bearer"});
    for invalid in [
        json!("admins"),
        json!([true]),
        json!([""]),
        json!(vec!["g"; 129]),
    ] {
        claims["groups"] = invalid;
        assert!(oidc.introspection_identity(&claims).is_none());
    }
    let grant = oidc.config.subjects["agent-id"].grants["local"].clone();
    let mut other = grant.clone();
    other.upstream = "other:provider".into();
    oidc.config.groups.insert(
        "one".into(),
        Binding {
            grants: HashMap::from([("same".into(), grant)]),
            ..Default::default()
        },
    );
    oidc.config.groups.insert(
        "two".into(),
        Binding {
            grants: HashMap::from([("same".into(), other)]),
            role: Some(Role::Admin),
            ..Default::default()
        },
    );
    assert!(oidc
        .config
        .grant_groups("user", &["one".into(), "two".into()], Some("same"))
        .is_none());
    assert!(!oidc
        .config
        .permits_groups("user", &["one".into(), "two".into()], Permission::Admin));
}

#[tokio::test]
async fn delegated_keys_bind_issuer_subject_expiry_policy_and_rate_identity() {
    let mut oidc = offline_oidc();
    oidc.config.allow_delegated_keys = true;
    let store = Arc::new(sandhi_store::VirtualKeyStore::in_memory().unwrap());
    let mut state = ProxyState::new(
        sandhi_core::KeyStore::new(),
        crate::ProxyLedger::in_memory(),
        Arc::new(sandhi_core::InMemorySink::new()),
        HashMap::new(),
        None,
    );
    state.vkeys = Some(store.clone());
    let mint = |issuer: &str, subject: &str, expires: i64| {
        let record = sandhi_store::MintRequest {
            subject_id: Some("agent-id".into()),
            group_id: Some("team-a".into()),
            upstream_ref: "inferflux:local".into(),
            models: vec!["qwen3-coder-30b".into()],
            budget_scope: None,
            model_budget_scope: None,
            expires_at: Some("2090-01-01T00:00:00Z".into()),
            rate_limit_per_min: Some(1),
        };
        store
            .mint_delegated(
                record,
                &serde_json::to_string(&Delegation {
                    issuer: issuer.into(),
                    identity: Identity {
                        groups_known: false,
                        subject: subject.into(),
                        groups: vec![],
                        expires_at: expires,
                    },
                    grant: "local".into(),
                    subject_key: false,
                })
                .unwrap(),
            )
            .unwrap()
    };
    let headers = |token: &str| {
        let mut h = HeaderMap::new();
        h.insert("authorization", format!("Bearer {token}").parse().unwrap());
        h
    };
    for (issuer, subject, expires) in [
        ("https://wrong-issuer", "agent-id", unix_now() + 60),
        (
            oidc.config.issuer.as_str(),
            "other-subject",
            unix_now() + 60,
        ),
        (oidc.config.issuer.as_str(), "agent-id", unix_now() - 1),
    ] {
        let minted = mint(issuer, subject, expires);
        assert!(oidc
            .delegated_key(&state, &minted.secret, &headers(&minted.secret))
            .await
            .is_err());
    }
    let first = mint(&oidc.config.issuer, "agent-id", unix_now() + 60);
    let second = mint(&oidc.config.issuer, "agent-id", unix_now() + 60);
    let (one, rate_one) = oidc
        .delegated_key(&state, &first.secret, &headers(&first.secret))
        .await
        .unwrap();
    let (two, rate_two) = oidc
        .delegated_key(&state, &second.secret, &headers(&second.secret))
        .await
        .unwrap();
    assert_eq!(one.id, first.record.id);
    assert_eq!(two.id, second.record.id);
    assert_ne!(one.id, two.id);
    assert_eq!(rate_one, rate_two);
    assert_eq!(crate::budget_scope(&one), crate::budget_scope(&two));
    assert_eq!(
        state.rate_limiter.check(&rate_one, Some(1)),
        crate::ratelimit::Decision::Allowed
    );
    assert!(matches!(
        state.rate_limiter.check(&rate_two, Some(1)),
        crate::ratelimit::Decision::Limited { .. }
    ));
    oidc.config.subjects.remove("agent-id");
    assert!(oidc
        .delegated_key(&state, &first.secret, &headers(&first.secret))
        .await
        .is_err());
}

#[tokio::test]
async fn group_userinfo_is_bound_to_introspected_subject() {
    let authority = Authority::start().await;
    authority.state.lock().unwrap().tokens.insert("access".into(),json!({"active":true,"iss":authority.config.issuer,"aud":"sandhi","sub":"person","exp":unix_now()+60,"token_type":"Bearer","userinfo_groups":["engineering"]}));
    let mut config = serde_json::to_value(&authority.config).unwrap();
    config["group_claim"] = json!("sandhi_groups");
    config["group_source"] = json!("userinfo");
    let oidc = Oidc::new(serde_json::from_value(config).expect("userinfo group source"))
        .await
        .unwrap();
    let identity = oidc.bearer_identity("access").await.ok().unwrap();
    assert_eq!(identity.subject, "person");
    assert_eq!(identity.groups, vec!["engineering"]);
    authority
        .state
        .lock()
        .unwrap()
        .tokens
        .get_mut("access")
        .unwrap()["userinfo_sub"] = json!("different-person");
    assert!(oidc.bearer_identity("access").await.is_err());
}

async fn idp_userinfo(State(state): State<Arc<Mutex<IdpState>>>, headers: HeaderMap) -> Response {
    let token = headers
        .get("authorization")
        .unwrap()
        .to_str()
        .unwrap()
        .strip_prefix("Bearer ")
        .unwrap();
    let state = state.lock().unwrap();
    let data = &state.tokens[token];
    Json(json!({"sub":data.get("userinfo_sub").unwrap_or(&data["sub"]),"sandhi_groups":data["userinfo_groups"]})).into_response()
}

#[tokio::test]
async fn long_lived_keys_require_subject_policy_and_survive_restart_revocation() {
    use tower::ServiceExt;
    let authority = Authority::start().await;
    for (token, subject) in [("user-access", "agent-id"), ("group-access", "group-only")] {
        authority.state.lock().unwrap().tokens.insert(
            token.into(),
            json!({
                "active":true,"iss":authority.config.issuer,"aud":"sandhi","sub":subject,
                "groups":["engineering"],"exp":unix_now()+60,"token_type":"Bearer"
            }),
        );
    }
    let mut document = serde_json::to_value(&authority.config).unwrap();
    document["allow_delegated_keys"] = json!(true);
    document["max_subject_key_ttl_seconds"] = json!(86400);
    document["group_claim"] = json!("groups");
    document["groups"] = json!({"engineering":{"grants":{"cloud":{
        "upstream":"openai:subscription","models":["allowed"]
    }}}});
    let config: Config = serde_json::from_value(document).expect("long-lived key configuration");
    assert!(config.validate().is_ok());
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("keys.db");
    let store = Arc::new(sandhi_store::VirtualKeyStore::open(database.to_str().unwrap()).unwrap());
    let mut state = ProxyState::new(
        sandhi_core::KeyStore::new(),
        crate::ProxyLedger::in_memory(),
        Arc::new(sandhi_core::InMemorySink::new()),
        HashMap::new(),
        None,
    );
    state.vkeys = Some(store.clone());
    state.oidc = Some(Arc::new(Oidc::new(config.clone()).await.unwrap()));
    let state = Arc::new(state);
    let app = crate::build_app(state.clone());
    let request = |token: &str, body: Value| {
        axum::http::Request::builder()
            .method("POST")
            .uri("/auth/keys")
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .unwrap()
    };
    for (token, body, expected) in [
        (
            "group-access",
            json!({"grant":"cloud","ttl_seconds":3600}),
            StatusCode::FORBIDDEN,
        ),
        (
            "user-access",
            json!({"grant":"local","ttl_seconds":86401}),
            StatusCode::FORBIDDEN,
        ),
        (
            "user-access",
            json!({"grant":"local","ttl_seconds":0}),
            StatusCode::BAD_REQUEST,
        ),
        (
            "user-access",
            json!({"grant":"local","ttl_seconds":true}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "user-access",
            json!({"grant":"local","ttl_seconds":3600,"models":["forbidden"]}),
            StatusCode::FORBIDDEN,
        ),
    ] {
        assert_eq!(
            app.clone()
                .oneshot(request(token, body))
                .await
                .unwrap()
                .status(),
            expected
        );
    }
    let response = app
        .clone()
        .oneshot(request(
            "user-access",
            json!({"grant":"local","ttl_seconds":3600}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    assert!(response.headers()["cache-control"]
        .to_str()
        .unwrap()
        .contains("no-store"));
    let minted: Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap(),
    )
    .unwrap();
    let key = minted["virtual_key"].as_str().unwrap();
    let expires = time::OffsetDateTime::parse(
        minted["expires_at"].as_str().unwrap(),
        &time::format_description::well_known::Rfc3339,
    )
    .unwrap()
    .unix_timestamp();
    assert!(expires > unix_now() + 3500); // intentionally outlives the login token
    let mut headers = HeaderMap::new();
    headers.insert("authorization", format!("Bearer {key}").parse().unwrap());
    assert_eq!(
        app.oneshot(request(key, json!({"grant":"local"})))
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    drop(state);
    drop(store);
    // Reopen persisted hashes and identity bindings; no access token is needed.
    let store = Arc::new(sandhi_store::VirtualKeyStore::open(database.to_str().unwrap()).unwrap());
    let mut state = ProxyState::new(
        sandhi_core::KeyStore::new(),
        crate::ProxyLedger::in_memory(),
        Arc::new(sandhi_core::InMemorySink::new()),
        HashMap::new(),
        None,
    );
    state.vkeys = Some(store.clone());
    let mut oidc = Oidc::new(config.clone()).await.unwrap();
    let (resolved, rate) = oidc.delegated_key(&state, key, &headers).await.unwrap();
    let direct = config.grant("agent-id", Some("local")).unwrap();
    assert_eq!(resolved.subject_id.as_deref(), Some("agent-id"));
    assert_eq!(rate, direct.id);
    assert_eq!(crate::budget_scope(&resolved), crate::budget_scope(&direct));
    oidc.config.subjects.remove("agent-id");
    assert_eq!(
        oidc.delegated_key(&state, key, &headers).await.unwrap_err(),
        StatusCode::FORBIDDEN
    );
    oidc.config = config.clone();
    let mut disabled = serde_json::to_value(&config).unwrap();
    disabled["max_subject_key_ttl_seconds"] = json!(0);
    oidc.config = serde_json::from_value(disabled).unwrap();
    assert_eq!(
        oidc.delegated_key(&state, key, &headers).await.unwrap_err(),
        StatusCode::FORBIDDEN
    );
    oidc.config = config;
    store.revoke(minted["id"].as_str().unwrap()).unwrap();
    assert_eq!(
        oidc.delegated_key(&state, key, &headers).await.unwrap_err(),
        StatusCode::UNAUTHORIZED
    );
}

#[test]
fn subject_key_lifetimes_are_explicit_and_bounded() {
    for ttl in [0, 120, 86400, 31536000, 31536001] {
        let mut document = serde_json::to_value(config()).unwrap();
        document["max_subject_key_ttl_seconds"] = json!(ttl);
        let config: Config =
            serde_json::from_value(document).expect("subject key lifetime setting");
        assert_eq!(config.validate().is_ok(), ttl <= 31536000);
    }
}

async fn idp_agent_gate(
    State(state): State<Arc<Mutex<IdpState>>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let required = state.lock().unwrap().required_user_agent.clone();
    if required.as_deref().is_some_and(|expected| {
        request
            .headers()
            .get("user-agent")
            .and_then(|v| v.to_str().ok())
            != Some(expected)
    }) {
        return StatusCode::FORBIDDEN.into_response();
    }
    next.run(request).await
}

#[tokio::test]
async fn oidc_identifies_itself_on_every_authority_request() {
    let authority = Authority::start().await;
    {
        let mut state = authority.state.lock().unwrap();
        state.required_user_agent = Some(format!("sandhi-oidc/{}", env!("CARGO_PKG_VERSION")));
        state.tokens.insert(
            "access".into(),
            json!({"active":true,"iss":authority.config.issuer,
            "aud":"sandhi","sub":"person","exp":unix_now()+300,"token_type":"Bearer",
            "userinfo_groups":["engineering"]}),
        );
    }
    let mut config = authority.config.clone();
    config.group_claim = Some("sandhi_groups".into());
    config.group_source = GroupSource::Userinfo;
    let oidc = Oidc::new(config)
        .await
        .expect("discovery and JWKS identify the client");
    let identity = oidc
        .bearer_identity("access")
        .await
        .expect("introspection and UserInfo identify the client");
    assert_eq!(identity.subject, "person");
    assert_eq!(identity.groups, vec!["engineering"]);
}

#[tokio::test]
async fn policy_receives_only_verified_directory_context() {
    let authority = Authority::start().await;
    authority.state.lock().unwrap().tokens.insert(
        "access".into(),
        json!({
            "active":true,"iss":authority.config.issuer,"aud":"sandhi","sub":"person",
            "exp":unix_now()+300,"token_type":"Bearer","userinfo_groups":["engineering"]
        }),
    );
    let mut config = authority.config.clone();
    config.group_claim = Some("sandhi_groups".into());
    config.group_source = GroupSource::Userinfo;
    config.groups.insert(
        "engineering".into(),
        Binding {
            role: Some(Role::Viewer),
            ..Default::default()
        },
    );
    config.subjects.insert(
        "person".into(),
        Binding {
            role: Some(Role::Operator),
            ..Default::default()
        },
    );
    let oidc = Oidc::new(config).await.unwrap();
    let identity = oidc
        .bearer_identity("access")
        .await
        .expect("verified access");
    let context = oidc.policy_identity(&identity, true);
    assert_eq!(context.groups, vec!["engineering"]);
    assert_eq!(context.roles, vec!["operator", "viewer"]);
    assert!(context.directory_known);
    let durable = oidc.policy_identity(&identity, false);
    assert!(durable.groups.is_empty() && durable.roles.is_empty() && !durable.directory_known);
    assert_eq!(durable.subject, context.subject);
}

#[test]
fn policy_missing_group_claim_is_unknown_not_empty_membership() {
    let mut oidc = offline_oidc();
    oidc.config.group_claim = Some("groups".into());
    let mut value = json!({"active":true,"iss":oidc.config.issuer,"aud":"sandhi",
        "sub":"agent-id","exp":unix_now()+300,"token_type":"Bearer","groups":[]});
    let explicit = oidc.introspection_identity(&value).unwrap();
    assert!(oidc.policy_identity(&explicit, true).directory_known);
    value.as_object_mut().unwrap().remove("groups");
    let missing = oidc.introspection_identity(&value).unwrap();
    assert!(!oidc.policy_identity(&missing, true).directory_known);
}

/// `Oidc::new` builds the OIDC HTTP client itself. Read the first ClientHello it sends.
#[tokio::test]
async fn oidc_client_offers_the_hybrid_post_quantum_group_first() {
    use crate::client_hello::{assert_hybrid_first, offered_key_shares};

    let (address, offered) = offered_key_shares().await;
    let mut c = config();
    c.issuer = format!("https://{address}/oidc");
    // The listener closes without a handshake, so discovery fails. The offer is what is
    // under test.
    let (connected, offered) = tokio::join!(
        Oidc::new(c),
        tokio::time::timeout(std::time::Duration::from_secs(10), offered)
    );
    assert!(connected.is_err());
    assert_hybrid_first(&offered.expect("the OIDC client must send a ClientHello"));
}
