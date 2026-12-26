use reqwest::Client;

use super::{
    Error, HttpEndpoint, Observer, Request, Tools, chatgpt, claude_code, credential, finish, http,
    refresh_credential,
};
use crate::{
    diagnostics::Attempts,
    history::{Assistant, ToolCall, ToolResult},
    runtime::Services,
};

#[derive(Default)]
pub(crate) struct Transport {
    chatgpt: chatgpt::Route,
    claude: claude_code::Route,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    Conversation,
    Isolated,
}

impl Transport {
    pub(crate) fn new(cwd: std::path::PathBuf) -> Self {
        Self {
            claude: claude_code::Route::new(cwd),
            ..Self::default()
        }
    }

    pub(crate) async fn close(&self) {
        self.claude.close().await;
    }

    pub(crate) async fn stream(
        &self,
        client: &Client,
        services: &Services,
        request: &Request<'_>,
        mut on_delta: impl Observer,
        attempts: Option<&mut Attempts<'_>>,
    ) -> Result<Assistant, Error> {
        self.send(
            client,
            services,
            request,
            &mut on_delta,
            attempts,
            Scope::Conversation,
        )
        .await
    }

    pub(crate) async fn isolated(
        &self,
        client: &Client,
        services: &Services,
        request: &Request<'_>,
        mut on_delta: impl Observer,
        attempts: Option<&mut Attempts<'_>>,
    ) -> Result<Assistant, Error> {
        let transport = self.detached();
        let result = transport
            .send(
                client,
                services,
                request,
                &mut on_delta,
                attempts,
                Scope::Isolated,
            )
            .await;
        transport.close().await;
        result
    }

    fn detached(&self) -> Self {
        Self {
            claude: self.claude.isolated(),
            ..Self::default()
        }
    }

    pub(crate) fn background(
        &self,
        client: &Client,
        services: &Services,
        request: &Request<'_>,
        log: Option<std::sync::Arc<crate::diagnostics::Log>>,
    ) -> impl Future<Output = Result<Assistant, Error>> + use<> {
        let transport = self.detached();
        let client = client.clone();
        let services = services.clone();
        let snapshot = super::prepare::Snapshot::new(request);
        async move {
            let mut attempts = log.as_ref().map(|log| Attempts::new(log, 1));
            let result = transport
                .send(
                    &client,
                    &services,
                    &snapshot.request(),
                    &mut |_: super::Delta<'_>| {},
                    attempts.as_mut(),
                    Scope::Isolated,
                )
                .await;
            transport.close().await;
            result
        }
    }

    async fn send(
        &self,
        client: &Client,
        services: &Services,
        request: &Request<'_>,
        on_delta: &mut dyn Observer,
        mut attempts: Option<&mut Attempts<'_>>,
        scope: Scope,
    ) -> Result<Assistant, Error> {
        let projected = super::media::project(request);
        let request = &Request {
            history: super::History::Shared(&projected),
            ..*request
        };
        let mut resolved = credential(client, services, request.provider).await?;
        let mut replay = true;
        loop {
            let credential = resolved.as_ref();
            let context = http::Context {
                client,
                resources: &services.providers,
                credential,
            };
            let mut trace = attempts
                .as_deref_mut()
                .map(|attempts| attempts.start(request));
            let result = match request.provider.http() {
                None => {
                    self.claude
                        .send(services, request, on_delta, trace.as_mut())
                        .await
                }
                Some(endpoint)
                    if scope == Scope::Conversation && self.persistent(endpoint, request) =>
                {
                    self.claude.close().await;
                    self.chatgpt
                        .send(endpoint, context, request, on_delta, trace.as_mut())
                        .await
                }
                Some(endpoint) => {
                    self.claude.close().await;
                    let turn = match (scope, credential) {
                        (Scope::Conversation, Some(super::Resolved::Chatgpt(tokens)))
                            if endpoint.codex() =>
                        {
                            Some(self.chatgpt.http_turn(tokens).await)
                        }
                        _ => None,
                    };
                    http::send(
                        endpoint,
                        context,
                        request,
                        turn.as_ref(),
                        on_delta,
                        trace.as_mut(),
                    )
                    .await
                }
            };
            let result = finish(request, result, trace, credential);
            if let Some(attempts) = attempts.as_deref() {
                attempts.drain().await;
            }
            if let Some(issued) = result
                .as_ref()
                .err()
                .and_then(|error| error.reject_credential(credential))
                && std::mem::take(&mut replay)
                && let Some(fresh) = refresh_credential(services, request.provider, issued).await?
            {
                resolved = Some(fresh);
                continue;
            }
            return result;
        }
    }

    pub(crate) async fn prewarm(
        &self,
        client: &Client,
        services: &Services,
        request: &Request<'_>,
    ) -> Result<(), Error> {
        let projected = super::media::project(request);
        let request = &Request {
            history: super::History::Shared(&projected),
            ..*request
        };
        match request.provider.http() {
            None => self
                .claude
                .prewarm(services, request)
                .await
                .map_err(|error| error.sanitized(None)),
            Some(endpoint) if self.persistent(endpoint, request) => {
                let credential = credential(client, services, request.provider).await?;
                self.chatgpt
                    .prewarm(
                        endpoint,
                        http::Context {
                            client,
                            resources: &services.providers,
                            credential: credential.as_ref(),
                        },
                        request,
                    )
                    .await
                    .map_err(|error| error.sanitized(credential.as_ref()))
            }
            Some(_) => Ok(()),
        }
    }

    pub(crate) async fn admit(
        &self,
        call: &ToolCall,
    ) -> Result<Option<tokio_util::sync::CancellationToken>, Error> {
        self.claude.admit(call).await
    }

    pub(crate) async fn answer(&self, result: &ToolResult) -> Result<(), Error> {
        self.claude.answer(result).await
    }

    pub(crate) async fn begin_turn(&self) -> Result<(), Error> {
        self.chatgpt.begin_turn().await
    }

    pub(crate) async fn fall_back(&self, request: &Request<'_>) -> bool {
        match request.provider.http() {
            Some(endpoint) if self.persistent(endpoint, request) => self.chatgpt.fall_back().await,
            _ => false,
        }
    }

    /// Our WebSocket connection bypasses proxies, so use HTTP when a proxy is configured.
    fn persistent(&self, endpoint: HttpEndpoint<'_>, request: &Request<'_>) -> bool {
        endpoint.codex()
            && matches!(request.tools, Tools::Functions(_) | Tools::Disabled(_))
            && endpoint
                .stream_url(request.model)
                .is_ok_and(|url| !crate::http_client::proxied(&url))
    }
}

#[cfg(test)]
mod tests;

pub(crate) async fn stream(
    client: &Client,
    services: &Services,
    request: &Request<'_>,
    on_delta: impl Observer,
    attempts: Option<&mut Attempts<'_>>,
) -> Result<Assistant, Error> {
    Transport::default()
        .isolated(client, services, request, on_delta, attempts)
        .await
}
