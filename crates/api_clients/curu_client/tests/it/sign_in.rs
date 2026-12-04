//! The sign-in of the owner to curu serve: OIDC discovery, PKCE S256, the loopback redirect
//! (RFC 8252), the code and refresh grants with the resource of curu serve (RFC 8707), and the
//! token file.

use std::time::Duration;

use curu_client::sign_in::{authorize_url, discover, exchange_code, pkce_challenge, refresh, wait_for_code, Pkce, SignInError, StoredTokens, TokenFile, CLIENT_ID};
use serde_json::json;

use crate::fake_curu::{FakeCuru, Reply};

const RESOURCE: &str = "https://api.curu.localhost";

#[test]
fn the_challenge_of_the_rfc_7636_example_verifier_is_the_rfc_value() {
  assert_eq!(pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
}

#[test]
fn each_pkce_has_its_own_long_verifier_and_state() {
  let (a, b) = (Pkce::new(), Pkce::new());
  assert_ne!(a.verifier, b.verifier);
  assert_ne!(a.state, b.state);
  assert!((43..=128).contains(&a.verifier.len()));
  assert_eq!(a.challenge(), pkce_challenge(&a.verifier));
}

#[tokio::test]
async fn discovery_gives_the_endpoints_of_the_issuer() {
  let fake = FakeCuru::start(vec![Reply::json(200, json!({ "issuer": "x", "authorization_endpoint": "https://auth.example/authorize", "token_endpoint": "https://auth.example/token" }))]).await;

  let endpoints = discover(&fake.url()).await.unwrap();

  assert_eq!(endpoints.authorization_endpoint, "https://auth.example/authorize");
  assert_eq!(endpoints.token_endpoint, "https://auth.example/token");
  assert_eq!(fake.single().0.line, "GET /.well-known/openid-configuration");
}

#[test]
fn the_authorize_url_asks_for_a_code_with_s256_the_state_and_the_resource() {
  let pkce = Pkce::new();
  let url = authorize_url("https://auth.example/authorize", "http://127.0.0.1:6481/callback", &pkce, RESOURCE).unwrap();
  let query: Vec<(String, String)> = url.query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
  let get = |name: &str| query.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());

  assert_eq!(get("response_type").as_deref(), Some("code"));
  assert_eq!(get("client_id").as_deref(), Some(CLIENT_ID));
  assert_eq!(get("code_challenge_method").as_deref(), Some("S256"));
  assert_eq!(get("code_challenge"), Some(pkce.challenge()));
  assert_eq!(get("state"), Some(pkce.state.clone()));
  assert_eq!(get("resource").as_deref(), Some(RESOURCE));
  assert!(get("code_verifier").is_none(), "the verifier never leaves this computer before the exchange");
}

#[tokio::test]
async fn the_loopback_listener_gives_the_code_of_the_right_state() {
  let (port, waiting) = wait_for_code("the-state", Duration::from_secs(5)).await.unwrap();

  let answer = reqwest::get(format!("http://127.0.0.1:{port}/callback?code=the-code&state=the-state")).await.unwrap();

  assert!(answer.status().is_success());
  assert_eq!(waiting.await.unwrap().unwrap(), "the-code");
}

#[tokio::test]
async fn the_loopback_listener_refuses_a_code_of_another_state() {
  let (port, waiting) = wait_for_code("the-state", Duration::from_secs(5)).await.unwrap();

  let _ = reqwest::get(format!("http://127.0.0.1:{port}/callback?code=stolen&state=other")).await;

  assert!(matches!(waiting.await.unwrap(), Err(SignInError::StateMismatch)));
}

#[tokio::test]
async fn the_code_exchange_sends_the_verifier_and_the_resource_and_no_secret() {
  let fake = FakeCuru::start(vec![Reply::json(200, json!({ "access_token": "at-1", "refresh_token": "rt-1", "expires_in": 600, "token_type": "Bearer" }))]).await;

  let tokens = exchange_code(&format!("{}/token", fake.url()), "the-code", "the-verifier", "http://127.0.0.1:6481/callback", RESOURCE).await.unwrap();

  assert_eq!(tokens.access_token, "at-1");
  assert_eq!(tokens.maybe_refresh_token.as_deref(), Some("rt-1"));
  assert!(tokens.expires_at > chrono::Utc::now().timestamp());
  let (request,) = fake.single();
  let form = String::from_utf8(request.body).unwrap();
  for part in ["grant_type=authorization_code", "code=the-code", "code_verifier=the-verifier", "client_id=artcraft-native", "resource=https%3A%2F%2Fapi.curu.localhost"] {
    assert!(form.contains(part), "{part} missing from {form}");
  }
  assert!(!form.contains("client_secret"));
}

#[tokio::test]
async fn a_refresh_keeps_the_old_refresh_token_when_the_issuer_gives_no_new_one() {
  let fake = FakeCuru::start(vec![Reply::json(200, json!({ "access_token": "at-2", "expires_in": 600 }))]).await;

  let tokens = refresh(&format!("{}/token", fake.url()), "rt-1", RESOURCE).await.unwrap();

  assert_eq!(tokens.access_token, "at-2");
  assert_eq!(tokens.maybe_refresh_token.as_deref(), Some("rt-1"));
  let form = String::from_utf8(fake.single().0.body).unwrap();
  assert!(form.contains("grant_type=refresh_token") && form.contains("refresh_token=rt-1") && form.contains("resource="));
}

#[tokio::test]
async fn a_refused_grant_gives_the_error_of_the_issuer_and_no_token() {
  let fake = FakeCuru::start(vec![Reply::json(400, json!({ "error": "invalid_grant", "error_description": "the code is used" }))]).await;

  let refused = exchange_code(&format!("{}/token", fake.url()), "c", "v", "http://127.0.0.1:6481/callback", RESOURCE).await.unwrap_err();

  assert!(refused.to_string().contains("invalid_grant"));
}

#[test]
fn the_token_file_is_private_and_round_trips() {
  let dir = tempfile::tempdir().unwrap();
  let file = TokenFile::in_data_root(dir.path());
  let tokens = StoredTokens { api_url: RESOURCE.into(), issuer: "https://auth.curu.localhost/auth/v1".into(), access_token: "at".into(), maybe_refresh_token: Some("rt".into()), expires_at: 1 };

  file.save(&tokens).unwrap();

  assert_eq!(file.load().unwrap(), Some(tokens));
  #[cfg(unix)]
  {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(file.path()).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
  }
  file.clear().unwrap();
  assert_eq!(file.load().unwrap(), None);
}

#[test]
fn a_token_never_shows_in_the_debug_text() {
  let tokens = StoredTokens { api_url: RESOURCE.into(), issuer: "i".into(), access_token: "secret-at".into(), maybe_refresh_token: Some("secret-rt".into()), expires_at: 1 };
  let text = format!("{tokens:?}");
  assert!(!text.contains("secret-at") && !text.contains("secret-rt"));
}
