use std::time::Duration;

use super::{Error, Event, Reporter, Session, routing::Routing};
use crate::{
    diagnostics::{Attempts, Log},
    history::{Assistant, Content, Message},
    provider::{self, Delta, Request, Retry},
};

const MAX_RETRIES: u32 = 5;
const NAME: &str = "Name this session from the user's first prompt. Do not continue the work. Reply with only JSON like {\"name\": \"fix-diff-padding\"}: two or three lowercase words joined by hyphens.";

impl Session {
    pub fn suggest_name(&self) -> Option<impl Future<Output = Option<String>> + use<>> {
        if self.journal.name().is_some() {
            return None;
        }
        let first = self
            .journal
            .history()
            .iter()
            .find(|message| matches!(message, Message::User(_)))?;
        let history = [first.clone(), Message::User(NAME.into())];
        let routing = &self.routing;
        let request = Request {
            tools: provider::Tools::Disabled(&[]),
            service_tier: None,
            reasoning_effort: routing
                .cached()
                .filter(|model| model.supports_effort("low") == Some(true))
                .map(|_| "low"),
            summaries: false,
            verbosity: None,
            ..routing.request(provider::History::Slice(&history), &[], "", None)
        };
        let reply = routing.transport.background(
            &routing.client,
            &routing.store,
            &request,
            self.context.diagnostics.clone(),
        );
        let record = self
            .journal
            .recorder()
            .map(crate::record::Recorder::weak_writer);
        Some(async move {
            #[derive(serde::Deserialize)]
            struct Name {
                name: String,
            }
            let assistant = reply.await.ok()?;
            if assistant.refused || assistant.continues {
                return None;
            }
            let text: String = assistant
                .parts
                .iter()
                .filter_map(|part| match &part.content {
                    Content::Text(text) => Some(text.as_ref()),
                    _ => None,
                })
                .collect();
            let title = serde_json::from_str::<Name>(&text).ok()?.name;
            let base = title.trim().to_owned();
            match record {
                Some(record) => record.automatic_name(base).await,
                None => Some(base),
            }
        })
    }
}

pub(super) async fn respond(
    routing: &Routing,
    diagnostics: Option<&std::sync::Arc<Log>>,
    request: &Request<'_>,
    on_event: &mut impl Reporter,
) -> Result<Assistant, Error> {
    let mut retries = 0;
    let mut attempts = diagnostics.map(|log| Attempts::new(log, 1));
    loop {
        let mut streamed = false;
        let result = routing
            .transport
            .stream(
                &routing.client,
                &routing.store,
                request,
                ResponseReporter {
                    reporter: on_event,
                    reasoning: routing
                        .preferences()
                        .effective
                        .reasoning_summaries
                        .enabled(),
                    streamed: &mut streamed,
                },
                attempts.as_mut(),
            )
            .await;
        let error = match result {
            Ok(assistant) => return Ok(assistant),
            Err(error @ provider::Error::ContextOverflow(_)) => {
                return Err(Error::Overflow {
                    error,
                    discarded: streamed,
                });
            }
            Err(error) => error,
        };
        let (hint, reset) = match error.retry() {
            Retry::After(hint) => (hint, false),
            Retry::Reset(delay) if routing.preferences().effective.wait_for_reset => {
                (Some(delay), true)
            }
            Retry::No | Retry::Reset(_) => return Err(Error::Model(error)),
        };
        if retries >= MAX_RETRIES {
            if !routing.transport.fall_back(request).await {
                return Err(Error::Model(error));
            }
            retries = 0;
            if let Some(attempts) = &mut attempts {
                attempts.renumber_next(2);
            }
        }
        let delay = hint.unwrap_or_else(|| backoff(retries));
        on_event.event(if reset {
            Event::WaitingForReset {
                error: &error,
                delay,
            }
        } else {
            Event::Retrying {
                error: &error,
                delay,
                discarded: streamed,
            }
        });
        if let Some(attempts) = &attempts {
            attempts.retry(delay, reset);
        }
        on_event.flush().await;
        if reset {
            let until = std::time::SystemTime::now() + delay;
            while let Ok(remaining) = until.duration_since(std::time::SystemTime::now()) {
                if remaining.is_zero() {
                    break;
                }
                tokio::time::sleep(remaining.min(Duration::from_secs(30))).await;
            }
        } else {
            tokio::time::sleep(delay).await;
        }
        retries += 1;
    }
}

struct ResponseReporter<'a, R> {
    reasoning: bool,
    reporter: &'a mut R,
    streamed: &'a mut bool,
}

impl<R: Reporter> provider::Observer for ResponseReporter<'_, R> {
    fn delta(&mut self, delta: Delta<'_>) {
        if !self.reasoning && matches!(delta, Delta::Reasoning(_)) {
            return;
        }
        *self.streamed |= matches!(delta, Delta::Text(_) | Delta::Reasoning(_));
        self.reporter.event(Event::Delta(delta));
    }

    fn observation(&mut self, observation: provider::Observation) {
        self.reporter.event(Event::ProviderObservation(observation));
    }

    async fn flush(&mut self) {
        self.reporter.flush().await;
    }
}

pub(super) fn backoff(retries: u32) -> Duration {
    let base = Duration::from_secs(1u64 << retries.min(6)).min(Duration::from_secs(60));
    let jitter = crate::random::bytes::<1>().map_or(0, |[byte]| byte);
    base + Duration::from_millis(u64::from(jitter) * 2)
}
