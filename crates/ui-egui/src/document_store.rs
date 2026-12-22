//! Documents kept by the app itself, for a host that has no file path to give: a page that opens
//! FigCraft on one of its own documents, named by a key (`data-document-key` on the canvas in the
//! browser build). The store holds each document's `.figcraft` bytes, as File ▸ Save writes them,
//! under that key.
//!
//! Every [`DocumentStore`] call returns at once with a [`Ticket`]; the result arrives later through
//! [`DocumentStore::poll`], read once per frame, so saving never holds up the window. The browser
//! keeps the documents in IndexedDB (`figcraft-web`), the desktop in a redb database
//! ([`RedbStore`]).

mod autosave;
#[cfg(test)]
mod autosave_tests;
mod badge;
#[cfg(not(target_arch = "wasm32"))]
mod native;
// Two attributes: clippy knows test code by `cfg(test)` on its own.
#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
mod native_tests;

pub use autosave::{AutosavePolicy, DocumentAutosave, Opening, SaveState};
pub use badge::{opening_message, save_state_badge};
#[cfg(not(target_arch = "wasm32"))]
pub use native::RedbStore;

/// The longest key taken (bytes).
const MAX_KEY_BYTES: usize = 1024;
/// The longest document name taken (characters).
const MAX_NAME_CHARS: usize = 255;
/// The name of a document the host doesn't name.
const UNNAMED: &str = "Untitled";

/// The key a document is kept under. Opaque to FigCraft: the host chooses it (one per user and
/// document, say), and only documents under the same key are ever read or replaced.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DocKey(String);

impl DocKey {
    /// `key` as a key: not empty, at most 1 KiB, no control characters.
    pub fn new(key: &str) -> Option<Self> {
        (!key.is_empty() && key.len() <= MAX_KEY_BYTES && !key.chars().any(char::is_control)).then(|| Self(key.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// One request to a store; its result comes back from [`DocumentStore::poll`] with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Ticket(u64);

/// A store's ticket numbers, each used once.
#[derive(Debug, Default)]
pub struct Tickets(u64);

impl Tickets {
    pub fn issue(&mut self) -> Ticket {
        self.0 += 1;
        Ticket(self.0)
    }
}

/// A kept document as [`DocumentStore::list`] lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredDoc {
    pub key: DocKey,
    pub name: String,
    /// When it was last saved (Unix milliseconds).
    pub updated_ms: u64,
    /// The size of its file (bytes).
    pub len: u64,
}

/// What a finished request gives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoreReply {
    Listed(Vec<StoredDoc>),
    /// The document's file, or `None` when nothing is kept under the key.
    Loaded(Option<Vec<u8>>),
    Saved,
    Deleted,
}

/// Why a request failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoreError {
    /// The platform has no storage to offer (storage turned off, for one).
    Unavailable(String),
    QuotaExceeded,
    /// What is kept can't be read as a document.
    Corrupt(String),
    Io(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable(why) => write!(f, "no storage available: {why}"),
            Self::QuotaExceeded => f.write_str("the storage is full"),
            Self::Corrupt(why) => write!(f, "the kept document is damaged: {why}"),
            Self::Io(why) => f.write_str(why),
        }
    }
}

/// Documents kept by key. Non-blocking: every call returns at once; results arrive through `poll`,
/// read once per frame.
pub trait DocumentStore {
    fn list(&mut self) -> Ticket;
    fn load(&mut self, key: &DocKey) -> Ticket;
    /// Replace what is kept under `key` with `bytes` as one change: a reader sees the old file or
    /// the new one, never part of either.
    fn save(&mut self, key: &DocKey, name: &str, bytes: Vec<u8>) -> Ticket;
    fn delete(&mut self, key: &DocKey) -> Ticket;
    fn poll(&mut self) -> Vec<(Ticket, Result<StoreReply, StoreError>)>;
}

/// The name a host gives its document (`data-document-name`), as a document name: trimmed, without
/// control characters, at most 255 characters; "Untitled" when there is none left.
pub fn document_name(given: Option<&str>) -> String {
    let name: String = given.unwrap_or_default().chars().filter(|c| !c.is_control()).take(MAX_NAME_CHARS).collect();
    match name.trim() {
        "" => UNNAMED.to_string(),
        trimmed => trimmed.to_string(),
    }
}
