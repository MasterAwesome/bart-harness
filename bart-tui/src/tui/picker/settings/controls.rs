use super::{Change, Preferences, Row, row};
use crate::tui::palette::Ink;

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
        let mut r = row(self.name, if self.enabled { "[x]" } else { "[ ]" }, true);
        if self.enabled {
            r.note_style = crate::tui::theme().style(Ink::Accent).bold();
        }
        r
    }

    pub(super) fn find(p: &Preferences, key: &str) -> Option<Self> {
        Self::permissions(p)
            .chain([Self::diffs(p), Self::subagents(p), Self::wait_for_reset(p)])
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

    pub(super) fn diffs(p: &Preferences) -> Self {
        Self::new("Diffs", p.diffs, Change::Diffs(!p.diffs))
    }

    pub(super) fn subagents(p: &Preferences) -> Self {
        Self::new("Subagents", p.subagents, Change::Subagents(!p.subagents))
    }

    pub(super) fn wait_for_reset(p: &Preferences) -> Self {
        Self::new(
            "Wait for quota resets",
            p.wait_for_reset,
            Change::WaitForReset(!p.wait_for_reset),
        )
    }
}
