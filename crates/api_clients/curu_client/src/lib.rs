//! A client of curu serve, the generation service of the owner's own GPUs (SADR-010 of
//! curu-stack). The fork of ArtCraft sends each render to curu serve, and reads each output from
//! it. It calls no ComfyUI and no hosted ArtCraft service.
//!
//! The routes: `POST /references` (a picture with its role), `POST /jobs` (the step kind
//! `render`), `GET /jobs/{job_id}` (the state and the result), `GET /families` (the families
//! that curu can render now) and `GET /media/{content_hash}` (the bytes of an output, from
//! curu-catalog). Each request sends `Authorization: Bearer`.

pub mod sign_in;

use std::fmt;

use reqwest::multipart::{Form, Part};
use reqwest::{Client, Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

/// The prefix and the length of a content hash of curu-catalog.
const CONTENT_HASH_PREFIX: &str = "blake3:v1:";
const CONTENT_HASH_HEX_LEN: usize = 64;

/// A client of one curu serve, with one access token.
#[derive(Clone)]
pub struct CuruClient {
  base: Url,
  token: String,
  http: Client,
}

/// The input of a `render` job (`contracts/render.md` of curu spec 1884). A value that is
/// `None` is not sent, so curu uses the default of the template.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct RenderRequest {
  pub prompt: String,
  #[serde(skip_serializing_if = "String::is_empty")]
  pub negative_prompt: String,
  pub architecture_family: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub width: Option<u32>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub height: Option<u32>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub steps: Option<u32>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub seed: Option<u64>,
  /// Each reference as `POST /references` gave it.
  #[serde(skip_serializing_if = "Vec::is_empty")]
  pub references: Vec<Value>,
  #[serde(skip_serializing_if = "std::ops::Not::not")]
  pub dry_run: bool,
}

/// A job as `GET /jobs/{job_id}` gives it.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Job {
  pub job_id: String,
  #[serde(default)]
  pub step_kind: String,
  pub state: JobState,
  #[serde(default, rename = "run_id")]
  pub maybe_run_id: Option<String>,
  #[serde(default)]
  pub result: Option<Value>,
  #[serde(default)]
  pub error: Option<JobError>,
}

/// The state of a job. A state that this client does not know is kept in `Other`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JobState {
  Queued,
  Running,
  Waiting,
  Blocked,
  Succeeded,
  Failed,
  Cancelled,
  Other(String),
}

/// Why a job failed, as curu names it.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct JobError {
  pub kind: String,
  pub message: String,
}

/// The result of a `render` job.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct RenderResult {
  #[serde(default)]
  pub run_id: Option<String>,
  pub dry_run: bool,
  pub route: RenderRoute,
  #[serde(default)]
  pub backend: Option<String>,
  #[serde(default)]
  pub seed: Option<u64>,
  #[serde(default)]
  pub outputs: Vec<RenderOutput>,
}

/// The template that served a render.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct RenderRoute {
  pub family: String,
  pub task: String,
  pub template: String,
}

/// One output of a render.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct RenderOutput {
  pub artefact_id: String,
  pub media_type: String,
  pub checksum: String,
  /// The id of the output in curu-catalog. Null when the content store did not take it.
  #[serde(default)]
  pub content_hash: Option<String>,
}

/// One family that a running backend of curu serve can render now (`GET /families`).
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Family {
  pub name: String,
  /// The reference roles that a template route of the family takes.
  #[serde(default)]
  pub roles: Vec<String>,
  /// The size of the template. None: the template keeps its own size.
  #[serde(default)]
  pub width: Option<u32>,
  #[serde(default)]
  pub height: Option<u32>,
  #[serde(default)]
  pub steps: Option<u32>,
}

#[derive(Deserialize)]
struct FamilyList {
  families: Vec<Family>,
}

/// The bytes of one output.
#[derive(Clone, Debug, PartialEq)]
pub struct Media {
  pub bytes: Vec<u8>,
  pub content_type: Option<String>,
}

/// The role of a reference picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReferenceRole {
  Style,
  Composition,
}

/// Why a call of curu serve failed.
#[derive(Debug, thiserror::Error)]
pub enum CuruError {
  #[error("the address of curu serve must be http or https: {0}")]
  BadAddress(String),
  #[error("not a content hash of curu-catalog: {0}")]
  BadContentHash(String),
  #[error("curu serve refused the request ({status}): {detail}")]
  Refused { status: u16, detail: String },
  #[error("curu serve did not answer: {0}")]
  Transport(#[from] reqwest::Error),
  #[error("curu serve gave an answer that this client cannot read: {0}")]
  BadAnswer(String),
}

impl CuruClient {
  /// A client of the curu serve at `base_url`, for example `https://api.curu.localhost`.
  pub fn new(base_url: &str, token: &str) -> Result<Self, CuruError> {
    let mut base = Url::parse(base_url).map_err(|_| CuruError::BadAddress(base_url.to_owned()))?;
    if !matches!(base.scheme(), "http" | "https") {
      return Err(CuruError::BadAddress(base_url.to_owned()));
    }
    if !base.path().ends_with('/') {
      let path = format!("{}/", base.path());
      base.set_path(&path);
    }
    Ok(Self { base, token: token.to_owned(), http: Client::new() })
  }

  /// Queues one render, and gives its job id.
  pub async fn submit_render(&self, request: &RenderRequest) -> Result<String, CuruError> {
    #[derive(Deserialize)]
    struct Queued {
      job_id: String,
    }
    let body = serde_json::json!({ "step_kind": "render", "input": request });
    let response = self.http.post(self.url("jobs")?).bearer_auth(&self.token).json(&body).send().await?;
    let queued: Queued = read_json(response).await?;
    Ok(queued.job_id)
  }

  /// The job `job_id`.
  pub async fn job(&self, job_id: &str) -> Result<Job, CuruError> {
    let url = self.url(&format!("jobs/{}", path_segment(job_id)))?;
    let response = self.http.get(url).bearer_auth(&self.token).send().await?;
    read_json(response).await
  }

  /// The families that a running backend can render now.
  pub async fn families(&self) -> Result<Vec<Family>, CuruError> {
    let response = self.http.get(self.url("families")?).bearer_auth(&self.token).send().await?;
    read_json::<FamilyList>(response).await.map(|list| list.families)
  }

  /// The bytes of the output `content_hash`.
  pub async fn media(&self, content_hash: &str) -> Result<Media, CuruError> {
    if !is_content_hash(content_hash) {
      return Err(CuruError::BadContentHash(content_hash.to_owned()));
    }
    let response = self.http.get(self.url(&format!("media/{content_hash}"))?).bearer_auth(&self.token).send().await?;
    let response = check(response).await?;
    let content_type = response.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).map(str::to_owned);
    Ok(Media { bytes: response.bytes().await?.to_vec(), content_type })
  }

  /// Sends one picture with its role, and gives the reference that a render takes.
  pub async fn upload_reference(&self, file_name: &str, bytes: Vec<u8>, role: ReferenceRole) -> Result<Value, CuruError> {
    let form = Form::new().text("role", role.to_string()).part("file", Part::bytes(bytes).file_name(file_name.to_owned()));
    let response = self.http.post(self.url("references")?).bearer_auth(&self.token).multipart(form).send().await?;
    read_json(response).await
  }

  fn url(&self, path: &str) -> Result<Url, CuruError> {
    self.base.join(path).map_err(|_| CuruError::BadAddress(format!("{}{path}", self.base)))
  }
}

impl Job {
  /// The result as a render result, or `None` while the job has no result.
  pub fn render_result(&self) -> Option<Result<RenderResult, CuruError>> {
    self.result.as_ref().map(|value| serde_json::from_value(value.clone()).map_err(|err| CuruError::BadAnswer(err.to_string())))
  }
}

impl JobState {
  /// True when the job never changes again.
  pub fn is_finished(&self) -> bool {
    matches!(self, JobState::Succeeded | JobState::Failed | JobState::Cancelled)
  }
}

impl<'de> Deserialize<'de> for JobState {
  fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
    let name = String::deserialize(deserializer)?;
    Ok(match name.as_str() {
      "queued" => JobState::Queued,
      "running" => JobState::Running,
      "waiting" => JobState::Waiting,
      "blocked" => JobState::Blocked,
      "succeeded" => JobState::Succeeded,
      "failed" => JobState::Failed,
      "cancelled" => JobState::Cancelled,
      _ => JobState::Other(name),
    })
  }
}

impl fmt::Display for ReferenceRole {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str(match self {
      ReferenceRole::Style => "style",
      ReferenceRole::Composition => "composition",
    })
  }
}

impl RenderRequest {
  /// A request with a prompt and a family, and the defaults of the template.
  pub fn new(prompt: &str, architecture_family: &str) -> Self {
    Self { prompt: prompt.to_owned(), architecture_family: architecture_family.to_owned(), ..Self::default() }
  }
}

async fn read_json<T: serde::de::DeserializeOwned>(response: Response) -> Result<T, CuruError> {
  let response = check(response).await?;
  let text = response.text().await?;
  serde_json::from_str(&text).map_err(|err| CuruError::BadAnswer(err.to_string()))
}

/// The answer, or `Refused` with the `detail` of curu for a status that is not a success.
async fn check(response: Response) -> Result<Response, CuruError> {
  let status = response.status();
  if status.is_success() {
    return Ok(response);
  }
  let text = response.text().await.unwrap_or_default();
  Err(CuruError::Refused { status: status.as_u16(), detail: detail_of(status, &text) })
}

fn detail_of(status: StatusCode, text: &str) -> String {
  serde_json::from_str::<Value>(text).ok().and_then(|v| v.get("detail").map(|d| d.as_str().map_or_else(|| d.to_string(), str::to_owned))).unwrap_or_else(|| if text.is_empty() { status.to_string() } else { text.to_owned() })
}

fn is_content_hash(value: &str) -> bool {
  value.strip_prefix(CONTENT_HASH_PREFIX).is_some_and(|hex| hex.len() == CONTENT_HASH_HEX_LEN && hex.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()))
}

/// A job id as one path segment: anything else is escaped, so it cannot leave `/jobs/`.
fn path_segment(value: &str) -> String {
  value.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.:".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}
