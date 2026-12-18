//! Signing in through an OpenID Connect provider (such as Authentik), beside the local accounts: the authorization
//! code flow with PKCE, ported from ScannerPulse. The ID token's signature (by a key the issuer publishes), issuer,
//! audience, expiry and nonce are checked, and its `groups` claim must hold the admin group at every sign-in.
//!
//! The first sign-in of a provider account makes an admin with no password and every function off (read only) until
//! the owner allows changes on the Users page. The owner account is always local.

use crate::app::{Agent, AppState, ClientAddr, Secure};
use crate::pages::layout::{layout, notice};
use crate::receiver::now_ms;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use jsonwebtoken::jwk::JwkSet;
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use maud::html;
use rand::{rngs::OsRng, RngCore};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::time::Duration;

/// The cookie that carries the sign-in's state, nonce and PKCE verifier from the start to the callback.
pub const STATE_COOKIE: &str = "sdrtrunk_rust_oidc";
/// Where the provider sends the browser back; the redirect URL registered at the provider ends with it.
pub const CALLBACK_PATH: &str = "/login/oidc/callback";
/// How long a sign-in may take at the provider.
const STATE_SECONDS: u32 = 600;
/// The largest answer read from the provider.
const MAX_ANSWER: usize = 1 << 20;
/// How long one request to the provider may take.
const TIMEOUT: Duration = Duration::from_secs(10);
/// The signatures accepted: the issuer's own keys only, never a shared secret and never none.
const ALGORITHMS: [Algorithm; 9] = [
    Algorithm::RS256, Algorithm::RS384, Algorithm::RS512, Algorithm::PS256, Algorithm::PS384, Algorithm::PS512,
    Algorithm::ES256, Algorithm::ES384, Algorithm::EdDSA,
];

/// The `SDRTRUNK_OIDC_*` settings: all five, or none (sign-in through a provider off).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub issuer: String,
    pub client_id: String,
    pub admin_group: String,
    pub redirect_url: String,
    /// File holding the client secret (one line; readable by the service only).
    pub secret_file: PathBuf,
}

const NAMES: [&str; 5] = [
    "SDRTRUNK_OIDC_ISSUER", "SDRTRUNK_OIDC_CLIENT_ID", "SDRTRUNK_OIDC_ADMIN_GROUP", "SDRTRUNK_OIDC_REDIRECT_URL",
    "SDRTRUNK_OIDC_SECRET_FILE",
];

impl Settings {
    /// From the settings file's variables (`get` already trims and drops empty values).
    pub fn read(get: impl Fn(&str) -> Option<String>) -> Result<Option<Settings>, String> {
        let values: Vec<Option<String>> = NAMES.iter().map(|n| get(n)).collect();
        if values.iter().all(Option::is_none) { return Ok(None); }
        let missing: Vec<&str> = NAMES.iter().zip(&values).filter(|(_, v)| v.is_none()).map(|(n, _)| *n).collect();
        if !missing.is_empty() {
            return Err(format!("{} not set: set all of {}, or none", missing.join(", "), NAMES.join(", ")));
        }
        let [issuer, client_id, admin_group, redirect_url, secret_file] =
            <[Option<String>; 5]>::try_from(values).expect("five").map(Option::unwrap);
        for (name, url) in [("SDRTRUNK_OIDC_ISSUER", &issuer), ("SDRTRUNK_OIDC_REDIRECT_URL", &redirect_url)] {
            let parsed = reqwest::Url::parse(url).map_err(|_| format!("{name} is {url:?}: give a full https:// address"))?;
            if parsed.scheme() != "https" { return Err(format!("{name} is {url:?}: it must be an https:// address")); }
        }
        if !redirect_url.ends_with(CALLBACK_PATH) {
            return Err(format!("SDRTRUNK_OIDC_REDIRECT_URL is {redirect_url:?}: it must end with {CALLBACK_PATH}"));
        }
        Ok(Some(Settings { issuer, client_id, admin_group, redirect_url, secret_file: PathBuf::from(secret_file) }))
    }
}

/// The provider in use: the settings, the client secret and an HTTP client.
#[derive(Clone)]
pub struct Provider {
    pub issuer: String,
    pub client_id: String,
    pub admin_group: String,
    pub redirect_url: String,
    secret: String,
    http: reqwest::Client,
}

impl std::fmt::Debug for Provider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Provider").field("issuer", &self.issuer).field("client_id", &self.client_id)
            .field("admin_group", &self.admin_group).field("redirect_url", &self.redirect_url)
            .field("secret", &"<hidden>").finish()
    }
}

impl Provider {
    /// Reads the client secret; a missing or empty file stops the start.
    pub fn load(s: Settings) -> Result<Provider, String> {
        let file = s.secret_file.display();
        let secret = std::fs::read_to_string(&s.secret_file).map_err(|e| format!("SDRTRUNK_OIDC_SECRET_FILE {file}: {e}"))?;
        let secret = secret.trim().to_string();
        if secret.is_empty() { return Err(format!("SDRTRUNK_OIDC_SECRET_FILE {file} is empty")); }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if std::fs::metadata(&s.secret_file).is_ok_and(|m| m.permissions().mode() & 0o077 != 0) {
                eprintln!("warning: {file} holds the OIDC client secret and others can read it: chmod 600 it");
            }
        }
        Ok(Provider::new(s.issuer, s.client_id, s.admin_group, s.redirect_url, secret))
    }

    pub fn new(issuer: String, client_id: String, admin_group: String, redirect_url: String, secret: String) -> Provider {
        let http = reqwest::Client::builder().timeout(TIMEOUT).build().expect("HTTP client");
        Provider { issuer, client_id, admin_group, redirect_url, secret, http }
    }
}

fn random_hex(bytes: usize) -> String {
    let mut b = vec![0u8; bytes];
    OsRng.fill_bytes(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Why a sign-in through the provider stopped, as the page the visitor sees.
struct Refused { status: StatusCode, message: String }

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        let page = layout("Sign in", None, "", html! {
            (notice(Some(&self.message), None))
            p { a href="/login" { "Back to sign in" } }
        });
        (self.status, page).into_response()
    }
}

fn refused(status: StatusCode, message: impl Into<String>) -> Refused { Refused { status, message: message.into() } }

/// The provider could not be used; the reason is logged, the visitor told only that.
fn provider_failed(why: String) -> Refused {
    eprintln!("oidc: {why}");
    refused(StatusCode::BAD_GATEWAY, "The sign-in provider did not answer as expected. Try again, or sign in with a password.")
}

async fn read_json<T: DeserializeOwned>(answer: reqwest::Response) -> Result<T, Refused> {
    let url = answer.url().to_string();
    if !answer.status().is_success() { return Err(provider_failed(format!("{url} answered {}", answer.status()))); }
    if answer.content_length().is_some_and(|n| n > MAX_ANSWER as u64) {
        return Err(provider_failed(format!("{url} answered too much")));
    }
    let body = answer.bytes().await.map_err(|e| provider_failed(format!("{url}: {e}")))?;
    if body.len() > MAX_ANSWER { return Err(provider_failed(format!("{url} answered too much"))); }
    serde_json::from_slice(&body).map_err(|e| provider_failed(format!("{url}: {e}")))
}

async fn get_json<T: DeserializeOwned>(p: &Provider, url: &str) -> Result<T, Refused> {
    let answer = p.http.get(url).send().await.map_err(|e| provider_failed(format!("{url}: {e}")))?;
    read_json(answer).await
}

#[derive(Debug, Deserialize)]
struct Discovery { issuer: String, authorization_endpoint: String, token_endpoint: String, jwks_uri: String }

async fn discover(p: &Provider) -> Result<Discovery, Refused> {
    let url = format!("{}/.well-known/openid-configuration", p.issuer.trim_end_matches('/'));
    let found: Discovery = get_json(p, &url).await?;
    if found.issuer != p.issuer {
        return Err(provider_failed(format!("the provider calls itself {:?}, not {:?}", found.issuer, p.issuer)));
    }
    Ok(found)
}

fn not_set_up() -> Refused { refused(StatusCode::NOT_FOUND, "Single sign-on is not set up here. Sign in with a password.") }

fn state_cookie(value: &str, max_age: u32, secure: bool) -> String {
    let secure = if secure { "; Secure" } else { "" };
    format!("{STATE_COOKIE}={value}; Path=/login/oidc; HttpOnly; SameSite=Lax; Max-Age={max_age}{secure}")
}

fn see_other(to: &str, cookie: &str) -> Result<Response, Refused> {
    let mut response = StatusCode::SEE_OTHER.into_response();
    let location = HeaderValue::from_str(to).map_err(|_| provider_failed(format!("{to:?} is not an address")))?;
    response.headers_mut().insert(header::LOCATION, location);
    if let Ok(v) = HeaderValue::from_str(cookie) { response.headers_mut().append(header::SET_COOKIE, v); }
    Ok(response)
}

/// `GET /login/oidc`: sends the browser to the provider.
pub async fn start(State(st): State<AppState>, Secure(secure): Secure) -> Response {
    let Some(p) = st.oidc.clone() else { return not_set_up().into_response() };
    let found = match discover(&p).await { Ok(f) => f, Err(r) => return r.into_response() };
    let (csrf_state, nonce, verifier) = (random_hex(16), random_hex(16), random_hex(32));
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let mut url = match reqwest::Url::parse(&found.authorization_endpoint) {
        Ok(u) => u,
        Err(e) => return provider_failed(format!("authorization endpoint: {e}")).into_response(),
    };
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", &p.client_id)
        .append_pair("redirect_uri", &p.redirect_url)
        .append_pair("scope", "openid profile email")
        .append_pair("state", &csrf_state)
        .append_pair("nonce", &nonce)
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256");
    let cookie = state_cookie(&format!("{csrf_state}.{nonce}.{verifier}"), STATE_SECONDS, secure);
    see_other(url.as_str(), &cookie).unwrap_or_else(IntoResponse::into_response)
}

/// The sign-in's state, nonce and verifier, from its cookie.
fn pending(headers: &HeaderMap) -> Option<(String, String, String)> {
    let value = headers.get_all(header::COOKIE).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';'))
        .find_map(|pair| pair.trim().strip_prefix(STATE_COOKIE)?.strip_prefix('='))?;
    let mut parts = value.splitn(3, '.').map(str::to_string);
    let (state, nonce, verifier) = (parts.next()?, parts.next()?, parts.next()?);
    (!state.is_empty() && !nonce.is_empty() && !verifier.is_empty()).then_some((state, nonce, verifier))
}

/// Equal without telling, by timing, how much of `a` matched.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[derive(Debug, Deserialize)]
pub struct Callback { pub code: Option<String>, pub state: Option<String>, pub error: Option<String> }

#[derive(Debug, Deserialize)]
struct Tokens { id_token: String }

#[derive(Debug, Deserialize)]
pub struct Claims {
    pub sub: String,
    pub nonce: Option<String>,
    #[serde(default)]
    pub groups: Vec<String>,
    pub preferred_username: Option<String>,
}

/// The ID token's claims, when its signature is by one of the issuer's keys and it was issued by the issuer, for this
/// client, has not expired and carries the sign-in's nonce.
pub fn verify(id_token: &str, keys: &JwkSet, p: &Provider, nonce: &str) -> Result<Claims, String> {
    let head = jsonwebtoken::decode_header(id_token).map_err(|e| format!("token: {e}"))?;
    if !ALGORITHMS.contains(&head.alg) { return Err(format!("a token signed with {:?} is not accepted", head.alg)); }
    let key = match &head.kid {
        Some(kid) => keys.find(kid),
        None if keys.keys.len() == 1 => keys.keys.first(),
        None => None,
    }.ok_or("the token names no key the issuer publishes")?;
    let key = DecodingKey::from_jwk(key).map_err(|e| format!("key: {e}"))?;
    let mut rules = Validation::new(head.alg);
    rules.set_issuer(&[&p.issuer]);
    rules.set_audience(&[&p.client_id]);
    rules.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
    let claims = jsonwebtoken::decode::<Claims>(id_token, &key, &rules).map_err(|e| format!("token: {e}"))?.claims;
    if claims.nonce.as_deref() != Some(nonce) { return Err("the token's nonce is not this sign-in's".into()); }
    Ok(claims)
}

/// How a provider account is named in `users.external_id`.
pub fn external_id(issuer: &str, subject: &str) -> String { format!("{issuer} {subject}") }

/// `GET /login/oidc/callback`: the provider sends the browser back here; a member of the admin group is signed in.
pub async fn callback(State(st): State<AppState>, ClientAddr(ip): ClientAddr, Secure(secure): Secure,
                      Agent(agent): Agent, Query(q): Query<Callback>, headers: HeaderMap) -> Response {
    match finish(&st, &ip, &agent, secure, q, &headers).await { Ok(r) => r, Err(r) => r.into_response() }
}

async fn finish(st: &AppState, ip: &str, agent: &str, secure: bool, q: Callback, headers: &HeaderMap)
                -> Result<Response, Refused> {
    if let Some(error) = &q.error {
        let error: String = error.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_').take(64).collect();
        return Err(refused(StatusCode::FORBIDDEN, format!("The sign-in provider refused: {error}.")));
    }
    let p = st.oidc.clone().ok_or_else(not_set_up)?;
    let (expected, nonce, verifier) = pending(headers)
        .ok_or_else(|| refused(StatusCode::BAD_REQUEST, "No sign-in is under way (it may have taken over 10 minutes). Start again."))?;
    let (Some(code), Some(returned)) = (q.code, q.state) else {
        return Err(refused(StatusCode::BAD_REQUEST, "The sign-in provider sent no code. Start again."));
    };
    if !same(&returned, &expected) {
        return Err(refused(StatusCode::BAD_REQUEST, "This answer is not for the sign-in under way. Start again."));
    }
    let found = discover(&p).await?;
    let answer = p.http.post(&found.token_endpoint)
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("redirect_uri", p.redirect_url.as_str()),
            ("client_id", p.client_id.as_str()),
            ("client_secret", p.secret.as_str()),
            ("code_verifier", verifier.as_str()),
        ])
        .send().await.map_err(|e| provider_failed(format!("token endpoint: {e}")))?;
    let tokens: Tokens = read_json(answer).await?;
    let keys: JwkSet = get_json(&p, &found.jwks_uri).await?;
    let claims = verify(&tokens.id_token, &keys, &p, &nonce).map_err(|why| {
        eprintln!("oidc: refused a sign-in from {ip}: {why}");
        refused(StatusCode::FORBIDDEN, "The sign-in provider's answer could not be trusted.")
    })?;
    if !claims.groups.iter().any(|g| g == &p.admin_group) {
        eprintln!("oidc: refused a sign-in from {ip}: {} is not in {}", claims.sub, p.admin_group);
        return Err(refused(StatusCode::FORBIDDEN, format!("Only members of {} may sign in here.", p.admin_group)));
    }
    let now = now_ms();
    let user = st.db.sso_user(&external_id(&p.issuer, &claims.sub), claims.preferred_username.as_deref(), now)
        .map_err(|e| {
            eprintln!("oidc: no account for {}: {e}", claims.sub);
            refused(StatusCode::INTERNAL_SERVER_ERROR, "No account could be made for you. Ask the owner.")
        })?;
    let token = st.db.create_session(user.id, now, ip, agent);
    st.db.audit(now, &user.username, "login (single sign-on)");
    // The session cookie is SameSite=Strict, so a browser would not send it on a redirect that started at the
    // provider. This page moves on from our own origin instead, where it is sent.
    let page = html! {
        (maud::DOCTYPE)
        html { head { meta http-equiv="refresh" content="0; url=/"; title { "Signed in" } }
               body { p { "Signed in. " a href="/" { "Continue" } } } }
    };
    let mut response = page.into_response();
    for cookie in [st.session_cookie(&token, secure), state_cookie("", 0, secure)] {
        if let Ok(v) = HeaderValue::from_str(&cookie) { response.headers_mut().append(header::SET_COOKIE, v); }
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |n| pairs.iter().find(|(k, _)| *k == n).map(|(_, v)| v.to_string())
    }

    const FULL: [(&str, &str); 5] = [
        ("SDRTRUNK_OIDC_ISSUER", "https://auth.example.net/application/o/sdrtrunk/"),
        ("SDRTRUNK_OIDC_CLIENT_ID", "abc"),
        ("SDRTRUNK_OIDC_ADMIN_GROUP", "sdrtrunk-admin"),
        ("SDRTRUNK_OIDC_REDIRECT_URL", "https://sdr.example.net/login/oidc/callback"),
        ("SDRTRUNK_OIDC_SECRET_FILE", "/etc/sdrtrunk-rust/oidc-secret"),
    ];

    #[test]
    fn settings_all_or_none() {
        assert_eq!(Settings::read(vars(&[])).unwrap(), None);
        let s = Settings::read(vars(&FULL)).unwrap().unwrap();
        assert_eq!((s.client_id.as_str(), s.admin_group.as_str()), ("abc", "sdrtrunk-admin"));
        let err = Settings::read(vars(&FULL[..4])).unwrap_err();
        assert!(err.contains("SDRTRUNK_OIDC_SECRET_FILE not set"), "{err}");
    }

    #[test]
    fn settings_need_https_and_the_callback_path() {
        let mut v = FULL;
        v[0].1 = "http://auth.example.net/";
        assert!(Settings::read(vars(&v)).unwrap_err().contains("https://"));
        let mut v = FULL;
        v[3].1 = "https://sdr.example.net/elsewhere";
        assert!(Settings::read(vars(&v)).unwrap_err().contains(CALLBACK_PATH));
    }

    #[test]
    fn secret_file_is_read_and_kept_out_of_debug() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("secret");
        std::fs::write(&file, "  s3cret\n").unwrap();
        let mut s = Settings::read(vars(&FULL)).unwrap().unwrap();
        s.secret_file = file.clone();
        let p = Provider::load(s.clone()).unwrap();
        assert_eq!(p.secret, "s3cret");
        assert!(!format!("{p:?}").contains("s3cret"));
        std::fs::write(&file, "\n").unwrap();
        assert!(Provider::load(s).unwrap_err().contains("empty"));
    }

    #[test]
    fn pending_reads_three_parts() {
        let mut h = HeaderMap::new();
        h.insert(header::COOKIE, HeaderValue::from_static("a=b; sdrtrunk_rust_oidc=s.n.v"));
        assert_eq!(pending(&h), Some(("s".into(), "n".into(), "v".into())));
        h.insert(header::COOKIE, HeaderValue::from_static("sdrtrunk_rust_oidc=s.n"));
        assert_eq!(pending(&h), None);
    }

    #[test]
    fn tokens_signed_with_a_shared_secret_are_refused() {
        let p = Provider::new("https://i/".into(), "c".into(), "g".into(), "https://r/login/oidc/callback".into(), "x".into());
        let token = jsonwebtoken::encode(&jsonwebtoken::Header::new(Algorithm::HS256),
            &serde_json::json!({"sub": "u", "iss": "https://i/", "aud": "c", "exp": 4_000_000_000u64, "nonce": "n"}),
            &jsonwebtoken::EncodingKey::from_secret(b"x").unwrap()).unwrap();
        let err = verify(&token, &JwkSet { keys: vec![] }, &p, "n").unwrap_err();
        assert!(err.contains("HS256"), "{err}");
    }
}
