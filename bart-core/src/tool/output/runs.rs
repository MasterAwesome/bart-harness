use std::{fs, io, path::Path};

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::Deserialize;
use sha2::{Digest, Sha256};

pub(crate) const DATABASE: &str = "runs.sqlite3";
pub(crate) const JOURNAL: &str = "runs.sqlite3-journal";
const PAGE_BYTES: u64 = 4096;
// Reserve space for the rollback journal. Run inserts add payload pages and
// change only existing table and index pages on the insertion paths.
const JOURNAL_HEADROOM: u64 = 4 * 1024 * 1024;
pub(in crate::tool) const READ_BYTES: usize = 512 * 1024;

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(in crate::tool) enum View {
    Display,
    Stdout,
    Stderr,
    Combined,
}

impl View {
    const fn column(self) -> &'static str {
        match self {
            Self::Display => "display",
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
            Self::Combined => "combined",
        }
    }

    const fn extension(self) -> &'static str {
        match self {
            Self::Display => "log",
            _ => self.column(),
        }
    }

    fn file(self, key: Key) -> String {
        format!("run-{}-{}.{}", key.cell, key.run, self.extension())
    }

    fn reference(self, key: Key) -> String {
        let field = match self {
            Self::Display => "run",
            _ => self.column(),
        };
        format!("bart.cells[{}].{field}[{}]", key.cell, key.run)
    }
}

#[derive(Clone, Copy, Deserialize)]
pub(in crate::tool) struct Key {
    cell: i64,
    run: u32,
}

impl Key {
    pub(super) fn new(cell: u64, run: u32) -> io::Result<Self> {
        Ok(Self {
            cell: i64::try_from(cell).map_err(io::Error::other)?,
            run,
        })
    }

    fn params(self) -> [i64; 2] {
        [self.cell, i64::from(self.run)]
    }
}

pub(super) struct Store(Connection);

impl Store {
    pub(super) fn open(path: &Path, limit: u64) -> io::Result<Self> {
        let db = Connection::open(path).map_err(db_error)?;
        db.execute_batch(
            "PRAGMA page_size = 4096; PRAGMA journal_mode = DELETE;
            PRAGMA synchronous = FULL; PRAGMA cache_spill = OFF; PRAGMA foreign_keys = ON;
            PRAGMA trusted_schema = OFF;",
        )
        .map_err(db_error)?;
        let mut store = Self(db);
        store.limit(limit)?;
        store
            .0
            .execute_batch(
                "BEGIN;
            CREATE TABLE IF NOT EXISTS blobs (
                id INTEGER PRIMARY KEY, digest BLOB NOT NULL, body BLOB NOT NULL
            ) STRICT;
            CREATE INDEX IF NOT EXISTS blobs_digest ON blobs(digest);
            CREATE TABLE IF NOT EXISTS runs (
                cell_id INTEGER NOT NULL, run_id INTEGER NOT NULL,
                display INTEGER REFERENCES blobs(id), stdout INTEGER REFERENCES blobs(id),
                stderr INTEGER REFERENCES blobs(id), combined INTEGER REFERENCES blobs(id),
                PRIMARY KEY (cell_id, run_id)
            ) STRICT;
            COMMIT;",
            )
            .map_err(db_error)?;
        Ok(store)
    }

    fn limit(&mut self, bytes: u64) -> io::Result<()> {
        let pages = bytes / PAGE_BYTES;
        if pages == 0 {
            return Err(super::session_limit());
        }
        let maximum: u64 = self
            .0
            .pragma_update_and_check(
                None,
                "max_page_count",
                i64::try_from(pages).map_err(io::Error::other)?,
                |row| row.get::<_, i64>(0).map(i64::unsigned_abs),
            )
            .map_err(db_error)?;
        if maximum > pages {
            return Err(super::session_limit());
        }
        Ok(())
    }

    pub(super) fn save(
        &mut self,
        key: Key,
        views: [Option<&[u8]>; 4],
        limit: u64,
    ) -> io::Result<()> {
        self.limit(limit)?;
        let tx = self.0.transaction().map_err(db_error)?;
        let mut ids = [None; 4];
        for (index, view) in views.iter().enumerate() {
            if let Some(bytes) = view {
                ids[index] =
                    if let Some(equal) = views[..index].iter().position(|prior| prior == view) {
                        ids[equal]
                    } else {
                        Some(intern(&tx, bytes, &Sha256::digest(bytes)).map_err(db_error)?)
                    };
            }
        }
        tx.execute(
            "INSERT INTO runs VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![key.cell, key.run, ids[0], ids[1], ids[2], ids[3]],
        )
        .map_err(db_error)?;
        tx.commit().map_err(db_error)
    }
}

fn intern(db: &Connection, body: &[u8], digest: &[u8]) -> rusqlite::Result<i64> {
    let mut lookup = db.prepare("SELECT id, length(body) FROM blobs WHERE digest = ?1")?;
    let mut candidates = lookup.query([digest])?;
    while let Some(row) = candidates.next()? {
        let id = row.get(0)?;
        if row.get::<_, i64>(1)?.unsigned_abs() != body.len() as u64 {
            continue;
        }
        if body.is_empty() {
            return Ok(id);
        }
        let blob = db.blob_open("main", "blobs", "body", id, true)?;
        let mut block = [0; 16 * 1024];
        let mut matches = true;
        for (index, part) in body.chunks(block.len()).enumerate() {
            let offset = index * block.len();
            let block = &mut block[..part.len()];
            blob.read_at_exact(block, offset)?;
            if block != part {
                matches = false;
                break;
            }
        }
        if matches {
            return Ok(id);
        }
    }
    db.execute(
        "INSERT INTO blobs(digest, body) VALUES (?1, ?2)",
        params![digest, body],
    )?;
    Ok(db.last_insert_rowid())
}

fn db_error(error: rusqlite::Error) -> io::Error {
    if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull) {
        super::session_limit()
    } else {
        io::Error::other(error)
    }
}

fn reader(path: &Path) -> io::Result<Option<Connection>> {
    if !path.try_exists()? {
        return Ok(None);
    }
    let flags = if path.with_file_name(JOURNAL).try_exists()? {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let db = Connection::open_with_flags(path, flags).map_err(db_error)?;
    db.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(db_error)?;
    db.pragma_update(None, "trusted_schema", false)
        .map_err(db_error)?;
    Ok(Some(db))
}

fn blob(db: Option<&Connection>, key: Key, view: View) -> io::Result<rusqlite::blob::Blob<'_>> {
    let missing = || {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("{} does not exist in this session", view.reference(key)),
        )
    };
    let db = db.ok_or_else(missing)?;
    let id: Option<Option<i64>> = db
        .query_row(
            &format!(
                "SELECT {} FROM runs WHERE cell_id = ?1 AND run_id = ?2",
                view.column()
            ),
            key.params(),
            |row| row.get(0),
        )
        .optional()
        .map_err(db_error)?;
    db.blob_open(
        "main",
        "blobs",
        "body",
        id.flatten().ok_or_else(missing)?,
        true,
    )
    .map_err(db_error)
}

fn length(path: &Path) -> io::Result<u64> {
    match fs::metadata(path) {
        Ok(metadata) => Ok(metadata.len()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error),
    }
}

impl super::Storage {
    pub(super) fn save_run(&self, key: Key, views: [Option<&[u8]>; 4]) -> io::Result<()> {
        let path = self.dir.join(DATABASE);
        let mut store = self
            .runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut usage = self
            .usage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = length(&path)?.saturating_add(length(&self.dir.join(JOURNAL))?);
        let limit = super::MAX_SESSION_BYTES
            .saturating_sub(usage.saturating_sub(before))
            .saturating_sub(JOURNAL_HEADROOM);
        let result = (|| {
            let store = match store.as_mut() {
                Some(store) => store,
                None => store.insert(Store::open(&path, limit)?),
            };
            store.save(key, views, limit)
        })();
        *usage = usage
            .saturating_sub(before)
            .saturating_add(length(&path)?)
            .saturating_add(length(&self.dir.join(JOURNAL))?);
        result
    }

    fn with_runs<T>(&self, f: impl FnOnce(Option<&Connection>) -> io::Result<T>) -> io::Result<T> {
        let store = self
            .runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(store) = store.as_ref() {
            f(Some(&store.0))
        } else {
            f(reader(&self.dir.join(DATABASE))?.as_ref())
        }
    }

    pub(in crate::tool) fn run_numbers(&self, cell: i64, view: View) -> io::Result<Vec<u32>> {
        self.with_runs(|db| {
            let Some(db) = db else {
                return Ok(Vec::new());
            };
            let mut query = db
                .prepare(&format!(
                    "SELECT run_id FROM runs WHERE cell_id = ?1 AND {} IS NOT NULL ORDER BY run_id",
                    view.column(),
                ))
                .map_err(db_error)?;
            query
                .query_map([cell], |row| row.get(0))
                .map_err(db_error)?
                .collect::<rusqlite::Result<_>>()
                .map_err(db_error)
        })
    }

    pub(in crate::tool) fn read_run(
        &self,
        key: Key,
        view: View,
        offset: u64,
        count: usize,
    ) -> io::Result<Vec<u8>> {
        self.with_runs(|db| {
            let blob = blob(db, key, view)?;
            let offset = usize::try_from(offset).unwrap_or(usize::MAX);
            let count = count.min(READ_BYTES).min(blob.len().saturating_sub(offset));
            let mut bytes = vec![0; count];
            if count > 0 {
                blob.read_at_exact(&mut bytes, offset).map_err(db_error)?;
            }
            Ok(bytes)
        })
    }

    pub(in crate::tool) fn export_run(&self, key: Key, view: View) -> io::Result<()> {
        let _lease = self.try_lease_writer()?;
        self.with_runs(|db| {
            let path = self.dir.join(view.file(key));
            if path.try_exists()? {
                return Ok(());
            }
            let mut blob = blob(db, key, view)?;
            let bytes = blob.len() as u64;
            if !self.reserve(bytes) {
                return Err(super::session_limit());
            }
            let result = (|| {
                let mut file = tempfile::NamedTempFile::new_in(&self.dir)?;
                io::copy(&mut blob, &mut file)?;
                file.as_file().sync_all()?;
                file.persist_noclobber(&path).map_err(|error| error.error)?;
                fs::File::open(&self.dir)
                    .and_then(|dir| dir.sync_all())
                    .inspect_err(|_| {
                        let _ = fs::remove_file(&path);
                    })
            })();
            if result.is_err() {
                self.release(bytes);
            }
            result
        })
    }
}

pub(crate) fn snapshot(source: &Path, target: &Path) -> io::Result<()> {
    let Some(db) = reader(source)? else {
        return Ok(());
    };
    db.backup("main", target, None::<fn(rusqlite::backup::Progress)>)
        .map_err(db_error)?;
    fs::File::open(target)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::output::{MAX_SESSION_BYTES, Storage};

    #[test]
    fn hash_matches_are_verified_before_reusing_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(&directory.path().join(DATABASE), MAX_SESSION_BYTES).unwrap();
        let digest = Sha256::digest(b"first");
        let first = intern(&store.0, b"first", &digest).unwrap();
        let collision = intern(&store.0, b"other", &digest).unwrap();
        assert_ne!(first, collision);
        assert_eq!(intern(&store.0, b"first", &digest).unwrap(), first);
        assert_eq!(intern(&store.0, b"other", &digest).unwrap(), collision);
    }

    #[test]
    fn a_run_that_exceeds_the_budget_leaves_prior_captures_intact() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        let key = Key::new(1, 1).unwrap();
        let storage = Storage::open(path, None).unwrap();
        let first = [
            Some(b"sealed".as_slice()),
            Some(b"sealed".as_slice()),
            Some(b"".as_slice()),
            None,
        ];
        storage.save_run(key, first).unwrap();
        let before = length(&path.join(DATABASE)).unwrap();
        assert!(storage.reserve(MAX_SESSION_BYTES - JOURNAL_HEADROOM - before - 8 * PAGE_BYTES));
        let large = vec![b'x'; 16 * usize::try_from(PAGE_BYTES).unwrap()];
        let second = Key::new(1, 2).unwrap();
        let error = storage
            .save_run(second, [Some(&large), None, None, None])
            .unwrap_err();
        assert!(error.to_string().contains("session artifact limit reached"));
        assert_eq!(length(&path.join(DATABASE)).unwrap(), before);
        assert_eq!(storage.run_numbers(1, View::Display).unwrap(), [1]);
        let fork = tempfile::tempdir().unwrap();
        snapshot(&path.join(DATABASE), &fork.path().join(DATABASE)).unwrap();
        drop(storage);
        for home in [path, fork.path()] {
            let storage = Storage::open(home, None).unwrap();
            assert_eq!(
                storage.read_run(key, View::Stdout, 0, 1024).unwrap(),
                b"sealed"
            );
            assert_eq!(storage.read_run(key, View::Stderr, 0, 1024).unwrap(), b"");
            let absent = storage.read_run(key, View::Combined, 0, 1024).unwrap_err();
            assert_eq!(absent.kind(), io::ErrorKind::NotFound);
        }
    }
}
