//! A fake of curu serve: an HTTP/1.1 server on a loopback port that answers each request with
//! the next scripted reply, and records each request.

use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// One scripted answer.
pub struct Reply {
  status: u16,
  content_type: String,
  body: Vec<u8>,
}

impl Reply {
  pub fn json(status: u16, body: serde_json::Value) -> Self {
    Self { status, content_type: "application/json".into(), body: body.to_string().into_bytes() }
  }

  pub fn bytes(status: u16, content_type: &str, body: Vec<u8>) -> Self {
    Self { status, content_type: content_type.into(), body }
  }
}

/// One request as the fake saw it.
#[derive(Clone, Debug)]
pub struct Seen {
  /// The method and the path, for example `GET /jobs/job-1`.
  pub line: String,
  pub headers: Vec<(String, String)>,
  pub body: Vec<u8>,
}

impl Seen {
  pub fn header(&self, name: &str) -> Option<String> {
    self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone())
  }
}

pub struct FakeCuru {
  port: u16,
  seen: Arc<Mutex<Vec<Seen>>>,
}

impl FakeCuru {
  pub async fn start(replies: Vec<Reply>) -> Self {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
      let mut replies = replies.into_iter();
      while let Ok((mut socket, _)) = listener.accept().await {
        let Some(request) = read_request(&mut socket).await else {
          continue;
        };
        log.lock().unwrap().push(request);
        let reply = replies.next().unwrap_or(Reply::json(500, serde_json::json!({ "detail": "no scripted reply" })));
        let head = format!("HTTP/1.1 {} X\r\ncontent-type: {}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", reply.status, reply.content_type, reply.body.len());
        let _ = socket.write_all(head.as_bytes()).await;
        let _ = socket.write_all(&reply.body).await;
        let _ = socket.shutdown().await;
      }
    });
    Self { port, seen }
  }

  pub fn url(&self) -> String {
    format!("http://127.0.0.1:{}", self.port)
  }

  pub fn requests(&self) -> Vec<Seen> {
    self.seen.lock().unwrap().clone()
  }

  /// The one request that the fake saw.
  pub fn single(&self) -> (Seen,) {
    let requests = self.requests();
    assert_eq!(requests.len(), 1, "expected one request, saw {requests:?}");
    (requests[0].clone(),)
  }
}

async fn read_request(socket: &mut tokio::net::TcpStream) -> Option<Seen> {
  let mut data = Vec::new();
  let mut buffer = [0u8; 8192];
  let head_end = loop {
    let read = socket.read(&mut buffer).await.ok()?;
    if read == 0 {
      return None;
    }
    data.extend_from_slice(&buffer[..read]);
    if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
      break end;
    }
  };
  let head = String::from_utf8_lossy(&data[..head_end]).to_string();
  let mut lines = head.split("\r\n");
  let first = lines.next()?;
  let mut parts = first.split(' ');
  let line = format!("{} {}", parts.next()?, parts.next()?);
  let headers: Vec<(String, String)> = lines.filter_map(|l| l.split_once(':')).map(|(n, v)| (n.trim().to_owned(), v.trim().to_owned())).collect();
  let length: usize = headers.iter().find(|(n, _)| n.eq_ignore_ascii_case("content-length")).and_then(|(_, v)| v.parse().ok()).unwrap_or(0);
  let mut body = data[head_end + 4..].to_vec();
  while body.len() < length {
    let read = socket.read(&mut buffer).await.ok()?;
    if read == 0 {
      break;
    }
    body.extend_from_slice(&buffer[..read]);
  }
  Some(Seen { line, headers, body })
}
