use std::path::PathBuf;

use reqwest::Client;

use super::{Session, Settings, journal::Restored};
use crate::{
    auth::Store,
    mcp,
    preferences::{Current, State},
    record::{Resumed, Sessions},
    tool::{self, Context},
};

#[derive(Clone)]
pub struct Opener {
    pub sessions: Sessions,
    pub cwd: PathBuf,
    pub executable: PathBuf,
    pub client: Client,
    pub store: Store,
}

pub struct SessionPlan {
    opener: Opener,
    settings: Settings,
    preferences: State,
    catalog: super::routing::Catalog,
}

pub enum SessionSource {
    New,
    Resume(Box<Resumed>),
    Fork(String),
}

impl Opener {
    pub async fn open(
        self,
        settings: Settings,
        preferences: Current,
        source: SessionSource,
    ) -> Result<(Session, String), String> {
        self.prepare(settings, preferences)
            .await?
            .open(source)
            .await
    }

    pub async fn prepare(
        self,
        settings: Settings,
        preferences: Current,
    ) -> Result<SessionPlan, String> {
        let tier = preferences.effective.service_tier.clone();
        self.plan(settings, preferences.into(), tier.as_deref())
            .await
    }

    async fn plan(
        self,
        settings: Settings,
        preferences: State,
        requested_tier: Option<&str>,
    ) -> Result<SessionPlan, String> {
        let catalog =
            super::routing::Catalog::prepare(&self.client, &self.store, &settings, requested_tier)
                .await?;
        Ok(SessionPlan {
            opener: self,
            settings,
            preferences,
            catalog,
        })
    }

    fn construct(
        self,
        settings: Settings,
        preferences: State,
        source: SessionSource,
        nested: Option<PathBuf>,
    ) -> Result<(Session, String, Restored), String> {
        let root = nested.is_none().then(|| self.clone());
        let Self {
            sessions,
            cwd,
            executable,
            client,
            store,
        } = self;
        let confinement = preferences.snapshot().effective.permissions.confinement()?;
        let config = mcp::Config::load(&mcp::path(store.config_dir()))?;
        let fork = matches!(source, SessionSource::Fork(_));
        let resumed = match source {
            SessionSource::New => None,
            SessionSource::Resume(record) => Some(*record),
            SessionSource::Fork(id) => Some(
                sessions
                    .fork(&id)
                    .map_err(|error| format!("cannot fork: {error}"))?,
            ),
        };
        let fresh = resumed.is_none();
        let (id, record, restored) = if let Some(Resumed {
            id,
            record,
            conversation,
            name,
            prompt,
            ..
        }) = resumed
        {
            (
                id,
                record,
                Restored {
                    conversation,
                    name,
                    prompt,
                },
            )
        } else {
            let (id, record) = sessions
                .create(&settings.meta(&cwd), &super::prompt::project(&cwd))
                .map_err(|error| format!("cannot create a session record: {error}"))?;
            (id, record, Restored::default())
        };
        let dir = nested.unwrap_or_else(|| sessions.dir(&id));
        let place = tool::Place {
            cwd,
            executable,
            spill_dir: dir.join("output"),
            confinement,
        };
        let cleanup_dir = |record: crate::record::Recorder, error: String| -> String {
            drop(record);
            if fork && let Err(cleanup) = sessions.delete(&id) {
                return format!("{error}; cannot clean up fork: {cleanup}");
            }
            if fresh && let Err(cleanup) = sessions.delete_if_empty(&id) {
                return format!("{error}; cannot clean up session {id}: {cleanup}");
            }
            error
        };
        let setup = Context::open_at(
            place,
            tool::OUTPUT_BUDGET_BYTES,
            Some(record.weak_writer()),
            |place| mcp::Registry::start(&config, place.clone(), &client, &store),
        );
        let mut context = match setup {
            Ok(context) => context,
            Err(error) => {
                return Err(cleanup_dir(
                    record,
                    format!("cannot open saved outputs: {error}"),
                ));
            }
        };
        if let Some(opener) = root {
            match super::supervisor::AgentSupervisor::open(
                opener,
                &dir,
                settings.clone(),
                preferences.clone(),
                context.jobs.clone(),
                &restored.conversation,
            ) {
                Ok(supervisor) => context.supervisor = Some(supervisor),
                Err(error) => return Err(cleanup_dir(record, error)),
            }
        } else {
            context.set_turn_mode(tool::TurnMode::Subagent);
        }
        let session = Session::new(
            client,
            store,
            settings,
            preferences,
            context,
            id.clone(),
            Some(record),
        );
        Ok((session, id, restored))
    }
}

impl SessionPlan {
    pub async fn open(self, source: SessionSource) -> Result<(Session, String), String> {
        self.open_in(source, None, None).await
    }

    pub async fn fork(
        self,
        id: String,
        context: std::sync::Arc<Context>,
    ) -> Result<(Session, String), String> {
        self.open_in(SessionSource::Fork(id), None, Some(context))
            .await
    }

    pub(super) async fn worker(
        opener: Opener,
        settings: Settings,
        preferences: State,
        dir: PathBuf,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<Session, String> {
        if cancel.is_cancelled() {
            return Err("cancelled".into());
        }
        let sessions = opener.sessions.clone();
        let path = dir.clone();
        let record = tokio::task::spawn_blocking(move || sessions.open_nested(&path).map(Box::new))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("cannot resume subagent: {e}"))?;
        if cancel.is_cancelled() {
            drop(record);
            return Err("cancelled".into());
        }
        let plan = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                drop(record);
                return Err("cancelled".into());
            }
            plan = opener.plan(settings, preferences, None) => plan?,
        };
        let (mut session, _) = plan
            .open_in(SessionSource::Resume(record), Some(dir), None)
            .await?;
        if cancel.is_cancelled() {
            let _ = session.finish_runtime().await;
            return Err("cancelled".into());
        }
        Ok(session)
    }

    async fn open_in(
        self,
        source: SessionSource,
        nested: Option<PathBuf>,
        fork: Option<std::sync::Arc<Context>>,
    ) -> Result<(Session, String), String> {
        let Self {
            opener,
            settings,
            preferences,
            catalog,
        } = self;
        let meta = (!matches!(source, SessionSource::New)).then(|| settings.meta(&opener.cwd));
        let (mut session, id, restored) = tokio::task::spawn_blocking(move || {
            let _guard = fork
                .as_ref()
                .and_then(|ctx| ctx.agents())
                .map(|agents| agents.guard_fork())
                .transpose()?;
            if fork.is_some_and(|ctx| ctx.jobs.any()) {
                return Err("wait for background jobs to finish before forking".into());
            }
            opener.construct(settings, preferences, source, nested)
        })
        .await
        .map_err(|error| format!("session opening worker failed: {error}"))??;
        session.routing.catalog = catalog;
        session.resume(meta.as_ref(), restored).await;
        Ok((session, id))
    }
}
