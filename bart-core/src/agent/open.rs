use std::path::PathBuf;

use reqwest::Client;

use super::{Session, Settings, journal::Restored};
use crate::{
    auth::Store,
    mcp,
    preferences::Current,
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
    preferences: Current,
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
        let catalog = super::routing::Catalog::prepare(
            &self.client,
            &self.store,
            &settings,
            preferences.effective.service_tier.as_deref(),
        )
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
        preferences: Current,
        source: SessionSource,
    ) -> Result<(Session, String, Restored), String> {
        let Self {
            sessions,
            cwd,
            executable,
            client,
            store,
        } = self;
        let confinement = preferences.effective.permissions.confinement()?;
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
        let place = tool::Place {
            cwd,
            executable,
            spill_dir: sessions.dir(&id).join("output"),
            confinement,
        };
        let setup = Context::open_at(
            place,
            tool::OUTPUT_BUDGET_BYTES,
            Some(record.weak_writer()),
            |place| mcp::Registry::start(&config, place.clone(), &client, &store),
        );
        let context = match setup {
            Ok(context) => context,
            Err(error) => {
                drop(record);
                let error = format!("cannot open saved outputs: {error}");
                if fork && let Err(cleanup) = sessions.delete(&id) {
                    return Err(format!("{error}; cannot clean up fork: {cleanup}"));
                }
                if fresh && let Err(cleanup) = sessions.delete_if_empty(&id) {
                    return Err(format!("{error}; cannot clean up session {id}: {cleanup}"));
                }
                return Err(error);
            }
        };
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
        let Self {
            opener,
            settings,
            preferences,
            catalog,
        } = self;
        let meta = (!matches!(source, SessionSource::New)).then(|| settings.meta(&opener.cwd));
        let (mut session, id, restored) =
            tokio::task::spawn_blocking(move || opener.construct(settings, preferences, source))
                .await
                .map_err(|error| format!("session opening worker failed: {error}"))??;
        session.routing.catalog = catalog;
        session.resume(meta.as_ref(), restored).await;
        Ok((session, id))
    }
}
