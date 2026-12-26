use super::supervisor;
use crate::{
    history::Message,
    record::{ForkGuard, ForkPaths, RECORD, Resumed, Sessions, copy_record_file},
    tool,
};
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::Path,
};

impl Sessions {
    pub(crate) fn fork(&self, id: &str, live: Option<&ForkGuard>) -> io::Result<Resumed> {
        let source_dir = self.dir(id);
        let (source_file, _source_lock) = self.fork_source(id, live)?;
        let new_id = crate::random::uuid_v7()?;
        let destination = self.dir(&new_id);
        let staging = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(&source_dir)?;
        let paths = ForkPaths {
            source: &source_dir.join("output"),
            destination: &destination.join("output"),
        };
        copy_output_dir(&staging.path().join("output"), &paths)?;
        copy_record_file(&source_file, &staging.path().join(RECORD), &paths, true)?;
        supervisor::swarm::snapshot(&self.resolve_root(&source_dir)?, staging.path())?;
        let source_agents = source_dir.join("agents");
        if source_agents.try_exists()? {
            let dest_agents = staging.path().join("agents");
            DirBuilder::new().mode(0o700).create(&dest_agents)?;
            for entry in fs::read_dir(&source_agents)? {
                let entry = entry?;
                if !entry.file_type()?.is_dir() {
                    continue;
                }
                let name = entry.file_name();
                if name.to_str().is_none_or(|name| name.starts_with('.')) {
                    continue;
                }
                let child_source = entry.path();
                let child_record = child_source.join(RECORD);
                let child_file = crate::persist::open(&child_record).map_err(|error| {
                    io::Error::new(
                        error.kind(),
                        format!("cannot copy {}: {error}", child_record.display()),
                    )
                })?;
                let child_staging = dest_agents.join(&name);
                DirBuilder::new().mode(0o700).create(&child_staging)?;
                let child_paths = ForkPaths {
                    source: &child_source.join("output"),
                    destination: &destination.join("agents").join(&name).join("output"),
                };
                copy_output_dir(&child_staging.join("output"), &child_paths)?;
                copy_record_file(
                    &child_file,
                    &child_staging.join(RECORD),
                    &child_paths,
                    false,
                )?;
                File::open(&child_staging)?.sync_all()?;
            }
            File::open(&dest_agents)?.sync_all()?;
        }
        self.finish_fork(&new_id, staging)
    }
}

fn copy_output_dir(target: &Path, paths: &ForkPaths<'_>) -> io::Result<()> {
    let source = paths.source;
    if !source.try_exists()? {
        return Ok(());
    }
    DirBuilder::new().mode(0o700).create(target)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        if !entry.file_type()?.is_file() || name == tool::RUN_JOURNAL {
            continue;
        }
        let destination = target.join(&name);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&destination)?;
        if name == tool::RUN_DATABASE {
            tool::snapshot_runs(&entry.path(), &destination)?;
        } else {
            paths.copy_artifact(&entry.path(), &destination, &mut file)?;
        }
        file.sync_all()?;
    }
    File::open(target)?.sync_all()
}

impl ForkPaths<'_> {
    fn copy_artifact(&self, source: &Path, target: &Path, file: &mut File) -> io::Result<()> {
        let name = source
            .file_stem()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let numbered = |prefix| {
            name.strip_prefix(prefix)
                .is_some_and(|id| id.parse::<u64>().is_ok())
        };
        if source.extension().is_some_and(|ext| ext == "json") && numbered("history-") {
            let mut messages: Vec<Message> =
                serde_json::from_reader(io::BufReader::new(crate::persist::open(source)?))?;
            for message in &mut messages {
                self.message(message);
            }
            let mut writer = io::BufWriter::new(file);
            serde_json::to_writer(&mut writer, &messages)?;
            io::Write::flush(&mut writer)
        } else if source.extension().is_some_and(|ext| ext == "json") && numbered("job-") {
            tool::copy_job_result(source, target, |path| self.rebase(path))
        } else {
            io::copy(&mut crate::persist::open(source)?, file).map(|_| ())
        }
    }
}
