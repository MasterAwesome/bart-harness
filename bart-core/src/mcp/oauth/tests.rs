use reqwest::Client;

use crate::auth::{self, Credential};
use crate::runtime::Services;

async fn seed(services: &Services, provider_name: &str) {
    services
        .store()
        .update(async |credentials| {
            credentials.providers.insert(
                provider_name.into(),
                Credential::ApiKey {
                    key: auth::api_key("provider-secret").unwrap(),
                },
            );
            credentials.mcp.insert(
                "docs".into(),
                auth::SecretValue(serde_json::json!({
                    "access_token": "mcp-secret"
                })),
            );
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn provider_and_mcp_logout_never_cross_namespaces() {
    let dir = crate::tool::test_support::TempDir::new("auth-namespaces");
    let services = Services::new(dir.path().join("auth.json"));
    for provider_name in ["docs", "mcp-docs"] {
        seed(&services, provider_name).await;
        assert!(super::logout("docs", &services).await.unwrap());
        assert_eq!(
            services
                .store()
                .load()
                .unwrap()
                .providers
                .get(provider_name),
            Some(&Credential::ApiKey {
                key: auth::api_key("provider-secret").unwrap()
            }),
        );
        crate::provider::logout(&services, provider_name)
            .await
            .unwrap();
    }
}

async fn authorized(services: &Services, endpoint: &str) -> super::Authorized {
    use rmcp::transport::auth::{AuthorizationManager, AuthorizationMetadata};
    let mut manager = AuthorizationManager::new(endpoint).await.unwrap();
    manager
        .with_client(services.oauth_client().await.unwrap().clone())
        .unwrap();
    let mut metadata = AuthorizationMetadata::default();
    metadata.authorization_endpoint = endpoint.into();
    metadata.token_endpoint = endpoint.into();
    manager.set_metadata(metadata);
    let tokens = super::Tokens::new(services, "docs");
    manager.set_credential_store(tokens.clone());
    assert!(manager.initialize_from_store().await.unwrap());
    super::Authorized {
        http: Client::new(),
        manager: std::sync::Arc::new(tokio::sync::Mutex::new(manager)),
        tokens,
    }
}

async fn challenge_server() -> (
    std::sync::Arc<str>,
    tokio::sync::mpsc::UnboundedReceiver<&'static str>,
    tokio::task::JoinHandle<()>,
) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri: std::sync::Arc<str> = format!("http://{}/mcp", listener.local_addr().unwrap()).into();
    let (send, received) = tokio::sync::mpsc::unbounded_channel();
    let service = tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let mut chunk = [0; 4096];
            while !bytes.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = socket.read(&mut chunk).await.unwrap();
                assert_ne!(n, 0);
                bytes.extend_from_slice(&chunk[..n]);
            }
            let request = String::from_utf8(bytes).unwrap();
            let token = if request.contains("Bearer access-B") {
                "B"
            } else {
                "A"
            };
            send.send(token).unwrap();
            let response = if token == "A" {
                "HTTP/1.1 401 Unauthorized\r\nwww-authenticate: Bearer resource_metadata=\"http://localhost/metadata\"\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            } else {
                "HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            };
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });
    (uri, received, service)
}

fn initialized() -> rmcp::model::ClientJsonRpcMessage {
    serde_json::from_value(
        serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    )
    .unwrap()
}

async fn dropped_mcp_refresh(proactive: bool) {
    use crate::auth::refresh;
    use rmcp::transport::streamable_http_client::StreamableHttpClient as _;
    use std::{collections::HashMap, sync::atomic::Ordering};
    let server = refresh::mock::Server::new(r#"{"access_token":"access-B","refresh_token":"B","token_type":"Bearer","expires_in":3600}"#).await;
    let dir = tempfile::tempdir().unwrap();
    let services = Services::new(dir.path().join("auth.json"));
    services.store().update(async |all| {
        all.mcp.insert("docs".into(), auth::SecretValue(serde_json::json!({
            "client_id": "fixture", "issuer": server.url, "token_response": {
                "access_token":"access-A", "refresh_token":"A", "token_type":"Bearer", "expires_in":3600
            }, "token_received_at": if proactive {0} else {std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()}
        })));
        Ok(())
    }).await.unwrap();
    let (uri, mut received, service) = challenge_server().await;
    let client = authorized(&services, &server.url).await;
    let competing = authorized(&services, &server.url).await;
    let caller = {
        let (client, uri) = (client.clone(), uri.clone());
        tokio::spawn(async move {
            client
                .post_message(uri, initialized(), None, None, HashMap::new())
                .await
        })
    };
    server.started.notified().await;
    if !proactive {
        assert_eq!(received.recv().await, Some("A"));
    }
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    let next = {
        let uri = uri.clone();
        tokio::spawn(async move {
            competing
                .post_message(uri, initialized(), None, None, HashMap::new())
                .await
        })
    };
    let draining = {
        let services = services.clone();
        tokio::spawn(async move { services.drain().await })
    };
    tokio::task::yield_now().await;
    assert!(!draining.is_finished());
    server.release.notify_one();
    draining.await.unwrap();
    next.await.unwrap().unwrap();
    let mut sent = Vec::new();
    while let Ok(token) = received.try_recv() {
        sent.push(token);
    }
    // The competing request may first send A while the refresh is in flight.
    assert_eq!(sent.last(), Some(&"B"));
    assert_eq!(
        sent.iter().filter(|token| **token == "B").count(),
        1,
        "cancelled service must not retry its request"
    );
    assert_eq!(
        services.store().load().unwrap().mcp["docs"].0["token_response"]["refresh_token"],
        "B"
    );
    assert_eq!(server.requests.load(Ordering::SeqCst), 1);
    let lock = services.store().lock().await.unwrap();
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(1), client.token(None))
            .await
            .expect("a usable token is sent without the credential lock")
            .unwrap(),
        "access-B"
    );
    let pending = tokio::spawn(async move { client.token(Some("access-B".into())).await });
    tokio::task::yield_now().await;
    tokio::time::timeout(std::time::Duration::from_secs(1), services.drain())
        .await
        .unwrap();
    assert!(!pending.is_finished());
    pending.abort();
    assert!(pending.await.unwrap_err().is_cancelled());
    drop(lock);
    assert_eq!(server.requests.load(Ordering::SeqCst), 1);
    service.abort();
}

#[tokio::test]
async fn dropped_proactive_refresh_is_saved_without_running_cancelled_service() {
    dropped_mcp_refresh(true).await;
}

#[tokio::test]
async fn dropped_401_refresh_is_saved_without_retrying_cancelled_service() {
    dropped_mcp_refresh(false).await;
}

#[tokio::test]
async fn refresh_holds_store_lock_until_rotated_credentials_are_persisted() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::{
        io::{AsyncReadExt as _, AsyncWriteExt as _},
        sync::Notify,
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/token", listener.local_addr().unwrap());
    let first_started = Arc::new(Notify::new());
    let release_first = Arc::new(Notify::new());
    let second_started = Arc::new(Notify::new());
    let release_second = Arc::new(Notify::new());
    let requests = Arc::new(AtomicUsize::new(0));
    let server = tokio::spawn({
        let first_started = Arc::clone(&first_started);
        let release_first = Arc::clone(&release_first);
        let second_started = Arc::clone(&second_started);
        let release_second = Arc::clone(&release_second);
        let requests = Arc::clone(&requests);
        async move {
            for (body, started, release) in [
                (
                    r#"{"access_token":"access-A","refresh_token":"A2","token_type":"Bearer","expires_in":3600}"#,
                    first_started,
                    release_first,
                ),
                (
                    r#"{"access_token":"access-B","refresh_token":"B","token_type":"Bearer","expires_in":3600}"#,
                    second_started,
                    release_second,
                ),
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut head = Vec::new();
                let mut buf = [0; 4096];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = socket.read(&mut buf).await.unwrap();
                    assert_ne!(n, 0);
                    head.extend_from_slice(&buf[..n]);
                }
                requests.fetch_add(1, Ordering::SeqCst);
                started.notify_one();
                release.notified().await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        }
    });

    use rmcp::transport::auth::CredentialStore as _;
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let services = Services::new(dir.path().join("auth.json"));
    let tokens = super::Tokens::new(&services, "docs");
    let outer = tokens.acquire_refresh_guard().await.unwrap().unwrap();
    let inner = tokens.acquire_refresh_guard().await.unwrap().unwrap();
    drop(inner);
    assert!(
        tokio::time::timeout(Duration::from_millis(80), services.store().lock())
            .await
            .is_err(),
        "dropping a nested refresh guard must not release the outer store lock"
    );
    drop(outer);
    drop(
        tokio::time::timeout(Duration::from_secs(2), services.store().lock())
            .await
            .expect("outer guard drop must release the store lock")
            .unwrap(),
    );

    services
        .store()
        .update(async |all| {
            all.mcp.insert(
                "docs".into(),
                auth::SecretValue(serde_json::json!({
                    "client_id": "fixture",
                    "issuer": endpoint,
                    "token_response": {
                        "access_token": "access-A",
                        "refresh_token": "A",
                        "token_type": "Bearer",
                        "expires_in": 3600
                    },
                    "token_received_at": 0
                })),
            );
            Ok(())
        })
        .await
        .unwrap();

    let client = authorized(&services, &endpoint).await;
    let refreshing = tokio::spawn(async move { client.token(Some("access-A".into())).await });

    let deadline = Duration::from_secs(5);
    tokio::time::timeout(deadline, first_started.notified())
        .await
        .expect("timed out waiting for first refresh request");
    let competitor = tokio::spawn({
        let services = services.clone();
        async move {
            let locked = services.store().lock().await.unwrap();
            locked.load().unwrap().mcp["docs"].0["token_response"]["refresh_token"]
                .as_str()
                .unwrap()
                .to_owned()
        }
    });

    release_first.notify_one();
    tokio::time::timeout(deadline, second_started.notified())
        .await
        .expect("timed out waiting for second refresh request");
    assert!(
        !competitor.is_finished(),
        "competing refresher must not acquire the store lock before rotated credentials are persisted"
    );

    release_second.notify_one();
    assert_eq!(
        tokio::time::timeout(deadline, refreshing)
            .await
            .expect("timed out waiting for refresh completion")
            .unwrap()
            .unwrap(),
        "access-B"
    );
    assert_eq!(
        tokio::time::timeout(deadline, competitor)
            .await
            .expect("timed out waiting for competing lock acquirer")
            .unwrap(),
        "B"
    );
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    tokio::time::timeout(deadline, server)
        .await
        .expect("timed out waiting for mock token server")
        .unwrap();
}
