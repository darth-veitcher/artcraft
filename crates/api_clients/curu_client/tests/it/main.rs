//! The client against a small fake of curu serve on a loopback port: the routes that a render
//! uses (`POST /references`, `POST /jobs`, `GET /jobs/{id}`, `GET /media/{hash}`).

mod fake_curu;
mod sign_in;

use curu_client::{CuruClient, CuruError, JobState, ReferenceRole, RenderRequest};
use fake_curu::{FakeCuru, Reply};
use serde_json::json;

const TOKEN: &str = "test-token";
const HASH: &str = "blake3:v1:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

#[tokio::test]
async fn a_render_request_goes_to_post_jobs_with_the_bearer_token() {
  let fake = FakeCuru::start(vec![Reply::json(202, json!({ "job_id": "job-1", "state": "queued" }))]).await;
  let client = CuruClient::new(&fake.url(), TOKEN).unwrap();

  let job_id = client.submit_render(&RenderRequest { seed: Some(7), steps: Some(12), ..RenderRequest::new("a lighthouse", "flux2") }).await.unwrap();

  assert_eq!(job_id, "job-1");
  let (request,) = fake.single();
  assert_eq!(request.line, "POST /jobs");
  assert_eq!(request.header("authorization").as_deref(), Some("Bearer test-token"));
  let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
  assert_eq!(body["step_kind"], "render");
  assert_eq!(body["input"]["prompt"], "a lighthouse");
  assert_eq!(body["input"]["architecture_family"], "flux2");
  assert_eq!(body["input"]["seed"], 7);
  assert!(body["input"].get("width").is_none(), "a value that the request does not give is not sent");
}

#[tokio::test]
async fn a_finished_job_gives_its_outputs_with_their_content_hashes() {
  let job = json!({
    "job_id": "job-1", "step_kind": "render", "state": "succeeded", "run_id": "job-1",
    "result": { "run_id": "job-1", "dry_run": false, "backend": "orange-box-stack", "seed": 7,
      "route": { "family": "flux2", "task": "text_to_image", "template": "image_flux2_text_to_image" },
      "outputs": [{ "artefact_id": "a-1", "attempt_index": 1, "media_type": "image/png", "uri": "file:///x.png", "checksum": "sha256:d", "content_hash": HASH }] }
  });
  let fake = FakeCuru::start(vec![Reply::json(200, job)]).await;
  let client = CuruClient::new(&fake.url(), TOKEN).unwrap();

  let job = client.job("job-1").await.unwrap();

  assert_eq!(job.state, JobState::Succeeded);
  assert!(job.state.is_finished());
  let result = job.render_result().unwrap().unwrap();
  assert_eq!(result.seed, Some(7));
  assert_eq!(result.outputs[0].content_hash.as_deref(), Some(HASH));
  assert_eq!(fake.single().0.line, "GET /jobs/job-1");
}

#[tokio::test]
async fn a_failed_job_gives_the_kind_and_the_reason_of_curu() {
  let job = json!({ "job_id": "job-2", "step_kind": "render", "state": "failed", "error": { "kind": "NoBackendError", "message": "no running backend can render the family flux2" } });
  let fake = FakeCuru::start(vec![Reply::json(200, job)]).await;
  let client = CuruClient::new(&fake.url(), TOKEN).unwrap();

  let job = client.job("job-2").await.unwrap();

  assert_eq!(job.state, JobState::Failed);
  let error = job.error.unwrap();
  assert_eq!(error.kind, "NoBackendError");
  assert!(error.message.contains("flux2"));
}

#[tokio::test]
async fn a_state_that_this_client_does_not_know_is_kept_and_not_an_error() {
  let fake = FakeCuru::start(vec![Reply::json(200, json!({ "job_id": "job-3", "state": "paused-by-owner" }))]).await;
  let client = CuruClient::new(&fake.url(), TOKEN).unwrap();

  let job = client.job("job-3").await.unwrap();

  assert_eq!(job.state, JobState::Other("paused-by-owner".into()));
  assert!(!job.state.is_finished());
}

#[tokio::test]
async fn a_refusal_of_curu_keeps_its_status_and_its_detail() {
  let fake = FakeCuru::start(vec![Reply::json(422, json!({ "detail": "the input of step kind render is not valid" }))]).await;
  let client = CuruClient::new(&fake.url(), TOKEN).unwrap();

  let refused = client.submit_render(&RenderRequest::new("x", "flux2")).await.unwrap_err();

  match refused {
    CuruError::Refused { status, detail } => {
      assert_eq!(status, 422);
      assert!(detail.contains("not valid"));
    },
    other => panic!("expected a refusal, got {other:?}"),
  }
}

#[tokio::test]
async fn a_media_read_gives_the_bytes_of_the_content_hash() {
  let fake = FakeCuru::start(vec![Reply::bytes(200, "image/png", b"\x89PNG-bytes".to_vec())]).await;
  let client = CuruClient::new(&fake.url(), TOKEN).unwrap();

  let media = client.media(HASH).await.unwrap();

  assert_eq!(media.bytes, b"\x89PNG-bytes");
  assert_eq!(media.content_type.as_deref(), Some("image/png"));
  assert_eq!(fake.single().0.line, format!("GET /media/{HASH}"));
}

#[tokio::test]
async fn a_media_path_that_is_not_a_content_hash_is_refused_before_a_request() {
  let fake = FakeCuru::start(Vec::new()).await;
  let client = CuruClient::new(&fake.url(), TOKEN).unwrap();

  assert!(matches!(client.media("../jobs").await, Err(CuruError::BadContentHash(_))));
  assert!(fake.requests().is_empty());
}

#[tokio::test]
async fn a_reference_upload_sends_the_file_and_its_role() {
  let reference = json!({ "id": "reference-1", "role": "composition", "kind": "image" });
  let fake = FakeCuru::start(vec![Reply::json(201, reference.clone())]).await;
  let client = CuruClient::new(&fake.url(), TOKEN).unwrap();

  let answer = client.upload_reference("scene.png", b"\x89PNG-scene".to_vec(), ReferenceRole::Composition).await.unwrap();

  assert_eq!(answer, reference);
  let (request,) = fake.single();
  assert_eq!(request.line, "POST /references");
  let body = String::from_utf8_lossy(&request.body);
  assert!(body.contains("name=\"role\"") && body.contains("composition"));
  assert!(body.contains("filename=\"scene.png\""));
}

#[test]
fn an_address_that_is_not_http_or_https_is_refused() {
  assert!(matches!(CuruClient::new("file:///etc", TOKEN), Err(CuruError::BadAddress(_))));
  assert!(CuruClient::new("https://api.curu.localhost/", TOKEN).is_ok());
}

#[tokio::test]
async fn the_family_list_gives_each_family_with_its_roles_and_defaults() {
  let families = json!({ "families": [
    { "name": "flux2", "roles": [], "width": null, "height": null, "steps": 20 },
    { "name": "sdxl", "roles": ["mask"], "width": 1024, "height": 1024, "steps": null },
  ] });
  let fake = FakeCuru::start(vec![Reply::json(200, families)]).await;
  let client = CuruClient::new(&fake.url(), TOKEN).unwrap();

  let list = client.families().await.unwrap();

  assert_eq!(fake.single().0.line, "GET /families");
  assert_eq!(list.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["flux2", "sdxl"]);
  assert_eq!((list[0].steps, list[0].width), (Some(20), None));
  assert_eq!((list[1].roles.as_slice(), list[1].width, list[1].height), (["mask".to_owned()].as_slice(), Some(1024), Some(1024)));
}
