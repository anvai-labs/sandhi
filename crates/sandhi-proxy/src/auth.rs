//! TD-0029: one OIDC identity boundary for dashboard and agent access.
use crate::{access::constant_time_eq, ProxyState};
use axum::{
    extract::{Query, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Redirect, Response},
    Json,
};
use openidconnect::{
    core::{CoreClient, CoreJsonWebKeySet, CoreProviderMetadata, CoreResponseType},
    AccessTokenHash, AuthenticationFlow, AuthorizationCode, ClientId, ClientSecret, CsrfToken,
    EndpointMaybeSet, EndpointNotSet, EndpointSet, IssuerUrl, Nonce, OAuth2TokenResponse,
    PkceCodeChallenge, PkceCodeVerifier, RedirectUrl, Scope, TokenResponse,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const LOGIN_COOKIE: &str = "__Host-sandhi-login";
const SESSION_COOKIE: &str = "__Host-sandhi-session";
const MAX_LOGINS: usize = 1024;
const MAX_SESSIONS: usize = 4096;
const MAX_TOKEN_BYTES: usize = 16384;
const MAX_RESPONSE_BYTES: usize = 262144;
const LOGIN_TTL: Duration = Duration::from_secs(300);
const SESSION_TTL: i64 = 3600;

/// Inbound client authentication; provider credentials remain server-owned in every mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthMode {
    None,
    Tokens,
    Oidc,
}

impl AuthMode {
    /// Explicit authentication errors never fall back to the shared starter.
    pub fn select(value: Option<&str>, oidc_configured: bool) -> Result<Self, &'static str> {
        match (value, oidc_configured) {
            (None, false) | (Some("none"), false) => Ok(Self::None),
            (None, true) | (Some("oidc"), true) => Ok(Self::Oidc),
            (Some("tokens"), _) => Ok(Self::Tokens),
            (Some("none"), true) => Err("SANDHI_AUTH_MODE=none conflicts with SANDHI_OIDC_CONFIG"),
            (Some("oidc"), false) => Err("OIDC mode requires SANDHI_OIDC_CONFIG"),
            _ => Err("SANDHI_AUTH_MODE must be none, tokens or oidc"),
        }
    }
}
type Client = CoreClient<
    EndpointSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointMaybeSet,
    EndpointMaybeSet,
>;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    Read,
    Operate,
    Admin,
    Diagnostics,
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Viewer,
    Operator,
    Admin,
}
impl Role {
    fn permits(self, p: Permission) -> bool {
        match self {
            Self::Admin => true,
            Self::Operator => matches!(p, Permission::Read | Permission::Operate),
            Self::Viewer => p == Permission::Read,
        }
    }
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    pub upstream: String,
    pub models: Vec<String>,
    pub group: Option<String>,
    pub budget_scope: Option<String>,
    /// Optional template that derives a front budget scope from the selected
    /// logical model. The template must contain exactly one `{model}` token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_budget_scope: Option<String>,
    pub rate_limit_per_min: Option<u32>,
}
#[derive(Clone, Debug, Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub role: Option<Role>,
    #[serde(default)]
    pub allow_diagnostics: bool,
    #[serde(default)]
    pub grants: HashMap<String, Grant>,
}
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GroupSource {
    #[default]
    Introspection,
    Userinfo,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub issuer: String,
    pub client_id: String,
    /// Access-token resource audience; omission preserves the OAuth client audience.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_access_token_audience"
    )]
    pub access_token_audience: Option<String>,
    pub redirect_url: String,
    pub ca_file: Option<PathBuf>,
    pub client_secret_env: Option<String>,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub subjects: HashMap<String, Binding>,
    #[serde(default)]
    pub groups: HashMap<String, Binding>,
    pub group_claim: Option<String>,
    #[serde(default)]
    pub group_source: GroupSource,
    #[serde(default)]
    pub allow_delegated_keys: bool,
    /// Zero disables durable subject keys. Group-derived delegation stays short-lived.
    #[serde(default)]
    pub max_subject_key_ttl_seconds: u32,
}

fn deserialize_access_token_audience<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    // Only omission selects the legacy default; an explicit null is not an audience.
    String::deserialize(deserializer).map(Some)
}

impl Config {
    pub fn validate(&self) -> Result<(), String> {
        if self.access_token_audience.as_ref().is_some_and(|audience| {
            audience.is_empty()
                || audience.len() > 512
                || audience
                    .chars()
                    .any(|c| c.is_whitespace() || c.is_control() || c == '*')
        }) {
            return Err("access_token_audience must be an exact nonblank string of at most 512 bytes without whitespace, controls or wildcards".into());
        }
        if self.max_subject_key_ttl_seconds > 31_536_000 {
            return Err("subject key lifetime must not exceed one year".into());
        }
        let issuer = secure_url(&self.issuer)?;
        let redirect = secure_url(&self.redirect_url)?;
        if issuer.query().is_some()
            || issuer.fragment().is_some()
            || self.client_id.trim().is_empty()
            || redirect.path() != "/auth/callback"
            || redirect.query().is_some()
            || redirect.fragment().is_some()
        {
            return Err("invalid OIDC issuer, client ID or exact /auth/callback URL".into());
        }
        if !self.groups.is_empty()
            && self.group_claim.as_deref().is_none_or(|v| {
                v.is_empty() || v.len() > 128 || ["sub", "iss", "aud", "exp", "active"].contains(&v)
            })
        {
            return Err("group policies require an explicit non-reserved group claim".into());
        }
        for (subject, binding) in self.subjects.iter().chain(self.groups.iter()) {
            if subject.is_empty()
                || (binding.role.is_none()
                    && binding.grants.is_empty()
                    && !binding.allow_diagnostics)
            {
                return Err("each nonempty OIDC subject needs a role, inference grant or diagnostics permission".into());
            }
            for (name, g) in &binding.grants {
                if name.is_empty()
                    || name.len() > 128
                    || !name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
                    || g.upstream.is_empty()
                    || g.models.is_empty()
                    || g.models.iter().any(|m| m.trim().is_empty())
                {
                    return Err("inference grants need an unambiguous name, upstream and nonempty model allowlist".into());
                }
                // ADR-0015: `upstream:` is the gateway's reserved back-leg scope prefix. A grant
                // pointing its budget scope there would mint keys holding two leases on the same
                // scope per call and settling the same actual into it twice — exhausting the cap
                // at half. Config-authored scopes flow into both the live OIDC-derived key and
                // the durable subject-key mint, so this must fail at startup, not at request
                // time.
                if let Some(scope) = g
                    .budget_scope
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| s.starts_with("upstream:"))
                {
                    return Err(format!(
                        "grant '{name}' budget_scope '{scope}' uses the reserved 'upstream:' prefix: back-leg per-provider caps are gateway-managed, not per-grant (ADR-0015)"
                    ));
                }
                if let Some(template) = g.model_budget_scope.as_deref() {
                    let model_has_braces = g
                        .models
                        .iter()
                        .any(|model| model.contains('{') || model.contains('}'));
                    let model_shape = g.models.iter().all(|model| {
                        !model.is_empty()
                            && model.len() <= 512
                            && !model.chars().any(|c| c.is_whitespace() || c.is_control())
                    });
                    let bounded_model_count = g.models.len() <= 128;
                    let unique_model_identity = g.models.iter().enumerate().all(|(i, model)| {
                        g.models
                            .iter()
                            .skip(i + 1)
                            .all(|other| !model.eq_ignore_ascii_case(other))
                    });
                    let literal_parts = template.replace("{model}", "");
                    let valid_shape = !template.is_empty()
                        && template.len() <= 512
                        && template.matches("{model}").count() == 1
                        && !literal_parts.contains('{')
                        && !literal_parts.contains('}')
                        && literal_parts
                            .chars()
                            .all(|c| !c.is_whitespace() && !c.is_control())
                        && model_shape
                        && bounded_model_count
                        && unique_model_identity
                        && !model_has_braces
                        && g.models.iter().all(|model| {
                            let scope = template.replace("{model}", model);
                            !scope.is_empty()
                                && scope.len() <= 1024
                                && !scope.starts_with("upstream:")
                        });
                    if !valid_shape || template.starts_with("upstream:") {
                        return Err(format!(
                            "grant '{name}' model_budget_scope must contain exactly one {{model}} token, use no other braces or whitespace, stay bounded, and avoid the reserved 'upstream:' prefix"
                        ));
                    }
                }
            }
        }
        Ok(())
    }
    pub fn permits(&self, subject: &str, permission: Permission) -> bool {
        self.permits_groups(subject, &[], permission)
    }

    fn binding(&self, subject: &str, groups: &[String]) -> Option<Binding> {
        let mut result = self.subjects.get(subject).cloned().unwrap_or_default();
        for name in groups {
            if let Some(binding) = self.groups.get(name) {
                if let Some(role) = binding.role {
                    if result
                        .role
                        .is_none_or(|old| role_rank(role) > role_rank(old))
                    {
                        result.role = Some(role);
                    }
                }
                result.allow_diagnostics |= binding.allow_diagnostics;
                for (name, grant) in &binding.grants {
                    if let Some(old) = result.grants.get(name) {
                        // Ambiguous policy is denied, never resolved by group order.
                        if serde_json::to_value(old).ok()? != serde_json::to_value(grant).ok()? {
                            return None;
                        }
                    }
                    result.grants.insert(name.clone(), grant.clone());
                }
            }
        }
        Some(result)
    }

    fn permits_groups(&self, subject: &str, groups: &[String], permission: Permission) -> bool {
        self.binding(subject, groups).is_some_and(|b| {
            b.role.is_some_and(|r| r.permits(permission))
                || (permission == Permission::Diagnostics && b.allow_diagnostics)
        })
    }

    #[cfg(test)]
    fn grant(&self, subject: &str, selector: Option<&str>) -> Option<sandhi_core::VirtualKey> {
        self.grant_groups(subject, &[], selector)
    }

    fn grant_groups(
        &self,
        subject: &str,
        groups: &[String],
        selector: Option<&str>,
    ) -> Option<sandhi_core::VirtualKey> {
        let binding = self.binding(subject, groups)?;
        let grants = &binding.grants;
        let (name, g) = match selector {
            Some(name) => (name, grants.get(name)?),
            None if grants.len() == 1 => {
                let (n, g) = grants.iter().next()?;
                (n.as_str(), g)
            }
            _ => return None,
        };
        // One derivation reused by attribution, rate limits, budgets and sessions. Never a bearer secret.
        let identity = serde_json::to_string(&(&self.issuer, subject, name)).ok()?;
        Some(sandhi_core::VirtualKey {
            id: format!("oidc_{}", sandhi_store::hash_secret(&identity)),
            subject_id: Some(subject.into()),
            group_id: g.group.clone(),
            upstream_ref: g.upstream.clone(),
            models: Some(g.models.clone()),
            budget_scope: g.budget_scope.clone(),
            model_budget_scope: g.model_budget_scope.clone(),
            rate_limit_per_min: g.rate_limit_per_min,
            expires_at: None,
        })
    }
}
fn role_rank(role: Role) -> u8 {
    match role {
        Role::Viewer => 1,
        Role::Operator => 2,
        Role::Admin => 3,
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    #[serde(default)]
    groups_known: bool,
    subject: String,
    groups: Vec<String>,
    expires_at: i64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Delegation {
    issuer: String,
    identity: Identity,
    grant: String,
    #[serde(default)]
    subject_key: bool,
}

fn secure_url(raw: &str) -> Result<reqwest::Url, String> {
    let u = reqwest::Url::parse(raw).map_err(|_| "invalid OIDC URL")?;
    if u.scheme() != "https"
        || u.host_str().is_none()
        || !u.username().is_empty()
        || u.password().is_some()
    {
        return Err("OIDC URLs require HTTPS without embedded credentials".into());
    }
    Ok(u)
}
fn unix_now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}
fn random() -> String {
    CsrfToken::new_random().secret().to_owned()
}
fn digest(v: &str) -> String {
    sandhi_store::hash_secret(v)
}
fn failure(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error":message}))).into_response()
}
fn unauthorized() -> Response {
    failure(
        StatusCode::UNAUTHORIZED,
        "OIDC authentication required or invalid",
    )
}
fn unavailable() -> Response {
    failure(
        StatusCode::SERVICE_UNAVAILABLE,
        "OIDC authority unavailable",
    )
}

struct Pending {
    state: String,
    nonce: Nonce,
    verifier: PkceCodeVerifier,
    created: Instant,
}
#[derive(Clone)]
struct Session {
    subject: String,
    groups: Vec<String>,
    csrf: String,
    expires: i64,
}
struct Sessions {
    pending: HashMap<String, Pending>,
    active: HashMap<String, Session>,
}
impl Sessions {
    fn prune(&mut self) {
        self.pending.retain(|_, v| v.created.elapsed() < LOGIN_TTL);
        self.active.retain(|_, v| v.expires > unix_now());
    }
}
pub struct Oidc {
    pub config: Config,
    http: reqwest::Client,
    secret: Option<ClientSecret>,
    introspection_url: String,
    userinfo_url: Option<String>,
    introspection_client_auth: bool,
    sessions: Mutex<Sessions>,
    permits: tokio::sync::Semaphore,
}
impl<'a> openidconnect::AsyncHttpClient<'a> for Oidc {
    type Error = std::io::Error;
    type Future = std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<openidconnect::HttpResponse, std::io::Error>>
                + Send
                + 'a,
        >,
    >;
    fn call(&'a self, request: openidconnect::HttpRequest) -> Self::Future {
        Box::pin(self.fetch(request))
    }
}
impl Oidc {
    pub async fn from_file(path: &std::path::Path) -> Result<Self, String> {
        let data = std::fs::read(path).map_err(|_| "cannot read SANDHI_OIDC_CONFIG")?;
        let config: Config =
            serde_json::from_slice(&data).map_err(|_| "invalid SANDHI_OIDC_CONFIG JSON")?;
        Self::new(config).await
    }
    pub async fn new(config: Config) -> Result<Self, String> {
        config.validate()?;
        let builder = reqwest::Client::builder()
            .user_agent(concat!("sandhi-oidc/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            // One total deadline includes DNS, connection, TLS and response reads.
            // A shorter connection cap rejected valid macOS .local DNS resolution.
            .timeout(Duration::from_secs(10));
        // A named CA joins the platform trust; it does not replace it.
        let mut certificates: Vec<rustls::pki_types::CertificateDer<'static>> = Vec::new();
        if let Some(path) = &config.ca_file {
            use rustls::pki_types::pem::PemObject;
            let pem = std::fs::read(path).map_err(|_| "cannot read OIDC public CA")?;
            certificates = rustls::pki_types::CertificateDer::pem_slice_iter(&pem)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| "invalid OIDC public CA")?;
        }
        let secret = config
            .client_secret_env
            .as_ref()
            .map(|name| {
                std::env::var(name)
                    .ok()
                    .filter(|s| !s.is_empty())
                    .map(ClientSecret::new)
                    .ok_or("OIDC client secret environment variable missing")
            })
            .transpose()?;
        let mut result = Self {
            introspection_url: String::new(),
            userinfo_url: None,
            introspection_client_auth: false,
            config,
            http: {
                // Sandhi's TLS configuration (see `sandhi_providers::tls`).
                let tls = sandhi_providers::tls::client_config(
                    sandhi_providers::tls::Trust::platform_and(&certificates),
                    &certificates,
                    None,
                )
                .map_err(|_| "cannot build OIDC HTTPS client")?;
                builder
                    .use_preconfigured_tls(tls)
                    .build()
                    .map_err(|_| "cannot build OIDC HTTPS client")?
            },
            secret,
            sessions: Mutex::new(Sessions {
                pending: HashMap::new(),
                active: HashMap::new(),
            }),
            permits: tokio::sync::Semaphore::new(16),
        };
        let (_, url, client_auth, userinfo) = result.discover().await?;
        result.userinfo_url = userinfo;
        result.introspection_url = url;
        result.introspection_client_auth = client_auth;
        Ok(result)
    }
    async fn fetch(
        &self,
        request: openidconnect::HttpRequest,
    ) -> Result<openidconnect::HttpResponse, std::io::Error> {
        use std::io::{Error, ErrorKind};
        let url = secure_url(&request.uri().to_string())
            .map_err(|_| Error::new(ErrorKind::InvalidInput, "unsafe OIDC endpoint"))?;
        let origin = secure_url(&self.config.issuer)
            .map_err(|_| Error::other("invalid issuer"))?
            .origin();
        if url.origin() != origin {
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                "OIDC endpoint outside issuer origin",
            ));
        }
        let (parts, body) = request.into_parts();
        let mut response = self
            .http
            .request(parts.method, url)
            .headers(parts.headers)
            .body(body)
            .send()
            .await
            .map_err(|error| {
                // Endpoint query strings can contain secrets even without URL userinfo.
                // Omit the URL as well as request headers and bodies from diagnostics.
                let error = error.without_url();
                tracing::warn!(?error, "OIDC authority request failed");
                Error::other("OIDC HTTP request failed")
            })?;
        if response.status().is_server_error() || response.status() == StatusCode::TOO_MANY_REQUESTS
        {
            return Err(Error::other("OIDC authority unavailable"));
        }
        let mut builder = axum::http::Response::builder().status(response.status());
        *builder
            .headers_mut()
            .ok_or_else(|| Error::other("invalid HTTP response"))? = response.headers().clone();
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| Error::other("OIDC response read failed"))?
        {
            if bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
                return Err(Error::other("OIDC response exceeds limit"));
            }
            bytes.extend_from_slice(&chunk);
        }
        builder
            .body(bytes)
            .map_err(|_| Error::other("invalid OIDC response"))
    }
    async fn discover(&self) -> Result<(Client, String, bool, Option<String>), String> {
        let issuer = IssuerUrl::new(self.config.issuer.clone()).map_err(|_| "invalid issuer")?;
        // Fetch once as JSON to validate extensions and same-origin endpoints before the library fetches JWKS.
        let endpoint = format!(
            "{}/.well-known/openid-configuration",
            self.config.issuer.trim_end_matches('/')
        );
        let request = axum::http::Request::builder()
            .uri(endpoint)
            .body(Vec::new())
            .map_err(|_| "invalid discovery request")?;
        let response = self
            .fetch(request)
            .await
            .map_err(|_| "OIDC discovery failed")?;
        if !response.status().is_success() {
            return Err("OIDC discovery rejected".into());
        }
        let metadata: Value =
            serde_json::from_slice(response.body()).map_err(|_| "invalid discovery JSON")?;
        let origin = secure_url(&self.config.issuer)?.origin();
        for name in [
            "authorization_endpoint",
            "token_endpoint",
            "jwks_uri",
            "introspection_endpoint",
        ] {
            let url = secure_url(metadata[name].as_str().ok_or("missing OIDC endpoint")?)?;
            if url.origin() != origin {
                return Err("OIDC endpoints must use issuer origin".into());
            }
        }
        let userinfo = if self.config.group_source == GroupSource::Userinfo {
            if self.config.group_claim.is_none() {
                return Err("userinfo groups require group_claim".into());
            }
            let endpoint = metadata["userinfo_endpoint"]
                .as_str()
                .ok_or("missing userinfo endpoint")?;
            if secure_url(endpoint)?.origin() != origin {
                return Err("userinfo endpoint must use issuer origin".into());
            }
            Some(endpoint.to_owned())
        } else {
            None
        };
        if !metadata["code_challenge_methods_supported"]
            .as_array()
            .is_some_and(|v| v.iter().any(|v| v == "S256"))
        {
            return Err("OIDC client requires advertised S256 PKCE".into());
        }
        let introspection = metadata["introspection_endpoint"]
            .as_str()
            .ok_or("missing introspection endpoint")?
            .to_owned();
        // RFC 8414 provides no default for introspection authentication.
        // Require an explicit advertised method, including public/no-auth access.
        let methods = metadata
            .get("introspection_endpoint_auth_methods_supported")
            .ok_or("missing introspection authentication methods")?
            .as_array()
            .filter(|methods| methods.iter().all(Value::is_string))
            .ok_or("invalid introspection authentication methods")?;
        let client_auth = if self.secret.is_some()
            && methods.iter().any(|method| method == "client_secret_basic")
        {
            true
        } else if methods.iter().any(|method| method == "none") {
            false
        } else {
            return Err("no supported introspection authentication method".into());
        };
        let metadata: CoreProviderMetadata =
            serde_json::from_value(metadata).map_err(|_| "invalid OIDC metadata")?;
        if metadata.issuer() != &issuer {
            return Err("discovery issuer mismatch".into());
        }
        let request = axum::http::Request::builder()
            .uri(metadata.jwks_uri().as_str())
            .body(Vec::new())
            .map_err(|_| "invalid JWKS URL")?;
        let response = self.fetch(request).await.map_err(|_| "JWKS fetch failed")?;
        if !response.status().is_success() {
            return Err("JWKS request rejected".into());
        }
        let jwks: CoreJsonWebKeySet =
            serde_json::from_slice(response.body()).map_err(|_| "invalid JWKS")?;
        let metadata = metadata.set_jwks(jwks);
        let client = CoreClient::from_provider_metadata(
            metadata,
            ClientId::new(self.config.client_id.clone()),
            self.secret.clone(),
        )
        .set_redirect_uri(
            RedirectUrl::new(self.config.redirect_url.clone())
                .map_err(|_| "invalid redirect URL")?,
        );
        Ok((client, introspection, client_auth, userinfo))
    }
    #[allow(clippy::result_large_err)] // Ready-to-return axum denial, same as other authorization gates.
    fn session(&self, headers: &HeaderMap) -> Result<Option<Session>, Response> {
        let Some(cookie) = cookie(headers, SESSION_COOKIE)? else {
            return Ok(None);
        };
        let mut sessions = self.sessions.lock().expect("OIDC sessions poisoned");
        sessions.prune();
        Ok(sessions.active.get(&digest(&cookie)).cloned())
    }
    #[allow(clippy::result_large_err)] // Ready-to-return axum denial; consistent with session().
    async fn bearer_identity(&self, token: &str) -> Result<Identity, Response> {
        if token.is_empty() || token.len() > MAX_TOKEN_BYTES {
            return Err(unauthorized());
        }
        let _permit = self.permits.try_acquire().map_err(|_| unavailable())?;
        let endpoint = &self.introspection_url;
        // OAuth client auth, not the caller's token, authenticates confidential introspection.
        let mut request = self.http.post(endpoint).form(&[
            ("token", token),
            ("token_type_hint", "access_token"),
            ("client_id", &self.config.client_id),
        ]);
        if self.introspection_client_auth {
            let secret = self.secret.as_ref().ok_or_else(unavailable)?;
            // RFC 6749 §2.3.1: encode each component before HTTP Basic encoding.
            let encode = |value: &str| {
                openidconnect::url::form_urlencoded::byte_serialize(value.as_bytes())
                    .collect::<String>()
            };
            request = request.basic_auth(
                encode(&self.config.client_id),
                Some(encode(secret.secret())),
            );
        }
        let request = request.build().map_err(|_| unavailable())?;
        let mut wire = axum::http::Request::builder()
            .method(request.method().clone())
            .uri(request.url().as_str());
        *wire.headers_mut().ok_or_else(unavailable)? = request.headers().clone();
        let body = request
            .body()
            .and_then(|b| b.as_bytes())
            .ok_or_else(unavailable)?
            .to_vec();
        let response = self
            .fetch(wire.body(body).map_err(|_| unavailable())?)
            .await
            .map_err(|_| unavailable())?;
        if !response.status().is_success() {
            // Kanidm's advertised no-auth endpoint also returns 400/401 for
            // malformed/invalid-signature caller tokens. With client auth, a 401
            // instead denotes a gateway credential/configuration failure.
            if !self.introspection_client_auth
                && matches!(
                    response.status(),
                    StatusCode::BAD_REQUEST | StatusCode::UNAUTHORIZED
                )
            {
                return Err(unauthorized());
            }
            return Err(unavailable());
        }
        let mut value: Value =
            serde_json::from_slice(response.body()).map_err(|_| unavailable())?;
        let subject = self
            .introspection_subject(&value)
            .ok_or_else(unauthorized)?;
        if self.config.group_source == GroupSource::Userinfo {
            let endpoint = self.userinfo_url.as_ref().ok_or_else(unavailable)?;
            let request = axum::http::Request::builder()
                .uri(endpoint)
                .header("authorization", format!("Bearer {token}"))
                .body(Vec::new())
                .map_err(|_| unauthorized())?;
            let response = self.fetch(request).await.map_err(|_| unavailable())?;
            if !response.status().is_success() {
                return Err(unavailable());
            }
            let info: Value = serde_json::from_slice(response.body()).map_err(|_| unavailable())?;
            if info["sub"].as_str() != Some(subject.as_str()) {
                return Err(unauthorized());
            }
            let claim = self.config.group_claim.as_ref().ok_or_else(unavailable)?;
            // Only the explicitly configured group claim crosses this boundary; the
            // validated issuer, subject, audience and expiry stay introspection-owned.
            value
                .as_object_mut()
                .ok_or_else(unauthorized)?
                .remove(claim);
            if let Some(groups) = info.get(claim) {
                value[claim] = groups.clone();
            }
        }
        self.introspection_identity(&value).ok_or_else(unauthorized)
    }
    fn introspection_identity(&self, value: &Value) -> Option<Identity> {
        let subject = self.introspection_subject(value)?;
        let mut groups = Vec::new();
        if let Some(claim) = &self.config.group_claim {
            if let Some(values) = value.get(claim) {
                let values = values.as_array()?;
                if values.len() > 128 {
                    return None;
                }
                for value in values {
                    let group = value.as_str()?;
                    if group.is_empty() || group.len() > 256 {
                        return None;
                    }
                    if !groups.iter().any(|g| g == group) {
                        groups.push(group.to_owned());
                    }
                }
            }
        }
        Some(Identity {
            groups_known: self
                .config
                .group_claim
                .as_ref()
                .is_some_and(|claim| value.get(claim).is_some()),
            subject,
            groups,
            expires_at: value["exp"].as_i64()?,
        })
    }
    fn introspection_subject(&self, v: &Value) -> Option<String> {
        let aud = &v["aud"];
        let expected_audience = self
            .config
            .access_token_audience
            .as_deref()
            .unwrap_or(&self.config.client_id);
        let audience = aud.as_str() == Some(expected_audience)
            || aud.as_array().is_some_and(|a| {
                a.iter().all(Value::is_string) && a.iter().any(|a| a == expected_audience)
            });
        let sub = v["sub"].as_str()?;
        if v["active"] != true
            || v["iss"].as_str() != Some(&self.config.issuer)
            || !audience
            || sub.is_empty()
            || v["exp"].as_i64()? <= unix_now()
            || !v["token_type"].as_str()?.eq_ignore_ascii_case("bearer")
            || (v.get("nbf").is_some() && v["nbf"].as_i64().is_none_or(|n| n > unix_now()))
        {
            return None;
        }
        Some(sub.into())
    }
    #[allow(clippy::result_large_err)] // Ready-to-return axum denial; consistent with session().
    async fn identity(&self, headers: &HeaderMap, mutation: bool) -> Result<Identity, Response> {
        let bearer = unique_header(headers, "authorization")?;
        let session = self.session(headers)?;
        if bearer.is_some() && cookie(headers, SESSION_COOKIE)?.is_some() {
            return Err(unauthorized());
        }
        if let Some(value) = bearer {
            let token = value.strip_prefix("Bearer ").ok_or_else(unauthorized)?;
            return self.bearer_identity(token).await;
        }
        let session = session.ok_or_else(unauthorized)?;
        if mutation {
            let origin = secure_url(&self.config.redirect_url)
                .map_err(|_| unavailable())?
                .origin()
                .ascii_serialization();
            if unique_header(headers, "origin")? != Some(origin.as_str())
                || !unique_header(headers, "x-sandhi-csrf")?
                    .is_some_and(|v| constant_time_eq(v.as_bytes(), session.csrf.as_bytes()))
            {
                return Err(failure(StatusCode::FORBIDDEN, "invalid session CSRF proof"));
            }
        }
        Ok(Identity {
            groups_known: false,
            subject: session.subject,
            groups: session.groups,
            expires_at: session.expires,
        })
    }
    #[allow(clippy::result_large_err)] // Ready-to-return axum denial; consistent with session().
    pub async fn authorize(
        &self,
        headers: &HeaderMap,
        permission: Permission,
        mutation: bool,
    ) -> Result<(), Response> {
        let subject = self.identity(headers, mutation).await?;
        if self
            .config
            .permits_groups(&subject.subject, &subject.groups, permission)
        {
            Ok(())
        } else {
            Err(failure(
                StatusCode::FORBIDDEN,
                "role does not permit this operation",
            ))
        }
    }
    #[allow(clippy::result_large_err)] // Ready-to-return axum denial; consistent with session().
    pub async fn inference(
        &self,
        token: &str,
        headers: &HeaderMap,
    ) -> Result<sandhi_core::VirtualKey, Response> {
        self.inference_with_identity(token, headers)
            .await
            .map(|(key, _)| key)
    }
    #[allow(clippy::result_large_err)] // Ready-to-return axum denial; consistent with inference().
    pub(crate) async fn inference_with_identity(
        &self,
        token: &str,
        headers: &HeaderMap,
    ) -> Result<(sandhi_core::VirtualKey, sandhi_core::policy::Identity), Response> {
        // A caller cannot select a different principal by sending competing dialect headers.
        let mut credentials = 0;
        for name in ["authorization", "x-api-key", "x-goog-api-key"] {
            if unique_header(headers, name)?.is_some() {
                credentials += 1;
            }
        }
        if credentials > 1 {
            return Err(unauthorized());
        }
        if cookie(headers, SESSION_COOKIE)?.is_some() {
            return Err(unauthorized());
        }
        let subject = self.bearer_identity(token).await?;
        let grant = self
            .config
            .grant_groups(
                &subject.subject,
                &subject.groups,
                unique_header(headers, "x-sandhi-grant")?,
            )
            .ok_or_else(|| failure(StatusCode::FORBIDDEN, "no matching inference grant"))?;
        let identity = self.policy_identity(&subject, true);
        Ok((grant, identity))
    }
    fn policy_identity(
        &self,
        identity: &Identity,
        directory: bool,
    ) -> sandhi_core::policy::Identity {
        let roles = if directory {
            self.config
                .subjects
                .get(&identity.subject)
                .into_iter()
                .chain(
                    identity
                        .groups
                        .iter()
                        .filter_map(|g| self.config.groups.get(g)),
                )
                .filter_map(|binding| binding.role)
                .map(|r| {
                    match r {
                        Role::Viewer => "viewer",
                        Role::Operator => "operator",
                        Role::Admin => "admin",
                    }
                    .to_owned()
                })
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect()
        } else {
            Vec::new()
        };
        sandhi_core::policy::Identity {
            issuer: Some(self.config.issuer.clone()),
            subject: Some(identity.subject.clone()),
            groups: if directory {
                identity.groups.clone()
            } else {
                vec![]
            },
            roles,
            directory_known: directory && identity.groups_known,
        }
    }
}
#[allow(clippy::result_large_err)]
fn unique_header<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>, Response> {
    let mut values = headers.get_all(name).iter();
    let value = values
        .next()
        .map(|v| v.to_str().map_err(|_| unauthorized()))
        .transpose()?;
    if values.next().is_some() {
        return Err(unauthorized());
    }
    Ok(value)
}
#[allow(clippy::result_large_err)]
fn cookie(headers: &HeaderMap, name: &str) -> Result<Option<String>, Response> {
    let mut found = None;
    for header in headers.get_all("cookie") {
        for pair in header.to_str().map_err(|_| unauthorized())?.split(';') {
            if let Some((key, value)) = pair.trim().split_once('=') {
                if key == name {
                    if found.is_some() || value.is_empty() || value.len() > 128 {
                        return Err(unauthorized());
                    }
                    found = Some(value.to_owned());
                }
            }
        }
    }
    Ok(found)
}
fn set_cookie(response: &mut Response, name: &str, value: &str, seconds: i64) {
    let value =
        format!("{name}={value}; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age={seconds}");
    response.headers_mut().append(
        "set-cookie",
        HeaderValue::from_str(&value).expect("generated cookie"),
    );
}

pub(crate) async fn login(State(state): State<Arc<ProxyState>>) -> Response {
    let Some(oidc) = &state.oidc else {
        return failure(StatusCode::NOT_FOUND, "SSO is not configured");
    };
    let Ok(_permit) = oidc.permits.try_acquire() else {
        return unavailable();
    };
    let (client, _, _, _) = match oidc.discover().await {
        Ok(v) => v,
        Err(_) => return unavailable(),
    };
    let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
    let mut auth = client
        .authorize_url(
            AuthenticationFlow::<CoreResponseType>::AuthorizationCode,
            CsrfToken::new_random,
            Nonce::new_random,
        )
        .set_pkce_challenge(challenge);
    for scope in &oidc.config.scopes {
        if scope != "openid" {
            auth = auth.add_scope(Scope::new(scope.clone()));
        }
    }
    let (url, csrf, nonce) = auth.url();
    let binding = random();
    let mut sessions = oidc.sessions.lock().expect("OIDC sessions poisoned");
    sessions.prune();
    if sessions.pending.len() >= MAX_LOGINS {
        return unavailable();
    }
    sessions.pending.insert(
        digest(&binding),
        Pending {
            state: csrf.secret().clone(),
            nonce,
            verifier,
            created: Instant::now(),
        },
    );
    let mut response = Redirect::to(url.as_str()).into_response();
    set_cookie(
        &mut response,
        LOGIN_COOKIE,
        &binding,
        LOGIN_TTL.as_secs() as i64,
    );
    response
}
#[derive(Deserialize)]
pub(crate) struct Callback {
    code: String,
    state: String,
}
pub(crate) async fn callback(
    State(state): State<Arc<ProxyState>>,
    headers: HeaderMap,
    Query(query): Query<Callback>,
) -> Response {
    let Some(oidc) = &state.oidc else {
        return unauthorized();
    };
    let Ok(Some(binding)) = cookie(&headers, LOGIN_COOKIE) else {
        return unauthorized();
    };
    if query.code.len() > MAX_TOKEN_BYTES || query.state.len() > 256 {
        return unauthorized();
    }
    let pending = {
        let mut sessions = oidc.sessions.lock().expect("OIDC sessions poisoned");
        sessions.prune();
        sessions.pending.remove(&digest(&binding))
    };
    let Some(pending) = pending else {
        return unauthorized();
    };
    if !constant_time_eq(query.state.as_bytes(), pending.state.as_bytes()) {
        return unauthorized();
    }
    let Ok(_permit) = oidc.permits.try_acquire() else {
        return unavailable();
    };
    let (client, _, _, _) = match oidc.discover().await {
        Ok(v) => v,
        Err(_) => return unavailable(),
    };
    let Ok(exchange) = client.exchange_code(AuthorizationCode::new(query.code)) else {
        return unavailable();
    };
    let token = match exchange
        .set_pkce_verifier(pending.verifier)
        .request_async(oidc.as_ref())
        .await
    {
        Ok(v) => v,
        Err(openidconnect::RequestTokenError::ServerResponse(error))
            if error.error().as_ref() == "invalid_grant" =>
        {
            return unauthorized();
        }
        Err(_) => return unavailable(),
    };
    let Some(id) = token.id_token() else {
        return unauthorized();
    };
    let verifier = client.id_token_verifier();
    let claims = match id.claims(&verifier, &pending.nonce) {
        Ok(v) => v,
        Err(_) => return unauthorized(),
    };
    if let Some(expected) = claims.access_token_hash() {
        let actual = id.signing_alg().ok().and_then(|alg| {
            id.signing_key(&verifier)
                .ok()
                .and_then(|key| AccessTokenHash::from_token(token.access_token(), alg, key).ok())
        });
        if actual.as_ref() != Some(expected) {
            return unauthorized();
        }
    }
    let subject = claims.subject().as_str().to_owned();
    let (groups, groups_expire) = if oidc.config.groups.is_empty() {
        (Vec::new(), i64::MAX)
    } else {
        match oidc.bearer_identity(token.access_token().secret()).await {
            Ok(identity) if identity.subject == subject => (identity.groups, identity.expires_at),
            _ => return unauthorized(),
        }
    };
    if !oidc
        .config
        .permits_groups(&subject, &groups, Permission::Read)
    {
        return failure(StatusCode::FORBIDDEN, "no dashboard role assigned");
    }
    let expires = claims.expiration().timestamp().min(groups_expire).min(
        unix_now()
            + if oidc.config.groups.is_empty() {
                SESSION_TTL
            } else {
                120
            },
    );
    if expires <= unix_now() {
        return unauthorized();
    }
    let value = random();
    let mut sessions = oidc.sessions.lock().expect("OIDC sessions poisoned");
    sessions.prune();
    if sessions.active.len() >= MAX_SESSIONS {
        return unavailable();
    }
    if let Ok(Some(old)) = cookie(&headers, SESSION_COOKIE) {
        sessions.active.remove(&digest(&old));
    }
    sessions.active.insert(
        digest(&value),
        Session {
            subject,
            groups,
            csrf: random(),
            expires,
        },
    );
    let mut response = Redirect::to("/dashboard").into_response();
    set_cookie(&mut response, SESSION_COOKIE, &value, expires - unix_now());
    set_cookie(&mut response, LOGIN_COOKIE, "", 0);
    response
}
pub(crate) async fn session_status(
    State(state): State<Arc<ProxyState>>,
    headers: HeaderMap,
) -> Response {
    let Some(oidc) = &state.oidc else {
        if crate::starter::enabled(&state) {
            let open = state.admin_token.is_none();
            let permissions: Vec<Permission> = if open {
                vec![
                    Permission::Read,
                    Permission::Operate,
                    Permission::Admin,
                    Permission::Diagnostics,
                ]
            } else {
                vec![]
            };
            return Json(json!({"mode":"none","inference_mode":"none", "operator_mode":if open {"none"} else {"tokens"},
                "authenticated":false,"permissions":permissions,
                "starter":{"key_id":crate::starter::KEY_ID,"subject":crate::starter::SUBJECT,"budget_scope":crate::starter::BUDGET_SCOPE,"shared":true}})).into_response();
        }
        if state.auth_mode == AuthMode::Oidc {
            return unavailable();
        }
        return Json(json!({"mode":"tokens"})).into_response();
    };
    match oidc.session(&headers) {
        Ok(Some(s)) => {
            let binding = oidc.config.binding(&s.subject, &s.groups);
            let mut permissions = [Permission::Read, Permission::Operate, Permission::Admin]
                .into_iter()
                .filter(|p| oidc.config.permits_groups(&s.subject, &s.groups, *p))
                .collect::<Vec<_>>();
            // Preserve existing session responses unless the capability is explicitly enabled.
            // Admin already implies diagnostics, as it did before this opt-in extension.
            if binding.as_ref().is_some_and(|b| b.allow_diagnostics) {
                permissions.push(Permission::Diagnostics);
            }
            Json(
                json!({"mode":"oidc","subject":s.subject,"role":binding.as_ref().and_then(|b| b.role),
                "permissions":permissions,"csrf":s.csrf,"expires_at":s.expires}),
            )
            .into_response()
        }
        Ok(None) => Json(json!({"mode":"oidc","permissions":[]})).into_response(),
        Err(r) => r,
    }
}
pub(crate) async fn logout(State(state): State<Arc<ProxyState>>, headers: HeaderMap) -> Response {
    let Some(oidc) = &state.oidc else {
        return unauthorized();
    };
    if unique_header(&headers, "authorization")
        .ok()
        .flatten()
        .is_some()
    {
        return unauthorized();
    }
    if let Err(r) = oidc.identity(&headers, true).await {
        return r;
    }
    if let Ok(Some(value)) = cookie(&headers, SESSION_COOKIE) {
        oidc.sessions
            .lock()
            .expect("OIDC sessions poisoned")
            .active
            .remove(&digest(&value));
    }
    let mut response = Json(json!({"ok":true})).into_response();
    set_cookie(&mut response, SESSION_COOKIE, "", 0);
    response
}

#[cfg(test)]
mod tests;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DelegateRequest {
    grant: String,
    #[serde(default)]
    models: Vec<String>,
    #[serde(default = "default_delegation_ttl")]
    ttl_seconds: u32,
}

fn default_delegation_ttl() -> u32 {
    120
}

fn canonical_delegation_models(
    grant: &sandhi_core::VirtualKey,
    requested: &[String],
) -> Option<Vec<String>> {
    if requested.len() > 128
        || requested
            .iter()
            .any(|model| model.is_empty() || model.len() > 256 || model.contains(','))
    {
        return None;
    }
    let allowed = grant.models.as_deref().unwrap_or(&[]);
    let selected = if requested.is_empty() {
        allowed.to_vec()
    } else {
        requested
            .iter()
            .map(|model| {
                allowed
                    .iter()
                    .find(|allowed| allowed.eq_ignore_ascii_case(model))
                    .cloned()
            })
            .collect::<Option<Vec<_>>>()?
    };
    selected
        .iter()
        .enumerate()
        .all(|(index, model)| {
            selected
                .iter()
                .skip(index + 1)
                .all(|other| !model.eq_ignore_ascii_case(other))
        })
        .then_some(selected)
}

/// Exchange a verified access token for an attenuated agent key.
/// Lifetimes above 120 seconds require an explicitly configured durable subject grant.
/// Delegated keys cannot mint more keys or access administration endpoints.
pub(crate) async fn delegate_key(
    State(state): State<Arc<ProxyState>>,
    headers: HeaderMap,
    Json(body): Json<DelegateRequest>,
) -> Response {
    let Some(oidc) = &state.oidc else {
        return unauthorized();
    };
    if !oidc.config.allow_delegated_keys {
        return failure(StatusCode::FORBIDDEN, "delegation disabled");
    }
    if !matches!(cookie(&headers, SESSION_COOKIE), Ok(None)) {
        return unauthorized();
    }
    for name in ["x-api-key", "x-goog-api-key"] {
        if !matches!(unique_header(&headers, name), Ok(None)) {
            return unauthorized();
        }
    }
    let Ok(Some(bearer)) = unique_header(&headers, "authorization") else {
        return unauthorized();
    };
    let Some(token) = bearer.strip_prefix("Bearer ") else {
        return unauthorized();
    };
    if token.starts_with("vk_") {
        return unauthorized();
    }
    let Some(operation) = state.lifecycle.try_operation() else {
        return unavailable();
    };
    let mut identity = match oidc.bearer_identity(token).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    if body.ttl_seconds == 0 {
        return failure(StatusCode::BAD_REQUEST, "key lifetime must be positive");
    }
    let subject_key = body.ttl_seconds > 120;
    if subject_key {
        if body.ttl_seconds > oidc.config.max_subject_key_ttl_seconds {
            return failure(StatusCode::FORBIDDEN, "subject key lifetime exceeds policy");
        }
        // A directory membership snapshot must never become durable authority.
        // A long-lived key requires a current, explicit subject grant instead.
        identity.groups.clear();
    }
    let Some(grant) =
        oidc.config
            .grant_groups(&identity.subject, &identity.groups, Some(&body.grant))
    else {
        return failure(StatusCode::FORBIDDEN, "no matching inference grant");
    };
    let Some(delegation_models) = canonical_delegation_models(&grant, &body.models) else {
        return failure(StatusCode::FORBIDDEN, "delegation exceeds model grant");
    };
    let Some(vkeys) = state.vkeys.clone() else {
        return unavailable();
    };
    let requested_expiry = unix_now() + i64::from(body.ttl_seconds);
    identity.expires_at = if subject_key {
        requested_expiry
    } else {
        identity.expires_at.min(requested_expiry)
    };
    if identity.expires_at <= unix_now() {
        return unauthorized();
    }
    let expires = match time::OffsetDateTime::from_unix_timestamp(identity.expires_at) {
        Ok(v) => match v.format(&time::format_description::well_known::Rfc3339) {
            Ok(v) => v,
            Err(_) => return unavailable(),
        },
        Err(_) => return unavailable(),
    };
    let delegation = Delegation {
        issuer: oidc.config.issuer.clone(),
        identity,
        grant: body.grant,
        subject_key,
    };
    let metadata = match serde_json::to_string(&delegation) {
        Ok(v) => v,
        Err(_) => return unavailable(),
    };
    let req = sandhi_store::MintRequest {
        subject_id: grant.subject_id,
        group_id: grant.group_id,
        upstream_ref: grant.upstream_ref,
        models: delegation_models,
        budget_scope: grant.budget_scope,
        model_budget_scope: grant.model_budget_scope,
        expires_at: Some(expires),
        rate_limit_per_min: grant.rate_limit_per_min,
    };
    let Ok(permit) = state.vault_writer.clone().try_acquire_owned() else {
        return unavailable();
    };
    match tokio::task::spawn_blocking(move || {
        let _operation = operation;
        let _permit = permit;
        vkeys.mint_delegated(req, &metadata)
    })
    .await
    {
        Ok(Ok(minted)) => (
            StatusCode::CREATED,
            Json(json!({"id": minted.record.id, "virtual_key": minted.secret,
            "subject": minted.record.subject_id, "expires_at": minted.record.expires_at})),
        )
            .into_response(),
        _ => unavailable(),
    }
}

impl Oidc {
    /// This is explicit authenticated delegation, never a legacy-key fallback.
    #[cfg(test)]
    pub(crate) async fn delegated_key(
        &self,
        state: &ProxyState,
        token: &str,
        headers: &HeaderMap,
    ) -> Result<(sandhi_core::VirtualKey, String), StatusCode> {
        self.delegated_key_with_identity(state, token, headers)
            .await
            .map(|(key, rate, _)| (key, rate))
    }
    pub(crate) async fn delegated_key_with_identity(
        &self,
        state: &ProxyState,
        token: &str,
        headers: &HeaderMap,
    ) -> Result<
        (
            sandhi_core::VirtualKey,
            String,
            sandhi_core::policy::Identity,
        ),
        StatusCode,
    > {
        if !self.config.allow_delegated_keys
            || cookie(headers, SESSION_COOKIE)
                .map_err(|_| StatusCode::UNAUTHORIZED)?
                .is_some()
        {
            return Err(StatusCode::UNAUTHORIZED);
        }
        let mut count = 0;
        for name in ["authorization", "x-api-key", "x-goog-api-key"] {
            if unique_header(headers, name)
                .map_err(|_| StatusCode::UNAUTHORIZED)?
                .is_some()
            {
                count += 1;
            }
        }
        if count != 1 {
            return Err(StatusCode::UNAUTHORIZED);
        }
        let store = state.vkeys.clone().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        let token = token.to_owned();
        let found = tokio::task::spawn_blocking(move || {
            store.find_by_secret(&token).and_then(|record| {
                let Some(record) = record else {
                    return Ok(None);
                };
                store
                    .delegation(&record.id)
                    .map(|metadata| metadata.map(|metadata| (record, metadata)))
            })
        })
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let (record, metadata) = found.ok_or(StatusCode::UNAUTHORIZED)?;
        let delegation: Delegation =
            serde_json::from_str(&metadata).map_err(|_| StatusCode::UNAUTHORIZED)?;
        if delegation.issuer != self.config.issuer
            || delegation.identity.expires_at <= unix_now()
            || record.subject_id.as_deref() != Some(&delegation.identity.subject)
        {
            return Err(StatusCode::UNAUTHORIZED);
        }
        if delegation.subject_key
            && (self.config.max_subject_key_ttl_seconds == 0
                || !delegation.identity.groups.is_empty())
        {
            return Err(StatusCode::FORBIDDEN);
        }
        let mut grant = self
            .config
            .grant_groups(
                &delegation.identity.subject,
                &delegation.identity.groups,
                Some(&delegation.grant),
            )
            .ok_or(StatusCode::FORBIDDEN)?;
        if grant.upstream_ref != record.upstream_ref
            || grant.group_id != record.group_id
            || grant.budget_scope != record.budget_scope
            || grant.model_budget_scope != record.model_budget_scope
        {
            return Err(StatusCode::FORBIDDEN);
        }
        let allowed_models = grant.models.clone().unwrap_or_default();
        let mut models: Vec<String> = Vec::new();
        for requested in record.model_list() {
            let Some(canonical) = allowed_models
                .iter()
                .find(|allowed| allowed.eq_ignore_ascii_case(&requested))
                .cloned()
            else {
                continue;
            };
            if !models
                .iter()
                .any(|selected| selected.eq_ignore_ascii_case(&canonical))
            {
                models.push(canonical);
            }
        }
        if models.is_empty() {
            return Err(StatusCode::FORBIDDEN);
        }
        // The client key remains independently auditable, while all credentials for
        // this owner/grant share rate and budget scope. Minting never resets either.
        let rate_identity = grant.id.clone();
        grant.budget_scope = Some(crate::budget_scope(&grant));
        grant.id = record.id;
        grant.models = Some(models);
        grant.expires_at = record.expires_at;
        grant.rate_limit_per_min = match (grant.rate_limit_per_min, record.rate_limit_per_min) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let identity = self.policy_identity(&delegation.identity, !delegation.subject_key);
        Ok((grant, rate_identity, identity))
    }
}
