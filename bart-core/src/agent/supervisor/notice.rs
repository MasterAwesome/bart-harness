use crate::history::{AgentOutcome, Notification, NotificationKind, Usage};
use std::sync::Arc;

use super::swarm::Batch;

pub(crate) enum Notice {
    Reply(Notification),
    Tagged {
        sender: String,
        post: i64,
        body: Arc<String>,
    },
    SwarmFinished(Batch),
}

impl Notice {
    pub(crate) fn reply(
        (name, generation): (&str, &str),
        task_id: u64,
        state: AgentOutcome,
        usage: Option<Usage>,
        reply: &str,
        oneoff: bool,
    ) -> Self {
        Self::Reply(Notification {
            text: format!(
                "<agent name=\"{}\" task=\"{task_id}\" state=\"{}\">\n{}\n</agent>",
                crate::xml::attr(name),
                state.label(),
                crate::xml::text(reply),
            )
            .into(),
            kind: NotificationKind::AgentEvent {
                woke: false,
                oneoff,
                name: name.into(),
                generation: generation.into(),
                task_id,
                state,
                usage,
            },
        })
    }

    pub(crate) fn render(self, grant: usize) -> Notification {
        match self {
            Self::Reply(note) => note,
            Self::Tagged { sender, post, body } => {
                Notification {
                    text: if body.len() <= grant {
                        body.as_str().into()
                    } else {
                        format!("Swarm #{post} from {sender}\n\nRead with swarm.read(after={}, limit=1).", post - 1).into()
                    },
                    kind: NotificationKind::Swarm {
                        sender: Some(sender),
                        woke: false,
                        usage: None,
                    },
                }
            }
            Self::SwarmFinished(batch) => Notification {
                text: "All swarm assignments finished. See swarm.tasks().".into(),
                kind: NotificationKind::Swarm {
                    sender: None,
                    woke: false,
                    usage: batch.usage,
                },
            },
        }
    }
}
