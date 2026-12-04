//! Generating on the owner's own GPUs through curu serve (SADR-010 of curu-stack).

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
