//! Sign-in through an OpenID Connect provider: a fake provider on 127.0.0.1 (discovery, token and key endpoints)
//! signs ID tokens with an Ed25519 key, and the whole flow runs through the router.
mod common;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use common::*;
use sdrtrunk_web::auth::{AuthError, Function, Role};
use sdrtrunk_web::oidc::{external_id, Provider};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

const GROUP: &str = "sdrtrunk-admin";

/// A provider whose token endpoint answers with whatever ID token the test put in `token`.
struct Fake { issuer: String, token: Arc<Mutex<String>>, key: rcgen::KeyPair }

async fn fake() -> Fake {
    sdrtrunk_web::https::provider();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let issuer = format!("http://{}", listener.local_addr().unwrap());
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
    let jwk = json!({"keys": [{"kty": "OKP", "crv": "Ed25519", "kid": "k1", "alg": "EdDSA", "use": "sig",
                               "x": URL_SAFE_NO_PAD.encode(key.public_key_raw())}]});
    let token = Arc::new(Mutex::new(String::new()));
    let discovery = json!({"issuer": issuer, "authorization_endpoint": format!("{issuer}/authorize"),
                           "token_endpoint": format!("{issuer}/token"), "jwks_uri": format!("{issuer}/jwks")});
    let t = token.clone();
    let app = Router::new()
        .route("/.well-known/openid-configuration", get(move || async move { Json(discovery) }))
        .route("/jwks", get(move || async move { Json(jwk) }))
        .route("/token", post(move |body: String| async move {
            assert!(body.contains("code=good") && body.contains("code_verifier=") && body.contains("client_secret=s3cret"), "{body}");
            Json(json!({"id_token": t.lock().unwrap().clone(), "token_type": "Bearer"}))
        }));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Fake { issuer, token, key }
}

impl Fake {
    fn provider(&self) -> Arc<Provider> {
        Arc::new(Provider::new(self.issuer.clone(), "client".into(), GROUP.into(),
            "https://sdr.example.net/login/oidc/callback".into(), "s3cret".into()))
    }

    /// Signs the ID token the token endpoint hands out next.
    fn issue(&self, claims: Value) {
        let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::EdDSA);
        header.kid = Some("k1".into());
        let key = jsonwebtoken::EncodingKey::from_ed_der(&self.key.serialize_der());
        *self.token.lock().unwrap() = jsonwebtoken::encode(&header, &claims, &key).unwrap();
    }
}

/// Starts a sign-in: (state, nonce, the state cookie as a request `Cookie` header).
async fn begin(st: &sdrtrunk_web::app::AppState) -> (String, String, String) {
    let r = send(st, "GET", "/login/oidc", None, &[]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let to = reqwest::Url::parse(r.location.as_deref().unwrap()).unwrap();
    let q = |k: &str| to.query_pairs().find(|(n, _)| n == k).map(|(_, v)| v.into_owned()).unwrap();
    assert_eq!((q("code_challenge_method").as_str(), q("client_id").as_str()), ("S256", "client"));
    let cookie = r.cookie.unwrap();
    assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Lax"), "{cookie}");
    (q("state"), q("nonce"), cookie.split(';').next().unwrap().to_string())
}

fn claims(issuer: &str, nonce: &str, groups: &[&str]) -> Value {
    json!({"iss": issuer, "aud": "client", "sub": "subject-1", "exp": 4_000_000_000u64, "nonce": nonce,
           "groups": groups, "preferred_username": "alice"})
}

#[tokio::test]
async fn first_sign_in_makes_a_read_only_admin_and_the_next_reuses_it() {
    let f = fake().await;
    let mut st = state();
    st.oidc = Some(f.provider());
    for _ in 0..2 {
        let (state_, nonce, cookie) = begin(&st).await;
        f.issue(claims(&f.issuer, &nonce, &[GROUP]));
        let r = send(&st, "GET", &format!("/login/oidc/callback?code=good&state={state_}"), Some(&cookie), &[]).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        assert!(r.body.contains("url=/"), "{}", r.body);
        let session = r.headers.get_all("set-cookie").iter().map(|v| v.to_str().unwrap().to_string())
            .find(|c| c.starts_with("sdrtrunk_rust_session=")).expect("session cookie");
        let token = session.split(';').next().unwrap().trim_start_matches("sdrtrunk_rust_session=");
        assert!(st.db.session(token, sdrtrunk_web::receiver::now_ms(), "").is_some());
    }
    let users: Vec<_> = st.db.users().into_iter().filter(|u| u.username == "alice").collect();
    assert_eq!(users.len(), 1, "one account, made once");
    let alice = &users[0];
    assert_eq!(alice.role, Role::Admin);
    assert!(st.db.allowed(alice.id).is_empty(), "every function off");
    assert!(st.db.is_sso(alice.id));
    assert_eq!(st.db.verify_login("alice", "anything at all 123"), Err(AuthError::BadCredentials), "no password");
    assert!(st.db.audit_log(10).iter().any(|a| a.username == "alice" && a.action == "login (single sign-on)"));
}

#[tokio::test]
async fn sign_in_needs_the_admin_group() {
    let f = fake().await;
    let mut st = state();
    st.oidc = Some(f.provider());
    let (state_, nonce, cookie) = begin(&st).await;
    f.issue(claims(&f.issuer, &nonce, &["scannerpulse-admin"]));
    let r = send(&st, "GET", &format!("/login/oidc/callback?code=good&state={state_}"), Some(&cookie), &[]).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert!(r.body.contains("Only members of sdrtrunk-admin"), "{}", r.body);
    assert!(!st.db.users().iter().any(|u| u.username == "alice"), "no account made");
}

#[tokio::test]
async fn wrong_state_nonce_or_audience_is_refused() {
    let f = fake().await;
    let mut st = state();
    st.oidc = Some(f.provider());
    let (state_, nonce, cookie) = begin(&st).await;
    f.issue(claims(&f.issuer, &nonce, &[GROUP]));
    let r = send(&st, "GET", "/login/oidc/callback?code=good&state=other", Some(&cookie), &[]).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "another sign-in's state");
    let r = send(&st, "GET", &format!("/login/oidc/callback?code=good&state={state_}"), None, &[]).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "no state cookie");
    f.issue(claims(&f.issuer, "another nonce", &[GROUP]));
    let r = send(&st, "GET", &format!("/login/oidc/callback?code=good&state={state_}"), Some(&cookie), &[]).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "another sign-in's nonce");
    let mut c = claims(&f.issuer, &nonce, &[GROUP]);
    c["aud"] = json!("someone-else");
    f.issue(c);
    let r = send(&st, "GET", &format!("/login/oidc/callback?code=good&state={state_}"), Some(&cookie), &[]).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "token for another client");
    assert!(st.db.users().iter().all(|u| u.username != "alice"));
}

#[tokio::test]
async fn not_set_up_means_no_button_and_404() {
    let st = state();
    let r = send(&st, "GET", "/login", None, &[]).await;
    assert!(!r.body.contains("/login/oidc"));
    assert_eq!(send(&st, "GET", "/login/oidc", None, &[]).await.status, StatusCode::NOT_FOUND);
    assert_eq!(send(&st, "GET", "/login/oidc/callback?code=x&state=y", None, &[]).await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn set_up_shows_the_button() {
    let f = fake().await;
    let mut st = state();
    st.oidc = Some(f.provider());
    assert!(send(&st, "GET", "/login", None, &[]).await.body.contains("href=\"/login/oidc\""));
}

#[test]
fn provider_names_never_take_a_local_account() {
    let st = state();
    st.db.create_user("owner", PW, Role::Owner, 0).unwrap();
    st.db.create_user("bob", PW, Role::Admin, 0).unwrap();
    let a = st.db.sso_user(&external_id("https://i/", "1"), Some("owner"), 0).unwrap();
    let b = st.db.sso_user(&external_id("https://i/", "2"), Some("bob"), 0).unwrap();
    let c = st.db.sso_user(&external_id("https://i/", "3"), Some("no spaces allowed"), 0).unwrap();
    assert!(a.username.starts_with("owner-") && a.role == Role::Admin, "{a:?}");
    assert!(b.username.starts_with("bob-"), "{b:?}");
    assert_eq!(c.username, "sso");
    assert_eq!(st.db.verify_login("bob", PW).unwrap().username, "bob", "the local account still signs in");
    // The owner may still allow functions, as for any admin.
    st.db.set_allowed(a.id, &[Function::TalkgroupsEdit]).unwrap();
    assert_eq!(st.db.allowed(a.id), vec![Function::TalkgroupsEdit]);
}
