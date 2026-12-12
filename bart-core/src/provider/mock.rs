use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use std::fmt::Write as _;

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};

use super::{Custom, Provider};

#[cfg(test)]
pub(crate) fn completed(model: &str, output: &[Value]) -> Value {
    json!({"type":"response.completed", "sequence_number":10, "response":{
        "id":"resp_fixture", "object":"response", "created_at":1, "model":model,
        "status":"completed", "error":null, "incomplete_details":null, "output":output,
    }})
}

#[must_use]
pub struct Reply {
    pub status: u16,
    pub authorization: Option<&'static str>,
    pub delay: Duration,
    pub chunks: Vec<Value>,
    pub ends: bool,
}

impl Reply {
    pub fn text(text: &str) -> Self {
        Self::chat(json!({"content": text}), "stop")
    }

    pub fn refusal(reason: &str) -> Self {
        Self::chat(json!({"refusal": reason}), "stop")
    }

    pub fn python(id: &str, arguments: &Value) -> Self {
        Self::python_calls([(id, arguments)])
    }

    pub fn python_calls<'a>(
        calls: impl IntoIterator<Item = (&'a str, impl std::fmt::Display)>,
    ) -> Self {
        let tool_calls: Vec<_> = calls
            .into_iter()
            .enumerate()
            .map(|(index, (id, arguments))| {
                json!({
                    "index": index, "id": id, "type": "function",
                    "function": { "name": "python", "arguments": arguments.to_string() },
                })
            })
            .collect();
        Self::chat(json!({"tool_calls": tool_calls}), "tool_calls")
    }

    pub fn error(status: u16, message: &str) -> Self {
        Self {
            status,
            ..Self::now(vec![json!({"error": {"message": message}})])
        }
    }

    pub fn cut_off(text: &str) -> Self {
        Self {
            ends: false,
            ..Self::now(vec![
                json!({"choices": [{"index": 0, "delta": {"content": text}}]}),
            ])
        }
    }

    fn chat(delta: Value, finish: &str) -> Self {
        Self::now(vec![
            json!({"choices": [{"index": 0, "delta": delta}]}),
            json!({"choices": [{"index": 0, "delta": {}, "finish_reason": finish}]}),
        ])
    }

    fn now(chunks: Vec<Value>) -> Self {
        Self {
            status: 200,
            authorization: None,
            delay: Duration::ZERO,
            chunks,
            ends: true,
        }
    }

    fn body(self, status: u16) -> String {
        if status != 200 {
            return self
                .chunks
                .first()
                .map_or_else(String::new, Value::to_string);
        }
        let mut body = String::new();
        for chunk in self.chunks {
            let _ = write!(body, "data: {chunk}\n\n");
        }
        if self.ends {
            body.push_str("data: [DONE]\n\n");
        }
        body
    }
}

pub async fn serve(config_dir: &Path, replies: Vec<Reply>) -> (Provider, Arc<Mutex<Vec<Value>>>) {
    serve_with(config_dir, replies, |_| std::future::ready(())).await
}

pub async fn serve_with<F, Fut>(
    config_dir: &Path,
    replies: Vec<Reply>,
    on_request: F,
) -> (Provider, Arc<Mutex<Vec<Value>>>)
where
    F: FnMut(Option<usize>) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send,
{
    let (provider, requests, _, _) = serve_catalog_with(
        config_dir,
        replies,
        json!({"data": [
            {"id": "m", "input_modalities": ["text", "image"], "context_window": 1_000_000, "max_tokens": 32_000},
            {"id": "fixture", "input_modalities": ["text", "image"]}
        ]}),
        on_request,
    )
    .await;
    (provider, requests)
}

#[cfg(test)]
pub(crate) async fn serve_chatgpt_catalog(
    config_dir: &Path,
    replies: Vec<Reply>,
    catalog: Value,
) -> (
    Provider,
    Arc<Mutex<Vec<Value>>>,
    Arc<Mutex<Vec<Vec<u8>>>>,
    Arc<Mutex<Vec<String>>>,
) {
    let (provider, requests, raw, headers) = serve_catalog(config_dir, replies, catalog).await;
    let provider = Provider {
        kind: super::Kind::Chatgpt(Box::new(provider.endpoint().unwrap().clone())),
    };
    (provider, requests, raw, headers)
}

#[cfg(test)]
pub(crate) async fn serve_catalog(
    config_dir: &Path,
    replies: Vec<Reply>,
    catalog: Value,
) -> (
    Provider,
    Arc<Mutex<Vec<Value>>>,
    Arc<Mutex<Vec<Vec<u8>>>>,
    Arc<Mutex<Vec<String>>>,
) {
    serve_catalog_with(config_dir, replies, catalog, |_| std::future::ready(())).await
}

async fn read_request(socket: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut reader = BufReader::new(socket);
    let mut bytes = Vec::new();
    while !bytes.ends_with(b"\r\n\r\n") {
        if reader.read_until(b'\n', &mut bytes).await.ok()? == 0 {
            return None;
        }
    }
    let head = String::from_utf8_lossy(&bytes).to_ascii_lowercase();
    let length = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .unwrap_or("0")
        .trim()
        .parse()
        .ok()?;
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await.ok()?;
    Some((head, body))
}

async fn serve_catalog_with<F, Fut>(
    config_dir: &Path,
    replies: Vec<Reply>,
    catalog: Value,
    mut on_request: F,
) -> (
    Provider,
    Arc<Mutex<Vec<Value>>>,
    Arc<Mutex<Vec<Vec<u8>>>>,
    Arc<Mutex<Vec<String>>>,
)
where
    F: FnMut(Option<usize>) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send,
{
    let headers = Arc::new(Mutex::new(Vec::new()));
    let heads_seen = Arc::clone(&headers);
    let raw = Arc::new(Mutex::new(Vec::new()));
    let raw_seen = Arc::clone(&raw);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    tokio::spawn(async move {
        for (post_index, reply) in replies.into_iter().enumerate() {
            let (mut socket, head, body) = loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let Some((head, body)) = read_request(&mut socket).await else {
                    continue;
                };
                heads_seen.lock().unwrap().push(head.clone());
                if head.contains("upgrade: websocket") {
                    let _ = socket
                    .write_all(b"HTTP/1.1 426 Upgrade Required\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                    .await;
                    continue;
                }
                if head.starts_with("get ") {
                    on_request(None).await;
                    let body = catalog.to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    continue;
                }
                break (socket, head, body);
            };
            seen.lock()
                .unwrap()
                .push(serde_json::from_slice(&body).unwrap());
            raw_seen.lock().unwrap().push(body);
            on_request(Some(post_index)).await;
            tokio::time::sleep(reply.delay).await;
            let status = if reply.authorization.is_some_and(|value| {
                !head
                    .lines()
                    .any(|line| line == format!("authorization: {}", value.to_lowercase()))
            }) {
                401
            } else {
                reply.status
            };
            let body = reply.body(status);
            let content_type = if status == 200 {
                "text/event-stream"
            } else {
                "application/json"
            };
            let response = format!(
                "HTTP/1.1 {status} Reply\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });
    let custom = Custom {
        protocol: super::HttpProtocol::Chat,
        url,
        key: false,
    };
    super::CustomUpdate::prepare(config_dir, "mock", Some(custom))
        .await
        .unwrap()
        .save()
        .unwrap();
    (
        Provider::named("mock", config_dir).unwrap(),
        requests,
        raw,
        headers,
    )
}
