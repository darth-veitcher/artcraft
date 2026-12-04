//! The sign-in of the owner to curu serve, with the public rauthy client `artcraft-native`
//! (SADR-010 of curu-stack): OIDC discovery, the authorization code with PKCE S256 (RFC 7636),
//! a loopback redirect on this computer (RFC 8252), and the resource of curu serve on each
//! grant (RFC 8707). The client has no secret.
//!
//! The app opens the authorize URL in the browser, and waits for the code on the loopback port.
//! The tokens go to `<data root>/credentials/curu.toml`, mode 600. No token goes into a log.

use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use log::warn;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use url::Url;

/// The public client of the stack rauthy (`rauthy/setup.sh` of curu-stack, step 16).
pub const CLIENT_ID: &str = "artcraft-native";
/// The loopback port that the client allows as its redirect.
pub const REDIRECT_PORT: u16 = 6481;
/// The path of the redirect.
pub const REDIRECT_PATH: &str = "/callback";

const TOKEN_FILENAME: &str = "curu.toml";
/// Bytes of randomness of a verifier and of a state: 43 characters in base64url.
const RANDOM_BYTES: usize = 32;
/// The answer of the loopback page, after the browser comes back.
const DONE_PAGE: &str = "<!doctype html><title>ArtCraft</title><p>You are signed in to curu. Go back to ArtCraft.</p>";
const REFUSED_PAGE: &str = "<!doctype html><title>ArtCraft</title><p>The sign-in did not finish. Go back to ArtCraft and try again.</p>";

/// The endpoints of the issuer, from its discovery document.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Endpoints {
  pub authorization_endpoint: String,
  pub token_endpoint: String,
}

/// The verifier, its challenge and the state of one sign-in.
#[derive(Clone)]
pub struct Pkce {
  pub verifier: String,
  pub state: String,
}

/// The tokens of one grant.
#[derive(Clone, PartialEq)]
pub struct Tokens {
  pub access_token: String,
  pub maybe_refresh_token: Option<String>,
  /// Unix seconds.
  pub expires_at: i64,
}

/// What the token file keeps.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredTokens {
  /// The curu serve that the tokens are for.
  pub api_url: String,
  pub issuer: String,
  pub access_token: String,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub maybe_refresh_token: Option<String>,
  /// Unix seconds.
  pub expires_at: i64,
}

/// The token file, `<data root>/credentials/curu.toml`.
#[derive(Clone, Debug)]
pub struct TokenFile {
  path: PathBuf,
}

/// Why a sign-in step failed.
#[derive(Debug, thiserror::Error)]
pub enum SignInError {
  #[error("the issuer did not answer: {0}")]
  Transport(#[from] reqwest::Error),
  #[error("the issuer refused the grant: {0}")]
  Refused(String),
  #[error("the issuer gave an answer that this client cannot read: {0}")]
  BadAnswer(String),
  #[error("the address is not valid: {0}")]
  BadAddress(String),
  #[error("the browser came back with a state of another sign-in")]
  StateMismatch,
  #[error("the browser came back with no code: {0}")]
  NoCode(String),
  #[error("no browser came back in time")]
  TimedOut,
  #[error("the loopback port is not free: {0}")]
  Port(std::io::Error),
  #[error("the token file: {0}")]
  File(String),
}

/// The challenge of `verifier`: base64url of its SHA-256, with no padding.
pub fn pkce_challenge(verifier: &str) -> String {
  URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// The endpoints of `issuer`, from `<issuer>/.well-known/openid-configuration`.
pub async fn discover(issuer: &str) -> Result<Endpoints, SignInError> {
  let url = format!("{}/.well-known/openid-configuration", issuer.trim_end_matches('/'));
  let response = reqwest::get(url).await?;
  let status = response.status();
  let text = response.text().await?;
  if !status.is_success() {
    return Err(SignInError::Refused(format!("discovery gave {status}")));
  }
  serde_json::from_str(&text).map_err(|err| SignInError::BadAnswer(err.to_string()))
}

/// The address that the browser opens: a code, with the challenge, the state and the resource.
pub fn authorize_url(authorization_endpoint: &str, redirect_uri: &str, pkce: &Pkce, resource: &str) -> Result<Url, SignInError> {
  let mut url = Url::parse(authorization_endpoint).map_err(|_| SignInError::BadAddress(authorization_endpoint.to_owned()))?;
  url.query_pairs_mut().append_pair("response_type", "code").append_pair("client_id", CLIENT_ID).append_pair("redirect_uri", redirect_uri).append_pair("scope", "openid").append_pair("code_challenge", &pkce.challenge()).append_pair("code_challenge_method", "S256").append_pair("state", &pkce.state).append_pair("resource", resource);
  Ok(url)
}

/// Listens on `127.0.0.1:<port>` for one redirect of the browser. Gives the port and the code
/// of `state`. Port 0 takes a free port, for a test; the app uses [`REDIRECT_PORT`].
pub async fn wait_for_code(state: &str, timeout: Duration) -> Result<(u16, oneshot::Receiver<Result<String, SignInError>>), SignInError> {
  wait_for_code_on(0, state, timeout).await
}

/// [`wait_for_code`] on a given port.
pub async fn wait_for_code_on(port: u16, state: &str, timeout: Duration) -> Result<(u16, oneshot::Receiver<Result<String, SignInError>>), SignInError> {
  let listener = TcpListener::bind(("127.0.0.1", port)).await.map_err(SignInError::Port)?;
  let port = listener.local_addr().map_err(SignInError::Port)?.port();
  let (send, receive) = oneshot::channel();
  let expected = state.to_owned();
  tokio::spawn(async move {
    let outcome = match tokio::time::timeout(timeout, accept_redirect(&listener, &expected)).await {
      Ok(outcome) => outcome,
      Err(_) => Err(SignInError::TimedOut),
    };
    let _ = send.send(outcome);
  });
  Ok((port, receive))
}

/// The tokens of `code`.
pub async fn exchange_code(token_endpoint: &str, code: &str, verifier: &str, redirect_uri: &str, resource: &str) -> Result<Tokens, SignInError> {
  let form = [("grant_type", "authorization_code"), ("code", code), ("code_verifier", verifier), ("redirect_uri", redirect_uri), ("client_id", CLIENT_ID), ("resource", resource)];
  let answer = grant(token_endpoint, &form).await?;
  Ok(answer.into_tokens(None))
}

/// New tokens from `refresh_token`. The issuer may give no new refresh token: the old one stays.
pub async fn refresh(token_endpoint: &str, refresh_token: &str, resource: &str) -> Result<Tokens, SignInError> {
  let form = [("grant_type", "refresh_token"), ("refresh_token", refresh_token), ("client_id", CLIENT_ID), ("resource", resource)];
  let answer = grant(token_endpoint, &form).await?;
  Ok(answer.into_tokens(Some(refresh_token)))
}

impl Pkce {
  pub fn new() -> Self {
    Self { verifier: random_text(), state: random_text() }
  }

  pub fn challenge(&self) -> String {
    pkce_challenge(&self.verifier)
  }
}

impl Default for Pkce {
  fn default() -> Self {
    Self::new()
  }
}

impl TokenFile {
  pub fn in_data_root(data_root: &Path) -> Self {
    Self { path: data_root.join("credentials").join(TOKEN_FILENAME) }
  }

  pub fn path(&self) -> &Path {
    &self.path
  }

  /// The saved tokens, or `None` when there is no file.
  pub fn load(&self) -> Result<Option<StoredTokens>, SignInError> {
    match std::fs::read_to_string(&self.path) {
      Ok(text) => toml::from_str(&text).map(Some).map_err(|err| SignInError::File(err.to_string())),
      Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
      Err(err) => Err(SignInError::File(err.to_string())),
    }
  }

  /// Writes the tokens atomically, readable only by this user.
  pub fn save(&self, tokens: &StoredTokens) -> Result<(), SignInError> {
    let dir = self.path.parent().ok_or_else(|| SignInError::File("no credentials directory".into()))?;
    std::fs::create_dir_all(dir).map_err(|err| SignInError::File(err.to_string()))?;
    let text = toml::to_string(tokens).map_err(|err| SignInError::File(err.to_string()))?;
    let mut file = tempfile::NamedTempFile::new_in(dir).map_err(|err| SignInError::File(err.to_string()))?;
    restrict(file.path())?;
    file.write_all(text.as_bytes()).map_err(|err| SignInError::File(err.to_string()))?;
    file.persist(&self.path).map_err(|err| SignInError::File(err.to_string()))?;
    Ok(())
  }

  /// Removes the tokens: the owner signs out.
  pub fn clear(&self) -> Result<(), SignInError> {
    match std::fs::remove_file(&self.path) {
      Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(SignInError::File(err.to_string())),
      _ => Ok(()),
    }
  }
}

impl fmt::Debug for Tokens {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("Tokens").field("access_token", &"<hidden>").field("maybe_refresh_token", &self.maybe_refresh_token.as_ref().map(|_| "<hidden>")).field("expires_at", &self.expires_at).finish()
  }
}

impl fmt::Debug for StoredTokens {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("StoredTokens").field("api_url", &self.api_url).field("issuer", &self.issuer).field("access_token", &"<hidden>").field("maybe_refresh_token", &self.maybe_refresh_token.as_ref().map(|_| "<hidden>")).field("expires_at", &self.expires_at).finish()
  }
}

/// The answer of a token endpoint.
#[derive(Deserialize)]
struct GrantAnswer {
  access_token: String,
  #[serde(default)]
  refresh_token: Option<String>,
  #[serde(default)]
  expires_in: Option<i64>,
}

/// The error of a token endpoint (RFC 6749, section 5.2).
#[derive(Deserialize)]
struct GrantRefusal {
  error: String,
  #[serde(default)]
  error_description: Option<String>,
}

impl GrantAnswer {
  fn into_tokens(self, maybe_old_refresh: Option<&str>) -> Tokens {
    let expires_at = chrono::Utc::now().timestamp() + self.expires_in.unwrap_or(0);
    Tokens { access_token: self.access_token, maybe_refresh_token: self.refresh_token.or_else(|| maybe_old_refresh.map(str::to_owned)), expires_at }
  }
}

async fn grant(token_endpoint: &str, form: &[(&str, &str)]) -> Result<GrantAnswer, SignInError> {
  let response = reqwest::Client::new().post(token_endpoint).form(form).send().await?;
  let status = response.status();
  let text = response.text().await?;
  if !status.is_success() {
    let reason = serde_json::from_str::<GrantRefusal>(&text).map(|r| format!("{}: {}", r.error, r.error_description.unwrap_or_default())).unwrap_or_else(|_| status.to_string());
    return Err(SignInError::Refused(reason));
  }
  serde_json::from_str(&text).map_err(|err| SignInError::BadAnswer(err.to_string()))
}

/// Accepts connections until one is a redirect to [`REDIRECT_PATH`]. Answers the browser with a
/// short page, and gives the code when the state is right.
async fn accept_redirect(listener: &TcpListener, expected_state: &str) -> Result<String, SignInError> {
  loop {
    let (mut socket, _) = listener.accept().await.map_err(SignInError::Port)?;
    let Some(target) = read_target(&mut socket).await else {
      continue;
    };
    let Ok(url) = Url::parse(&format!("http://127.0.0.1{target}")) else {
      continue;
    };
    if url.path() != REDIRECT_PATH {
      let _ = socket.write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").await;
      continue;
    }
    let pairs: Vec<(String, String)> = url.query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
    let get = |name: &str| pairs.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());
    let outcome = match (get("state"), get("code"), get("error")) {
      (Some(state), _, _) if state != expected_state => Err(SignInError::StateMismatch),
      (_, _, Some(error)) => Err(SignInError::NoCode(error)),
      (_, Some(code), None) => Ok(code),
      _ => Err(SignInError::NoCode("the redirect has no code".into())),
    };
    let page = if outcome.is_ok() { DONE_PAGE } else { REFUSED_PAGE };
    let head = format!("HTTP/1.1 200 OK\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", page.len());
    let _ = socket.write_all(head.as_bytes()).await;
    let _ = socket.write_all(page.as_bytes()).await;
    let _ = socket.shutdown().await;
    if let Err(err) = &outcome {
      warn!("The curu sign-in redirect was refused: {err}");
    }
    return outcome;
  }
}

/// The request target of one HTTP request, for example `/callback?code=x&state=y`.
async fn read_target(socket: &mut tokio::net::TcpStream) -> Option<String> {
  let mut data = Vec::new();
  let mut buffer = [0u8; 2048];
  while !data.windows(2).any(|w| w == b"\r\n") {
    let read = socket.read(&mut buffer).await.ok()?;
    if read == 0 || data.len() > 16 * 1024 {
      return None;
    }
    data.extend_from_slice(&buffer[..read]);
  }
  let line = String::from_utf8_lossy(&data);
  let mut parts = line.split(' ');
  (parts.next()? == "GET").then(|| parts.next().map(str::to_owned))?
}

fn random_text() -> String {
  let mut bytes = [0u8; RANDOM_BYTES];
  rand::rng().fill_bytes(&mut bytes);
  URL_SAFE_NO_PAD.encode(bytes)
}

#[cfg(unix)]
fn restrict(path: &Path) -> Result<(), SignInError> {
  use std::os::unix::fs::PermissionsExt;
  std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(|err| SignInError::File(err.to_string()))
}

#[cfg(not(unix))]
fn restrict(_path: &Path) -> Result<(), SignInError> {
  Ok(())
}
