//! The desktop's document store: a redb database, `documents.redb` in the folder it is given (the
//! app's data folder), table `documents`: the key, and the name, when it was saved and the file.
//! Requests run in order on a thread of their own, so a large file never holds up the window.

use std::path::Path;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;

use redb::{Database, ReadableDatabase as _, ReadableTable as _, TableDefinition};

use super::{DocKey, DocumentStore, StoreError, StoreReply, StoredDoc, Ticket, Tickets};

/// The database's file in the folder [`RedbStore::open`] is given.
const FILE: &str = "documents.redb";
/// Key → (name, when it was saved in Unix milliseconds, the `.figcraft` file).
const DOCUMENTS: TableDefinition<&str, (&str, u64, &[u8])> = TableDefinition::new("documents");

type Reply = (Ticket, Result<StoreReply, StoreError>);

enum Job {
    List,
    Load(DocKey),
    Save(DocKey, String, Vec<u8>),
    Delete(DocKey),
}

pub struct RedbStore {
    /// `None` only while the store is dropped.
    jobs: Option<Sender<(Ticket, Job)>>,
    /// The store's thread, which holds the database open.
    thread: Option<JoinHandle<()>>,
    replies: Receiver<Reply>,
    tickets: Tickets,
    /// Requests the store's thread can no longer take, answered at the next poll.
    refused: Vec<Reply>,
}

impl RedbStore {
    /// The store in `folder` (made if missing). `wake` is called from the store's thread after each
    /// reply, so the window draws a frame that polls it.
    pub fn open(folder: &Path, wake: impl Fn() + Send + 'static) -> Result<Self, StoreError> {
        std::fs::create_dir_all(folder).map_err(|e| StoreError::Io(e.to_string()))?;
        let db = Database::create(folder.join(FILE)).map_err(|e| store_error(e.into()))?;
        let (jobs, inbox) = channel::<(Ticket, Job)>();
        let (outbox, replies) = channel();
        let thread = std::thread::Builder::new()
            .name("figcraft-documents".into())
            .spawn(move || {
                for (ticket, job) in inbox {
                    if outbox.send((ticket, run(&db, job))).is_err() {
                        return;
                    }
                    wake();
                }
            })
            .map_err(|e| StoreError::Unavailable(e.to_string()))?;
        Ok(Self { jobs: Some(jobs), thread: Some(thread), replies, tickets: Tickets::default(), refused: Vec::new() })
    }

    fn request(&mut self, job: Job) -> Ticket {
        let ticket = self.tickets.issue();
        if !self.jobs.as_ref().is_some_and(|jobs| jobs.send((ticket, job)).is_ok()) {
            self.refused.push((ticket, Err(StoreError::Unavailable("the document store stopped".into()))));
        }
        ticket
    }
}

/// Dropping the store waits for the requests already made, so no save is cut off as the app quits,
/// and the database is free to open again.
impl Drop for RedbStore {
    fn drop(&mut self) {
        self.jobs = None;
        if self.thread.take().is_some_and(|thread| thread.join().is_err()) {
            log::error!("the document store's thread stopped on an internal error");
        }
    }
}

impl DocumentStore for RedbStore {
    fn list(&mut self) -> Ticket {
        self.request(Job::List)
    }

    fn load(&mut self, key: &DocKey) -> Ticket {
        self.request(Job::Load(key.clone()))
    }

    fn save(&mut self, key: &DocKey, name: &str, bytes: Vec<u8>) -> Ticket {
        self.request(Job::Save(key.clone(), name.to_string(), bytes))
    }

    fn delete(&mut self, key: &DocKey) -> Ticket {
        self.request(Job::Delete(key.clone()))
    }

    fn poll(&mut self) -> Vec<Reply> {
        let mut replies = std::mem::take(&mut self.refused);
        replies.extend(self.replies.try_iter());
        replies
    }
}

fn run(db: &Database, job: Job) -> Result<StoreReply, StoreError> {
    match job {
        Job::List => list(db).map(StoreReply::Listed),
        Job::Load(key) => load(db, &key).map(StoreReply::Loaded),
        Job::Save(key, name, bytes) => save(db, &key, &name, &bytes).map(|()| StoreReply::Saved),
        Job::Delete(key) => delete(db, &key).map(|()| StoreReply::Deleted),
    }
    .map_err(store_error)
}

fn list(db: &Database) -> Result<Vec<StoredDoc>, redb::Error> {
    let read = db.begin_read()?;
    let table = match read.open_table(DOCUMENTS) {
        Ok(table) => table,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut docs = Vec::new();
    for entry in table.iter()? {
        let (key, value) = entry?;
        let (name, updated_ms, bytes) = value.value();
        // A key is only ever written through `DocKey`, so one that isn't is damage: left out.
        if let Some(key) = DocKey::new(key.value()) {
            docs.push(StoredDoc { key, name: name.to_string(), updated_ms, len: bytes.len() as u64 });
        }
    }
    Ok(docs)
}

fn load(db: &Database, key: &DocKey) -> Result<Option<Vec<u8>>, redb::Error> {
    let read = db.begin_read()?;
    let table = match read.open_table(DOCUMENTS) {
        Ok(table) => table,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    Ok(table.get(key.as_str())?.map(|value| value.value().2.to_vec()))
}

fn save(db: &Database, key: &DocKey, name: &str, bytes: &[u8]) -> Result<(), redb::Error> {
    let write = db.begin_write()?;
    write.open_table(DOCUMENTS)?.insert(key.as_str(), (name, now_ms(), bytes))?;
    write.commit()?;
    Ok(())
}

fn delete(db: &Database, key: &DocKey) -> Result<(), redb::Error> {
    let write = db.begin_write()?;
    write.open_table(DOCUMENTS)?.remove(key.as_str())?;
    write.commit()?;
    Ok(())
}

fn store_error(e: redb::Error) -> StoreError {
    match e {
        redb::Error::Corrupted(why) => StoreError::Corrupt(why),
        redb::Error::Io(e) if e.kind() == std::io::ErrorKind::StorageFull => StoreError::QuotaExceeded,
        other => StoreError::Io(other.to_string()),
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}
