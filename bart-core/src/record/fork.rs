use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::Arc,
};

use super::{
    ForkGuard, RECORD, Resumed, Sessions, Writer,
    format::{Entries, Entry},
};
use crate::history::Message;

impl Sessions {
    pub(crate) fn fork_source(
        &self,
        id: &str,
        live: Option<&ForkGuard>,
    ) -> io::Result<(File, Option<impl Drop + use<>>)> {
        let source = crate::persist::open(&self.record(id)?)?;
        let lock = if let Some(guard) = live {
            guard.verify(&source)?;
            None
        } else {
            Some(Writer::lock(source.try_clone()?)?)
        };
        Ok((source, lock))
    }

    pub(crate) fn finish_fork(
        &self,
        new_id: &str,
        staging: tempfile::TempDir,
    ) -> io::Result<Resumed> {
        let destination = self.dir(new_id);
        let resumed = self.resume_file(
            new_id,
            destination.join(RECORD),
            crate::persist::open_append(&staging.path().join(RECORD))?,
        )?;
        if resumed.conversation.history().is_empty() {
            return Err(io::Error::other("nothing to fork yet"));
        }
        File::open(staging.path())?.sync_all()?;
        let parent = File::open(&self.dir)?;
        fs::rename(staging.path(), &destination)?;
        if let Err(error) = parent.sync_all() {
            if let Err(cleanup) = fs::remove_dir_all(&destination) {
                return Err(io::Error::other(format!(
                    "cannot sync fork {new_id}: {error}; cannot clean up fork: {cleanup}"
                )));
            }
            return Err(error);
        }
        let _ = staging.keep();
        Ok(resumed)
    }
}

pub(crate) fn copy_record_file(
    source_file: &File,
    target_path: &Path,
    paths: &ForkPaths<'_>,
    mark_fork_name: bool,
) -> io::Result<()> {
    let writer = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(target_path)?;
    let mut writer = io::BufWriter::new(writer);
    let mut entries = Entries::new(source_file);
    while let Some(mut timed) = entries.read_timed()? {
        match &mut timed.entry {
            Entry::Name(name) if mark_fork_name && !name.ends_with(" (fork)") => {
                name.push_str(" (fork)");
            }
            Entry::Messages(messages)
            | Entry::Compact {
                window: messages, ..
            } => messages.iter_mut().for_each(|m| paths.message(m)),
            Entry::Repair { history, window } => history
                .iter_mut()
                .chain(window)
                .for_each(|(_, m)| paths.message(m)),
            _ => {}
        }
        serde_json::to_writer(&mut writer, &timed)?;
        writer.write_all(b"\n")?;
    }
    writer.flush()?;
    writer.get_ref().sync_all()
}

pub(crate) struct ForkPaths<'a> {
    pub(crate) source: &'a Path,
    pub(crate) destination: &'a Path,
}

impl ForkPaths<'_> {
    pub(crate) fn rebase(&self, path: &mut PathBuf) {
        if path.parent() == Some(self.source)
            && let Some(name) = path.file_name()
        {
            *path = self.destination.join(name);
        }
    }

    pub(crate) fn message(&self, message: &mut Message) {
        match message {
            Message::Media(image) => self.rebase(&mut image.path),
            Message::Assistant(assistant) => {
                for part in &mut assistant.parts {
                    if let crate::history::Content::Media(media) = &mut part.content {
                        self.rebase(&mut Arc::make_mut(media).path);
                    }
                }
            }
            Message::ToolResult(result) => {
                let result = Arc::make_mut(result);
                for file in &mut result.generated {
                    self.rebase(&mut file.path);
                }
                if let Some(saved) = &mut result.saved {
                    self.rebase(&mut saved.path);
                }
            }
            Message::Notification(crate::history::Notification {
                kind: crate::history::NotificationKind::JobFinished { capture, .. },
                ..
            }) => self.rebase(&mut capture.path),
            _ => {}
        }
    }
}
