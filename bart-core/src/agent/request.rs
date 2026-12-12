use std::time::Duration;

use super::{Error, Event, Reporter, routing::Routing};
use crate::{
    diagnostics::{Attempts, Log},
    history::{Assistant, Content},
    provider::{self, Delta, Request, Retry},
};

const MAX_RETRIES: u32 = 5;
pub(super) const NAME: &str = "Name this session from the user's first prompt. Do not continue the work. Reply with only JSON like {\"name\": \"fix-diff-padding\"}: two or three lowercase words joined by hyphens.";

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
        let retry = error.retry();
        let can_retry = match retry {
            Retry::Reset(_) => routing.preferences().effective.wait_for_reset,
            Retry::After(_) => true,
            Retry::No => false,
        };
        if !can_retry {
            return Err(Error::Model(error));
        }
        if retries >= MAX_RETRIES {
            if !routing.transport.fall_back(request).await {
                return Err(Error::Model(error));
            }
            retries = 0;
            if let Some(attempts) = &mut attempts {
                attempts.renumber_next(2);
            }
        }
        let delay = match retry {
            Retry::Reset(delay) => {
                on_event.event(Event::WaitingForReset {
                    error: &error,
                    delay,
                });
                delay
            }
            Retry::After(hint) => {
                let delay = hint.unwrap_or_else(|| backoff(retries));
                on_event.event(Event::Retrying {
                    error: &error,
                    delay,
                    discarded: streamed,
                });
                delay
            }
            Retry::No => unreachable!("checked above"),
        };
        if let Some(attempts) = &attempts {
            attempts.retry(delay, matches!(retry, Retry::Reset(_)));
        }
        on_event.flush().await;
        if matches!(retry, Retry::Reset(_)) {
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

pub(super) async fn name(
    routing: &Routing,
    diagnostics: Option<&std::sync::Arc<Log>>,
    mut request: Request<'_>,
    on_event: &mut impl Reporter,
) -> Result<String, String> {
    request.service_tier = Default::default();
    request.reasoning_effort = routing
        .cached()
        .filter(|model| model.supports_effort("low") == Some(true))
        .map(|_| "low");
    request.summaries = false;
    request.verbosity = None;
    let mut attempts = diagnostics.map(|log| Attempts::new(log, 1));
    let assistant = routing
        .transport
        .isolated(
            &routing.client,
            &routing.store,
            &request,
            StatusReporter(on_event),
            attempts.as_mut(),
        )
        .await
        .map_err(|error| error.to_string())?;
    on_event.event(Event::Responded(assistant.usage));
    if assistant.refused {
        on_event.event(Event::Refused);
        return Err("the model declined to name the session".into());
    }
    #[derive(serde::Deserialize)]
    struct Name {
        name: String,
    }
    let text = assistant_text(&assistant).collect::<String>();
    serde_json::from_str::<Name>(text.trim())
        .map(|reply| reply.name)
        .map_err(|_| "the model did not reply with {\"name\": ...}".into())
}

struct StatusReporter<'a, R>(&'a mut R);

impl<R: Reporter> provider::Observer for StatusReporter<'_, R> {
    fn delta(&mut self, _: Delta<'_>) {}

    fn observation(&mut self, observation: provider::Observation) {
        self.0.event(Event::ProviderObservation(observation));
    }

    async fn flush(&mut self) {
        self.0.flush().await;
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

fn assistant_text(assistant: &Assistant) -> impl Iterator<Item = &str> {
    assistant
        .parts
        .iter()
        .filter_map(|part| match &part.content {
            Content::Text(text) => Some(&**text),
            _ => None,
        })
}

pub(super) fn backoff(retries: u32) -> Duration {
    let base = Duration::from_secs(1u64 << retries.min(6)).min(Duration::from_secs(60));
    let jitter = crate::random::bytes::<1>().map_or(0, |[byte]| byte);
    base + Duration::from_millis(u64::from(jitter) * 2)
}
