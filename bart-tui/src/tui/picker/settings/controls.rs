use super::{Change, Preferences, Row, row};

pub(super) struct Toggle {
    name: &'static str,
    enabled: bool,
    pub(super) change: Change,
}

impl Toggle {
    fn new(name: &'static str, enabled: bool, change: Change) -> Self {
        Self {
            name,
            enabled,
            change,
        }
    }

    pub(super) fn row(&self) -> Row {
        row(self.name, if self.enabled { "[x]" } else { "[ ]" }, true)
    }

    pub(super) fn find(p: &Preferences, key: &str) -> Option<Self> {
        Self::permissions(p)
            .chain(Self::display(p))
            .find(|t| t.name == key)
    }

    pub(super) fn permissions(p: &Preferences) -> impl Iterator<Item = Self> {
        #[cfg(target_os = "linux")]
        {
            use crate::tool::Network;
            let sandbox = &p.permissions.sandbox;
            let network = sandbox.network == Network::On;
            std::iter::once(Self::new(
                "Sandbox",
                sandbox.enabled,
                Change::Sandbox(!sandbox.enabled),
            ))
            .chain(sandbox.enabled.then(|| {
                Self::new(
                    "Network",
                    network,
                    Change::Network(if network { Network::Off } else { Network::On }),
                )
            }))
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = p;
            std::iter::empty()
        }
    }

    pub(super) fn display(p: &Preferences) -> impl Iterator<Item = Self> {
        [
            Self::new("Diffs", p.diffs, Change::Diffs(!p.diffs)),
            Self::new(
                "Wait for quota resets",
                p.wait_for_reset,
                Change::WaitForReset(!p.wait_for_reset),
            ),
            Self::new(
                "Reasoning text",
                p.reasoning_summaries,
                Change::ReasoningSummaries(!p.reasoning_summaries),
            ),
        ]
        .into_iter()
    }
}
