//! Generating on the owner's own GPUs through curu serve (SADR-010 of curu-stack).
//!
//! Results go into a local library folder, named by their content hash in curu-catalog. They
//! never go to the hosted ArtCraft library.

use std::path::{Path, PathBuf};

use curu_client::sign_in::{Pkce, REDIRECT_PATH, REDIRECT_PORT, StoredTokens, TokenFile, authorize_url, discover, exchange_code, refresh, wait_for_code_on};
use curu_client::{CuruClient, CuruError, JobState, RenderRequest};
use log::warn;
use serde_json::{Map, Value};

use crate::feed::types::{FeedItem, MediaKind};
use crate::models::ModelInfo;

/// The image families that the page can offer on curu, with their names. `GET /families` says
/// which of them a backend renders now; it does not say which make images, so this list does.
const IMAGE_FAMILIES: [(&str, &str); 14] = [
  ("anima-qwen-image", "Anima Qwen Image (curu)"),
  ("chroma", "Chroma (curu)"),
  ("flux-klein", "FLUX Klein (curu)"),
  ("flux1", "FLUX.1 (curu)"),
  ("flux2", "FLUX.2 (curu)"),
  ("flux3-klein", "FLUX.3 Klein (curu)"),
  ("hidream", "HiDream (curu)"),
  ("krea2", "Krea 2 (curu)"),
  ("lumina2", "Lumina 2 (curu)"),
  ("omnigen2", "OmniGen2 (curu)"),
  ("qwen-image", "Qwen Image (curu)"),
  ("sd35", "SD 3.5 (curu)"),
  ("sdxl", "SDXL (curu)"),
  ("z-image", "Z-Image (curu)"),
];
/// The families that the page offers when curu serve cannot give its list.
const FALLBACK_FAMILIES: [&str; 2] = ["flux2", "sdxl"];
/// The prefix of a model id that names a curu family, for example `curu:flux2`.
pub const MODEL_PREFIX: &str = "curu:";
/// A token closer than this to its expiry is refreshed before use.
const REFRESH_MARGIN_SECS: i64 = 60;
const CONTENT_HASH_PREFIX: &str = "blake3:v1:";
/// How long the browser sign-in may take.
const SIGN_IN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// What one look at a curu job found.
#[derive(Debug)]
pub enum CuruPoll {
  /// Still running, or curu could not be reached: look again later.
  Pending,
  /// Finished: the files of its outputs in the local library.
  Done(Vec<PathBuf>),
  /// Finished with no result, with curu's reason.
  Failed(String),
}

/// The public addresses of one curu stack: curu serve and its rauthy.
#[derive(Clone, Debug, PartialEq)]
pub struct StackUrls {
  pub api_url: String,
  pub issuer: String,
}

/// The curu sign-in that the app keeps in its data root.
#[derive(Clone)]
pub struct CuruAccount {
  file: TokenFile,
}

/// The local folder that holds what curu made.
#[derive(Clone)]
pub struct CuruLibrary {
  dir: PathBuf,
}

impl CuruAccount {
  pub fn new(data_root: &Path) -> Self {
    Self { file: TokenFile::in_data_root(data_root) }
  }

  /// A client for curu serve, after a refresh when the token is near its expiry; `None` when
  /// nobody signed in to curu.
  pub async fn client(&self) -> Result<Option<CuruClient>, String> {
    let Some(mut stored) = self.file.load().map_err(|err| err.to_string())? else {
      return Ok(None);
    };
    if stored.expires_at - chrono::Utc::now().timestamp() < REFRESH_MARGIN_SECS {
      let Some(refresh_token) = stored.maybe_refresh_token.clone() else {
        return Err("The curu sign-in has expired. Sign in to curu again.".to_owned());
      };
      let endpoints = discover(&stored.issuer).await.map_err(|err| err.to_string())?;
      let tokens = refresh(&endpoints.token_endpoint, &refresh_token, &stored.api_url).await.map_err(|err| err.to_string())?;
      stored.access_token = tokens.access_token;
      stored.maybe_refresh_token = tokens.maybe_refresh_token.or(Some(refresh_token));
      stored.expires_at = tokens.expires_at;
      self.file.save(&stored).map_err(|err| err.to_string())?;
    }
    CuruClient::new(&stored.api_url, &stored.access_token).map(Some).map_err(|err| err.to_string())
  }

  /// The address of curu serve of the saved sign-in, or `None` with no sign-in.
  pub fn api_url(&self) -> Option<String> {
    self.file.load().ok().flatten().map(|stored| stored.api_url)
  }

  pub fn sign_out(&self) -> Result<(), String> {
    self.file.clear().map_err(|err| err.to_string())
  }
}

impl StackUrls {
  /// The addresses of the stack at `domain`, as curu-stack's edge names them:
  /// `api.<domain>` and `auth.<domain>`.
  pub fn from_domain(domain: &str) -> Result<Self, String> {
    let domain = domain.trim();
    let valid = !domain.is_empty() && domain.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
    if !valid {
      return Err(format!("Not a domain: {domain}. Give a name such as curu.example.com."));
    }
    Ok(Self { api_url: format!("https://api.{domain}"), issuer: format!("https://auth.{domain}/auth/v1") })
  }
}

impl CuruLibrary {
  pub fn in_data_root(data_root: &Path) -> Self {
    Self { dir: data_root.join("curu-library") }
  }

  /// Writes one output as `<content hash>.<ext>`. A file that is already there is kept: the same
  /// hash is the same bytes.
  pub fn save(&self, content_hash: &str, content_type: Option<&str>, bytes: &[u8]) -> std::io::Result<PathBuf> {
    let Some(hex) = content_hash.strip_prefix(CONTENT_HASH_PREFIX).filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))) else {
      return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("not a content hash: {content_hash}")));
    };
    let path = self.dir.join(format!("blake3-v1-{hex}.{}", extension(content_type)));
    if path.exists() {
      return Ok(path);
    }
    std::fs::create_dir_all(&self.dir)?;
    let mut file = tempfile::NamedTempFile::new_in(&self.dir)?;
    std::io::Write::write_all(&mut file, bytes)?;
    file.persist(&path).map_err(|err| err.error)?;
    Ok(path)
  }

  /// Deletes one file of the library. A path outside the library is refused.
  pub fn delete(&self, path: &Path) -> std::io::Result<()> {
    let inside = path.parent().is_some_and(|parent| parent == self.dir) && path.file_name().is_some_and(|n| n.to_string_lossy().starts_with("blake3-v1-"));
    if !inside {
      return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, format!("{} is not a file of the curu library", path.display())));
    }
    std::fs::remove_file(path)
  }

  /// The files of the library as image feed items, newest first.
  pub fn items(&self) -> Vec<FeedItem> {
    let Ok(entries) = std::fs::read_dir(&self.dir) else {
      return Vec::new();
    };
    let mut items: Vec<FeedItem> = entries.filter_map(Result::ok).filter(|e| e.file_name().to_string_lossy().starts_with("blake3-v1-")).filter_map(|e| library_item(&e.path())).collect();
    items.sort_by_key(|i| std::cmp::Reverse(i.created_at));
    items
  }
}

/// The image models of the fallback families, for when curu serve cannot give its list.
pub fn curu_models() -> Vec<ModelInfo> {
  FALLBACK_FAMILIES.iter().filter_map(|family| image_model(family)).collect()
}

/// The image models of the families that curu serve lists: one image for each job, with no
/// references. A family that does not make images is left out.
pub fn family_models(families: &[curu_client::Family]) -> Vec<ModelInfo> {
  let mut models: Vec<ModelInfo> = families.iter().filter_map(|f| image_model(&f.name)).collect();
  models.sort_by(|a, b| a.id.cmp(&b.id));
  models
}

/// The models to offer: the list of curu serve, or the fallback list when it cannot give one.
pub async fn load_models(client: &CuruClient) -> Vec<ModelInfo> {
  match client.families().await {
    Ok(families) => family_models(&families),
    Err(err) => {
      warn!("Reading the curu family list failed, so the fallback list shows: {err}");
      curu_models()
    },
  }
}

fn image_model(family: &str) -> Option<ModelInfo> {
  let (family, name) = IMAGE_FAMILIES.iter().find(|(f, _)| *f == family)?;
  Some(ModelInfo { id: format!("{MODEL_PREFIX}{family}"), name: (*name).to_owned(), description: "Renders on your own GPUs through curu".to_owned(), creator: "curu".to_owned(), family: (*family).to_owned(), prompt_supported: true, batch_sizes: vec![1], batch_default: 1, ..Default::default() })
}

/// Signs in to the curu stack in the system browser, on the redirect port that rauthy knows.
pub async fn sign_in(data_root: &Path, urls: &StackUrls) -> Result<(), String> {
  sign_in_on(data_root, urls, REDIRECT_PORT, |url| {
    if let Err(err) = open::that(url) {
      warn!("Couldn't open the browser for the curu sign-in: {err}");
    }
  })
  .await
}

/// The sign-in with PKCE (RFC 7636) and a loopback redirect (RFC 8252) on `port`; `open` shows
/// the authorization page. The token is for curu serve only (RFC 8707).
pub async fn sign_in_on(data_root: &Path, urls: &StackUrls, port: u16, open: impl FnOnce(&str)) -> Result<(), String> {
  let endpoints = discover(&urls.issuer).await.map_err(|err| err.to_string())?;
  let pkce = Pkce::new();
  let (port, code) = wait_for_code_on(port, &pkce.state, SIGN_IN_TIMEOUT).await.map_err(|err| err.to_string())?;
  let redirect_uri = format!("http://127.0.0.1:{port}{REDIRECT_PATH}");
  let url = authorize_url(&endpoints.authorization_endpoint, &redirect_uri, &pkce, &urls.api_url).map_err(|err| err.to_string())?;
  open(url.as_str());
  let code = code.await.map_err(|_| "The curu sign-in stopped".to_owned())?.map_err(|err| err.to_string())?;
  let tokens = exchange_code(&endpoints.token_endpoint, &code, &pkce.verifier, &redirect_uri, &urls.api_url).await.map_err(|err| err.to_string())?;
  let stored = StoredTokens { api_url: urls.api_url.clone(), issuer: urls.issuer.clone(), access_token: tokens.access_token, maybe_refresh_token: tokens.maybe_refresh_token, expires_at: tokens.expires_at };
  TokenFile::in_data_root(data_root).save(&stored).map_err(|err| err.to_string())
}

/// The render request of the page fields. Only values that the page gives go to curu; the
/// template of the family has defaults for the rest.
pub fn render_request(fields: &Map<String, Value>) -> Result<RenderRequest, String> {
  let model = fields.get("model").and_then(Value::as_str).unwrap_or_default();
  let Some(family) = model.strip_prefix(MODEL_PREFIX).filter(|f| !f.is_empty()) else {
    return Err(format!("{model} is not a curu model"));
  };
  let prompt = fields.get("prompt").and_then(Value::as_str).unwrap_or_default().trim();
  if prompt.is_empty() {
    return Err("Write a prompt first".to_owned());
  }
  let mut request = RenderRequest::new(prompt, family);
  request.negative_prompt = fields.get("negative_prompt").and_then(Value::as_str).unwrap_or_default().to_owned();
  request.seed = fields.get("seed").and_then(Value::as_u64);
  request.steps = number(fields, "steps");
  request.width = number(fields, "width");
  request.height = number(fields, "height");
  Ok(request)
}

/// Looks at one curu job, and brings each output of a finished job into the library.
pub async fn poll_job(client: &CuruClient, job_id: &str, library: &CuruLibrary) -> CuruPoll {
  let job = match client.job(job_id).await {
    Ok(job) => job,
    Err(err) => return retry_or_fail(job_id, err),
  };
  match job.state {
    JobState::Succeeded => {},
    JobState::Failed | JobState::Cancelled => {
      return CuruPoll::Failed(match job.error {
        Some(error) => format!("curu: {}: {}", error.kind, error.message),
        None => format!("curu: the job is {:?} and gave no reason", job.state),
      });
    },
    _ => return CuruPoll::Pending,
  }
  let result = match job.render_result() {
    Some(Ok(result)) => result,
    Some(Err(err)) => return CuruPoll::Failed(format!("curu: {err}")),
    None => return CuruPoll::Failed("curu: the job finished with no result".to_owned()),
  };
  let mut files = Vec::new();
  for output in result.outputs {
    let Some(hash) = output.content_hash else {
      return CuruPoll::Failed(format!("curu: the output {} is not in the content store of curu-catalog", output.artefact_id));
    };
    let media = match client.media(&hash).await {
      Ok(media) => media,
      Err(err) => return retry_or_fail(job_id, err),
    };
    match library.save(&hash, media.content_type.as_deref().or(Some(&output.media_type)), &media.bytes) {
      Ok(path) => files.push(path),
      Err(err) => {
        warn!("Saving curu output {hash} failed (will retry): {err}");
        return CuruPoll::Pending;
      },
    }
  }
  if files.is_empty() {
    return CuruPoll::Failed("curu: the job finished with no outputs".to_owned());
  }
  CuruPoll::Done(files)
}

/// A fault of the network is retried; a refusal or an answer that this app cannot read fails.
fn retry_or_fail(job_id: &str, err: CuruError) -> CuruPoll {
  match err {
    CuruError::Transport(_) => {
      warn!("Polling curu job {job_id} failed (will retry): {err}");
      CuruPoll::Pending
    },
    CuruError::Refused { status, .. } if status >= 500 => {
      warn!("Polling curu job {job_id} failed (will retry): {err}");
      CuruPoll::Pending
    },
    other => CuruPoll::Failed(format!("curu: {other}")),
  }
}

/// The file of a feed item that lives on this computer, or `None` for a hosted file.
pub fn local_path(item: &FeedItem) -> Option<PathBuf> {
  item.full_url.strip_prefix("file://").map(PathBuf::from)
}

/// One library file as a feed item; its file name is its token.
pub fn library_item(path: &Path) -> Option<FeedItem> {
  let name = path.file_name()?.to_str()?;
  let created_at = std::fs::metadata(path).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs() as i64);
  let url = format!("file://{}", path.display());
  Some(FeedItem { token: format!("{MODEL_PREFIX}{name}"), kind: MediaKind::Image, title: None, thumbnail: Some(url.clone()), full_url: url, created_at, model_id: None, prompt_token: None, batch_token: None, duration_secs: None, animated: None })
}

fn number(fields: &Map<String, Value>, key: &str) -> Option<u32> {
  fields.get(key).and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok())
}

fn extension(content_type: Option<&str>) -> &'static str {
  match content_type.map(|t| t.split(';').next().unwrap_or("").trim()) {
    Some("image/png") => "png",
    Some("image/jpeg") => "jpg",
    Some("image/webp") => "webp",
    Some("video/mp4") => "mp4",
    _ => "bin",
  }
}

#[cfg(test)]
mod tests {
  use std::sync::{Arc, Mutex};

  use serde_json::{Map, Value, json};
  use tokio::io::{AsyncReadExt, AsyncWriteExt};
  use tokio::net::TcpListener;

  use super::*;

  const HASH: &str = "blake3:v1:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

  mod request_tests {
    use super::*;

    #[test]
    fn the_page_fields_become_a_render_request_of_the_family() {
      let request = render_request(&fields(json!({ "model": "curu:flux2", "prompt": "a lighthouse", "seed": 7, "steps": 12, "width": 1024, "height": 768 }))).unwrap();
      assert_eq!((request.architecture_family.as_str(), request.prompt.as_str()), ("flux2", "a lighthouse"));
      assert_eq!((request.seed, request.steps, request.width, request.height), (Some(7), Some(12), Some(1024), Some(768)));
    }

    #[test]
    fn a_value_that_the_page_does_not_give_stays_with_curu() {
      let request = render_request(&fields(json!({ "model": "curu:sdxl", "prompt": "a fox", "aspect_ratio": "wide_sixteen_by_nine" }))).unwrap();
      assert_eq!((request.seed, request.steps, request.width, request.height), (None, None, None, None));
    }

    #[test]
    fn a_model_of_another_provider_or_no_prompt_is_refused() {
      assert!(render_request(&fields(json!({ "model": "flux_1_dev", "prompt": "a fox" }))).is_err());
      assert!(render_request(&fields(json!({ "model": "curu:flux2", "prompt": "  " }))).is_err());
    }
  }

  mod library_tests {
    use super::*;

    #[test]
    fn an_output_goes_to_a_file_named_by_its_content_hash_and_a_second_save_keeps_it() {
      let dir = tempfile::tempdir().unwrap();
      let library = CuruLibrary::in_data_root(dir.path());

      let first = library.save(HASH, Some("image/png"), b"one").unwrap();
      let again = library.save(HASH, Some("image/png"), b"one").unwrap();

      assert_eq!(first, again);
      assert!(first.starts_with(dir.path().join("curu-library")));
      assert_eq!(first.extension().and_then(|e| e.to_str()), Some("png"));
      assert_eq!(std::fs::read(&first).unwrap(), b"one");
    }

    #[test]
    fn a_hash_that_is_not_a_content_hash_never_names_a_file() {
      let dir = tempfile::tempdir().unwrap();
      assert!(CuruLibrary::in_data_root(dir.path()).save("../../etc/x", Some("image/png"), b"x").is_err());
    }
  }

  mod poll_tests {
    use super::*;

    #[tokio::test]
    async fn a_finished_job_brings_each_output_into_the_local_library() {
      let job = json!({ "job_id": "job-1", "state": "succeeded", "result": { "dry_run": false, "route": { "family": "flux2", "task": "text_to_image", "template": "t" }, "outputs": [{ "artefact_id": "a", "media_type": "image/png", "checksum": "c", "content_hash": HASH }] } });
      let fake = Fake::start(vec![(200, "application/json", job.to_string().into_bytes()), (200, "image/png", b"png-bytes".to_vec())]).await;
      let dir = tempfile::tempdir().unwrap();
      let library = CuruLibrary::in_data_root(dir.path());

      let poll = poll_job(&client(&fake), "job-1", &library).await;

      let CuruPoll::Done(files) = poll else { panic!("expected Done, got {poll:?}") };
      assert_eq!(files.len(), 1);
      assert_eq!(std::fs::read(&files[0]).unwrap(), b"png-bytes");
      assert_eq!(fake.lines(), vec!["GET /jobs/job-1".to_owned(), format!("GET /media/{HASH}")]);
    }

    #[tokio::test]
    async fn a_failed_job_gives_the_kind_and_the_reason_of_curu() {
      let job = json!({ "job_id": "job-2", "state": "failed", "error": { "kind": "NoBackendError", "message": "no running backend can render the family flux2" } });
      let fake = Fake::start(vec![(200, "application/json", job.to_string().into_bytes())]).await;
      let dir = tempfile::tempdir().unwrap();

      let poll = poll_job(&client(&fake), "job-2", &CuruLibrary::in_data_root(dir.path())).await;

      let CuruPoll::Failed(reason) = poll else { panic!("expected Failed, got {poll:?}") };
      assert!(reason.contains("NoBackendError") && reason.contains("flux2"));
    }

    #[tokio::test]
    async fn a_running_job_or_an_unreachable_curu_stays_pending() {
      let fake = Fake::start(vec![(200, "application/json", json!({ "job_id": "job-3", "state": "running" }).to_string().into_bytes())]).await;
      let dir = tempfile::tempdir().unwrap();
      let library = CuruLibrary::in_data_root(dir.path());

      assert!(matches!(poll_job(&client(&fake), "job-3", &library).await, CuruPoll::Pending));
      let gone = curu_client::CuruClient::new("http://127.0.0.1:9", "t").unwrap();
      assert!(matches!(poll_job(&gone, "job-3", &library).await, CuruPoll::Pending), "a network fault is retried, not a failure");
    }

    #[tokio::test]
    async fn a_finished_job_with_no_stored_output_fails_and_says_why() {
      let job = json!({ "job_id": "job-4", "state": "succeeded", "result": { "dry_run": false, "route": { "family": "flux2", "task": "t", "template": "t" }, "outputs": [{ "artefact_id": "a", "media_type": "image/png", "checksum": "c", "content_hash": null }] } });
      let fake = Fake::start(vec![(200, "application/json", job.to_string().into_bytes())]).await;
      let dir = tempfile::tempdir().unwrap();

      let poll = poll_job(&client(&fake), "job-4", &CuruLibrary::in_data_root(dir.path())).await;

      let CuruPoll::Failed(reason) = poll else { panic!("expected Failed, got {poll:?}") };
      assert!(reason.contains("content store"));
    }
  }

  mod model_tests {
    use super::*;

    #[test]
    fn each_curu_model_names_its_family_and_renders_one_image_with_no_references() {
      let models = curu_models();
      assert!(!models.is_empty());
      for model in &models {
        assert!(model.id.starts_with(MODEL_PREFIX) && model.prompt_supported, "{}", model.id);
        assert_eq!((model.batch_sizes.as_slice(), model.batch_default, model.image_refs_max), ([1].as_slice(), 1, 0));
      }
    }

    #[test]
    fn the_library_lists_its_files_as_image_feed_items_newest_first() {
      let dir = tempfile::tempdir().unwrap();
      let library = CuruLibrary::in_data_root(dir.path());
      assert!(library.items().is_empty(), "no folder yet is an empty library");
      let older = library.save(HASH, Some("image/png"), b"a").unwrap();
      std::thread::sleep(std::time::Duration::from_millis(1100));
      let newer = library.save(&HASH.replace('c', "d"), Some("image/png"), b"b").unwrap();

      let items = library.items();

      assert_eq!(items.len(), 2);
      assert!(items[0].created_at >= items[1].created_at);
      assert!(items[0].full_url.ends_with(newer.file_name().unwrap().to_str().unwrap()) && items[1].full_url.ends_with(older.file_name().unwrap().to_str().unwrap()));
      assert!(items.iter().all(|i| i.kind == crate::feed::types::MediaKind::Image && i.full_url.starts_with("file://") && i.thumbnail.as_deref() == Some(i.full_url.as_str())));
      assert_ne!(items[0].token, items[1].token);
    }
  }

  mod family_tests {
    use curu_client::Family;

    use super::*;

    #[test]
    fn the_listed_image_families_become_models_and_a_video_family_is_left_out() {
      let listed = vec![family("sdxl", Some(30)), family("wan22", None), family("flux2", Some(20))];

      let models = family_models(&listed);

      assert_eq!(models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["curu:flux2", "curu:sdxl"], "image families only, in the order of the names");
      assert!(models.iter().all(|m| m.batch_default == 1 && m.image_refs_max == 0));
    }

    #[test]
    fn an_empty_list_is_no_models_not_the_fixed_list() {
      assert!(family_models(&[]).is_empty(), "a stack that renders nothing offers nothing");
    }

    fn family(name: &str, steps: Option<u32>) -> Family {
      Family { name: name.into(), roles: Vec::new(), width: None, height: None, steps }
    }
  }

  mod local_file_tests {
    use super::*;

    #[test]
    fn a_library_file_can_be_deleted_and_a_file_outside_it_cannot() {
      let dir = tempfile::tempdir().unwrap();
      let library = CuruLibrary::in_data_root(dir.path());
      let inside = library.save(HASH, Some("image/png"), b"x").unwrap();
      let outside = dir.path().join("keep.png");
      std::fs::write(&outside, b"y").unwrap();

      assert!(library.delete(&outside).is_err());
      assert!(outside.exists(), "a file outside the library stays");
      library.delete(&inside).unwrap();
      assert!(!inside.exists());
    }

    #[test]
    fn a_feed_item_of_the_library_names_its_file() {
      let dir = tempfile::tempdir().unwrap();
      let path = CuruLibrary::in_data_root(dir.path()).save(HASH, Some("image/png"), b"x").unwrap();
      let item = library_item(&path).unwrap();

      assert_eq!(local_path(&item), Some(path));
      assert_eq!(local_path(&FeedItem { full_url: "https://cdn/x.png".into(), ..item }), None, "a hosted file is not local");
    }
  }

  mod sign_in_tests {
    use curu_client::sign_in::TokenFile;

    use super::*;

    #[test]
    fn a_stack_domain_names_the_api_and_the_issuer() {
      let urls = StackUrls::from_domain(" curu.example.com ").unwrap();
      assert_eq!((urls.api_url.as_str(), urls.issuer.as_str()), ("https://api.curu.example.com", "https://auth.curu.example.com/auth/v1"));
      assert!(StackUrls::from_domain("").is_err());
      assert!(StackUrls::from_domain("https://curu.example.com/x").is_err(), "a domain is a name, not an address");
    }

    #[tokio::test]
    async fn the_browser_sign_in_saves_the_tokens_of_the_stack() {
      let issuer = Fake::start(vec![]).await;
      let discovery = json!({ "authorization_endpoint": format!("{}/authorize", issuer.url()), "token_endpoint": format!("{}/token", issuer.url()) });
      issuer.push(200, "application/json", discovery.to_string().into_bytes());
      issuer.push(200, "application/json", json!({ "access_token": "at-1", "refresh_token": "rt-1", "expires_in": 600 }).to_string().into_bytes());
      let urls = StackUrls { api_url: "https://api.curu.example.com".into(), issuer: issuer.url() };
      let dir = tempfile::tempdir().unwrap();
      let opened = Arc::new(Mutex::new(String::new()));

      let seen = opened.clone();
      sign_in_on(dir.path(), &urls, 0, move |url| {
        *seen.lock().unwrap() = url.to_owned();
        let url = url::Url::parse(url).unwrap();
        let query: std::collections::HashMap<String, String> = url.query_pairs().into_owned().collect();
        let callback = format!("{}?code=code-1&state={}", query["redirect_uri"], query["state"]);
        tokio::spawn(async move { reqwest::get(callback).await });
      })
      .await
      .unwrap();

      let saved = TokenFile::in_data_root(dir.path()).load().unwrap().unwrap();
      assert_eq!((saved.api_url.as_str(), saved.issuer.as_str(), saved.access_token.as_str()), ("https://api.curu.example.com", urls.issuer.as_str(), "at-1"));
      assert_eq!(saved.maybe_refresh_token.as_deref(), Some("rt-1"));
      assert!(opened.lock().unwrap().contains("resource=https%3A%2F%2Fapi.curu.example.com"), "the token is for curu serve");
      assert_eq!(issuer.lines(), vec!["GET /.well-known/openid-configuration".to_owned(), "POST /token".to_owned()]);
    }

    #[test]
    fn sign_out_removes_the_tokens() {
      let dir = tempfile::tempdir().unwrap();
      let file = TokenFile::in_data_root(dir.path());
      file.save(&curu_client::sign_in::StoredTokens { api_url: "a".into(), issuer: "i".into(), access_token: "t".into(), maybe_refresh_token: None, expires_at: 0 }).unwrap();
      let account = CuruAccount::new(dir.path());
      assert_eq!(account.api_url().as_deref(), Some("a"));
      account.sign_out().unwrap();
      assert!(account.api_url().is_none());
    }
  }

  mod account_tests {
    use curu_client::sign_in::{StoredTokens, TokenFile};

    use super::*;

    #[tokio::test]
    async fn with_no_token_file_there_is_no_account() {
      let dir = tempfile::tempdir().unwrap();
      assert!(CuruAccount::new(dir.path()).client().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_token_that_is_still_valid_is_used_with_no_request() {
      let dir = tempfile::tempdir().unwrap();
      TokenFile::in_data_root(dir.path()).save(&tokens("http://127.0.0.1:9", "unused", chrono::Utc::now().timestamp() + 600)).unwrap();

      assert!(CuruAccount::new(dir.path()).client().await.unwrap().is_some());
    }

    #[tokio::test]
    async fn an_expired_token_is_refreshed_and_saved() {
      let issuer = Fake::start(vec![]).await;
      let discovery = json!({ "authorization_endpoint": format!("{}/authorize", issuer.url()), "token_endpoint": format!("{}/token", issuer.url()) });
      issuer.push(200, "application/json", discovery.to_string().into_bytes());
      issuer.push(200, "application/json", json!({ "access_token": "at-new", "expires_in": 600 }).to_string().into_bytes());
      let dir = tempfile::tempdir().unwrap();
      let file = TokenFile::in_data_root(dir.path());
      file.save(&tokens("https://api.curu.localhost", &issuer.url(), 0)).unwrap();

      assert!(CuruAccount::new(dir.path()).client().await.unwrap().is_some());

      let saved = file.load().unwrap().unwrap();
      assert_eq!(saved.access_token, "at-new");
      assert_eq!(saved.maybe_refresh_token.as_deref(), Some("rt-old"));
      assert!(saved.expires_at > chrono::Utc::now().timestamp());
      assert_eq!(issuer.lines(), vec!["GET /.well-known/openid-configuration".to_owned(), "POST /token".to_owned()]);
    }

    fn tokens(api_url: &str, issuer: &str, expires_at: i64) -> StoredTokens {
      StoredTokens { api_url: api_url.into(), issuer: issuer.into(), access_token: "at-old".into(), maybe_refresh_token: Some("rt-old".into()), expires_at }
    }
  }

  fn fields(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
  }

  fn client(fake: &Fake) -> curu_client::CuruClient {
    curu_client::CuruClient::new(&fake.url(), "token").unwrap()
  }

  /// A fake HTTP server on a loopback port: each request gets the next scripted reply.
  struct Fake {
    port: u16,
    replies: Arc<Mutex<Vec<(u16, &'static str, Vec<u8>)>>>,
    lines: Arc<Mutex<Vec<String>>>,
  }

  impl Fake {
    async fn start(replies: Vec<(u16, &'static str, Vec<u8>)>) -> Self {
      let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
      let port = listener.local_addr().unwrap().port();
      let (replies, lines) = (Arc::new(Mutex::new(replies)), Arc::new(Mutex::new(Vec::new())));
      let (queue, log) = (replies.clone(), lines.clone());
      tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
          let mut data = Vec::new();
          let mut buffer = [0u8; 8192];
          let head_end = loop {
            let Ok(read) = socket.read(&mut buffer).await else { break None };
            if read == 0 {
              break None;
            }
            data.extend_from_slice(&buffer[..read]);
            if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
              break Some(end);
            }
          };
          let Some(head_end) = head_end else { continue };
          let head = String::from_utf8_lossy(&data[..head_end]).to_string();
          let length: usize = head.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap_or(0))).unwrap_or(0);
          while data.len() < head_end + 4 + length {
            let Ok(read) = socket.read(&mut buffer).await else { break };
            if read == 0 {
              break;
            }
            data.extend_from_slice(&buffer[..read]);
          }
          let mut parts = head.split(' ');
          log.lock().unwrap().push(format!("{} {}", parts.next().unwrap_or(""), parts.next().unwrap_or("")));
          let (status, kind, body) = {
            let mut queue = queue.lock().unwrap();
            if queue.is_empty() { (500, "text/plain", b"no reply".to_vec()) } else { queue.remove(0) }
          };
          let reply = format!("HTTP/1.1 {status} X\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
          let _ = socket.write_all(reply.as_bytes()).await;
          let _ = socket.write_all(&body).await;
          let _ = socket.shutdown().await;
        }
      });
      Self { port, replies, lines }
    }

    fn push(&self, status: u16, kind: &'static str, body: Vec<u8>) {
      self.replies.lock().unwrap().push((status, kind, body));
    }

    fn url(&self) -> String {
      format!("http://127.0.0.1:{}", self.port)
    }

    fn lines(&self) -> Vec<String> {
      self.lines.lock().unwrap().clone()
    }
  }
}
