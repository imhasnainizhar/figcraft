//! Autosave of a document kept in a [`DocumentStore`]: it opens the document kept under its key
//! (or a new one when none is), and saves the whole document after every change, by
//! [`AutosavePolicy`]'s timing.

use std::sync::Arc;

use base64::Engine as _;
use figcraft_engine::cmd::file::FileSnapshot;
use figcraft_engine::doc::Document;
use figcraft_engine::{DocState, Session};
use figcraft_format::{Branch, Version};
use serde_json::{Value, json};

use super::{DocKey, DocumentStore, StoreError, StoreReply, Ticket};

/// A save starts this long after the last change (seconds)…
pub const SAVE_AFTER_IDLE_SECS: f64 = 1.0;
/// …or this long after the first unsaved change, whichever comes first (seconds).
pub const SAVE_AT_LEAST_EVERY_SECS: f64 = 10.0;
/// A failed save is tried again after this long, doubled after each failure in a row…
const FIRST_RETRY_SECS: f64 = 1.0;
/// …up to this long (seconds).
const LONGEST_RETRY_SECS: f64 = 30.0;

/// Where saving stands, as the page shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveState {
    /// Every change is in the store.
    Saved,
    /// Changes are waiting for their save, or being saved.
    Saving,
    /// The last save failed: the changes are kept and tried again.
    Retrying,
}

/// Unsaved changes: when the first came and when the last did (seconds).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Changes {
    first: f64,
    last: f64,
}

impl Changes {
    fn with(self, other: Option<Changes>) -> Changes {
        other.map_or(self, |o| Changes { first: self.first.min(o.first), last: self.last.max(o.last) })
    }
}

/// When to save, on a clock the caller gives (seconds, monotonic). Pure timing: it never sees the
/// document or the store. One save at a time; changes made while one runs wait for the next; a
/// failed save puts its changes back and the next try waits 1 s, 2 s, 4 s … at most 30 s.
#[derive(Debug, Default)]
pub struct AutosavePolicy {
    unsaved: Option<Changes>,
    /// The save running, with the changes it covers.
    saving: Option<Changes>,
    failures: u32,
    retry_at: f64,
    /// The next save starts as soon as it can, without the waits above.
    asked: bool,
}

impl AutosavePolicy {
    /// The document changed at `now`.
    pub fn changed(&mut self, now: f64) {
        self.unsaved = Some(Changes { first: now, last: now }.with(self.unsaved));
    }

    /// Save what is unsaved as soon as no other save runs: the user asked, or is leaving.
    pub fn save_now(&mut self) {
        self.asked = true;
    }

    /// Whether a save should start at `now`.
    pub fn due(&self, now: f64) -> bool {
        match (self.unsaved, self.saving) {
            (Some(_), None) if self.asked => true,
            (Some(_), None) if self.failures > 0 => now >= self.retry_at,
            (Some(c), None) => now >= c.last + SAVE_AFTER_IDLE_SECS || now >= c.first + SAVE_AT_LEAST_EVERY_SECS,
            _ => false,
        }
    }

    /// A save started at `now`: it covers every change so far.
    pub fn started(&mut self, now: f64) {
        self.saving = Some(self.unsaved.take().unwrap_or(Changes { first: now, last: now }));
        self.asked = false;
    }

    /// The save running ended at `now`; `stored`: its file is in the store. A failed one keeps its
    /// changes unsaved.
    pub fn finished(&mut self, now: f64, stored: bool) {
        let Some(covered) = self.saving.take() else { return };
        if stored {
            self.failures = 0;
            // Nothing is left to hurry: a later change waits as usual.
            self.asked &= self.unsaved.is_some();
        } else {
            self.failures = self.failures.saturating_add(1);
            self.retry_at = now + retry_delay(self.failures);
            self.unsaved = Some(covered.with(self.unsaved));
        }
    }

    /// How long from `now` until a save is due; `None` when nothing waits for the clock (all saved,
    /// or a save is running).
    pub fn wait(&self, now: f64) -> Option<f64> {
        let at = match (self.unsaved, self.saving) {
            (Some(_), None) if self.asked => now,
            (Some(_), None) if self.failures > 0 => self.retry_at,
            (Some(c), None) => (c.last + SAVE_AFTER_IDLE_SECS).min(c.first + SAVE_AT_LEAST_EVERY_SECS),
            _ => return None,
        };
        Some((at - now).max(0.0))
    }

    pub fn state(&self) -> SaveState {
        if self.failures > 0 {
            SaveState::Retrying
        } else if self.saving.is_some() || self.unsaved.is_some() {
            SaveState::Saving
        } else {
            SaveState::Saved
        }
    }
}

/// How long the next try waits after `failures` failed saves in a row.
fn retry_delay(failures: u32) -> f64 {
    let doublings = failures.saturating_sub(1).min(16);
    (FIRST_RETRY_SECS * f64::from(1u32 << doublings)).min(LONGEST_RETRY_SECS)
}

/// What a `.figcraft` file holds of a document, as of one frame, compared by identity: the engine
/// replaces the document (and a branch's) on every change while anything else holds the old one,
/// and this does.
struct Contents {
    doc: Arc<Document>,
    versions: Vec<VersionMark>,
    branches: Vec<BranchMark>,
}

#[derive(PartialEq)]
struct VersionMark {
    id: String,
    name: String,
    description: String,
    auto: bool,
}

struct BranchMark {
    id: String,
    name: String,
    base: Arc<Document>,
    head: Arc<Document>,
    versions: Vec<VersionMark>,
}

impl VersionMark {
    fn of(v: &Version) -> Self {
        Self { id: v.id.clone(), name: v.name.clone(), description: v.description.clone(), auto: v.auto }
    }

    fn is(&self, v: &Version) -> bool {
        self.id == v.id && self.name == v.name && self.description == v.description && self.auto == v.auto
    }
}

fn same_versions(marks: &[VersionMark], versions: &[Version]) -> bool {
    marks.len() == versions.len() && marks.iter().zip(versions).all(|(m, v)| m.is(v))
}

impl BranchMark {
    fn of(b: &Branch) -> Self {
        Self {
            id: b.id.clone(),
            name: b.name.clone(),
            base: b.base.clone(),
            head: b.head.clone(),
            versions: b.versions.iter().map(VersionMark::of).collect(),
        }
    }

    fn is(&self, b: &Branch) -> bool {
        self.id == b.id
            && self.name == b.name
            && Arc::ptr_eq(&self.base, &b.base)
            && Arc::ptr_eq(&self.head, &b.head)
            && same_versions(&self.versions, &b.versions)
    }
}

impl Contents {
    fn of(ds: &DocState) -> Self {
        Self {
            doc: ds.document_itself().clone(),
            versions: ds.versions.iter().map(VersionMark::of).collect(),
            branches: ds.branches.iter().map(BranchMark::of).collect(),
        }
    }

    fn matches(&self, ds: &DocState) -> bool {
        Arc::ptr_eq(&self.doc, ds.document_itself())
            && same_versions(&self.versions, &ds.versions)
            && self.branches.len() == ds.branches.len()
            && self.branches.iter().zip(&ds.branches).all(|(m, b)| m.is(b))
    }
}

/// Why a kept document isn't open yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Opening {
    /// The store was asked for it.
    Reading,
    /// The store couldn't answer; it is asked again.
    Retrying,
    /// The store has a file this version can't open. It is left as it is.
    Unreadable,
}

enum Phase {
    /// Asking the store for the document (`None`: the next try waits until `retry_at`).
    Loading { ticket: Option<Ticket>, failures: u32, retry_at: f64 },
    /// The kept file can't be opened. Nothing is written over it.
    Unreadable,
    /// The document is open in the tab `uid`; `seen` is what it held when last looked at, `saving`
    /// the save running and the snapshot it wrote, `latest` the document as of the last change (as
    /// it was before a gesture or preview on screen now).
    Open { uid: u64, seen: Contents, latest: Box<FileSnapshot>, saving: Option<(Ticket, Box<FileSnapshot>)> },
}

/// One document kept in a store under one key: opened from the store, saved back after each
/// change. Driven once per frame by [`frame`](Self::frame) with the app's monotonic clock.
pub struct DocumentAutosave {
    key: DocKey,
    /// The host's name for the document: the opened document takes it.
    name: String,
    store: Box<dyn DocumentStore>,
    policy: AutosavePolicy,
    phase: Phase,
}

impl DocumentAutosave {
    /// Ask `store` for the document kept under `key`; it opens in a later [`frame`](Self::frame),
    /// named `name`.
    pub fn start(key: DocKey, name: String, mut store: Box<dyn DocumentStore>) -> Self {
        let ticket = store.load(&key);
        Self { key, name, store, policy: AutosavePolicy::default(), phase: Phase::Loading { ticket: Some(ticket), failures: 0, retry_at: 0.0 } }
    }

    /// Where saving stands; `None` until the document is open.
    pub fn state(&self) -> Option<SaveState> {
        matches!(self.phase, Phase::Open { .. }).then(|| self.policy.state())
    }

    /// Why the document isn't open; `None` once it is.
    pub fn opening(&self) -> Option<Opening> {
        match &self.phase {
            Phase::Loading { failures: 0, .. } => Some(Opening::Reading),
            Phase::Loading { .. } => Some(Opening::Retrying),
            Phase::Unreadable => Some(Opening::Unreadable),
            Phase::Open { .. } => None,
        }
    }

    /// Save what is unsaved at the next frame, without waiting for the changes to settle.
    pub fn save_now(&mut self) {
        self.policy.save_now();
    }

    /// The document as of its last change when that isn't in the store yet, for a last save as the
    /// page goes away.
    pub fn unsaved(&self) -> Option<FileSnapshot> {
        match &self.phase {
            Phase::Open { latest, .. } if self.policy.state() != SaveState::Saved => Some(latest.as_ref().clone()),
            _ => None,
        }
    }

    /// The tab the document is open in.
    pub fn uid(&self) -> Option<u64> {
        match self.phase {
            Phase::Open { uid, .. } => Some(uid),
            _ => None,
        }
    }

    /// Every frame: take the store's answers (the document opens once it is read; a save that ended
    /// marks the document saved as of its snapshot), note a change, and start the save that is due.
    /// Returns how long until the next frame is needed for it (`None`: only when the store answers,
    /// which wakes the app itself).
    pub fn frame(&mut self, s: &mut Session, now: f64) -> Option<f64> {
        for (ticket, reply) in self.store.poll() {
            self.answer(s, now, ticket, reply);
        }
        match &mut self.phase {
            Phase::Loading { ticket: Some(_), .. } => None,
            Phase::Loading { ticket, retry_at, .. } if now >= *retry_at => {
                *ticket = Some(self.store.load(&self.key));
                None
            }
            Phase::Loading { retry_at, .. } => Some(*retry_at - now),
            Phase::Unreadable => None,
            Phase::Open { .. } => self.follow(s, now),
        }
    }

    fn answer(&mut self, s: &mut Session, now: f64, ticket: Ticket, reply: Result<StoreReply, StoreError>) {
        match &mut self.phase {
            Phase::Loading { ticket: asked, failures, retry_at } if *asked == Some(ticket) => match reply {
                Ok(StoreReply::Loaded(bytes)) => self.open(s, now, bytes),
                Err(StoreError::Corrupt(why)) => {
                    log::error!("the kept document is damaged ({why}); it is left as it is");
                    self.phase = Phase::Unreadable;
                }
                // What is kept may be there: opening empty and saving would replace it.
                other => {
                    *failures = failures.saturating_add(1);
                    let wait = retry_delay(*failures);
                    log::warn!("couldn't read the kept document ({}); trying again in {wait} s", describe(&other));
                    *asked = None;
                    *retry_at = now + wait;
                }
            },
            Phase::Open { saving, .. } if saving.as_ref().is_some_and(|(t, _)| *t == ticket) => {
                let Some((_, snapshot)) = saving.take() else { return };
                let stored = matches!(reply, Ok(StoreReply::Saved));
                if stored {
                    snapshot.delivered(s);
                } else {
                    log::warn!("couldn't save the document ({}); it stays unsaved and is tried again", describe(&reply));
                }
                self.policy.finished(now, stored);
            }
            _ => log::debug!("document store reply {ticket:?} isn't one this document waits for; ignored"),
        }
    }

    /// Open the kept file `bytes`, or a new document when nothing is kept, under the host's name.
    /// A kept file that can't be opened (damaged, or written by a newer version) stays in the store
    /// untouched: a new document here would be saved over it.
    fn open(&mut self, s: &mut Session, now: f64, bytes: Option<Vec<u8>>) {
        let result = match bytes {
            Some(bytes) => {
                let data = base64::engine::general_purpose::STANDARD.encode(bytes);
                s.execute("file.open", &json!({ "name": format!("{}.figcraft", self.name), "data": data }))
            }
            None => s.execute("file.new", &json!({ "name": self.name })),
        };
        let opened = match result {
            Ok(out) => out.get("index").and_then(Value::as_u64).and_then(|i| usize::try_from(i).ok()),
            Err(e) => {
                log::error!("the kept document couldn't be opened ({e}); it is left as it is");
                None
            }
        };
        let Some(ds) = opened.and_then(|i| s.docs.get_mut(i)) else {
            self.phase = Phase::Unreadable;
            return;
        };
        let renamed = ds.doc.name != self.name;
        if renamed {
            ds.doc_mut().name = self.name.clone();
            ds.revision += 1;
        }
        self.phase = Phase::Open { uid: ds.uid, seen: Contents::of(ds), latest: Box::new(FileSnapshot::of(ds)), saving: None };
        if renamed {
            self.policy.changed(now);
        }
    }

    fn follow(&mut self, s: &Session, now: f64) -> Option<f64> {
        let Phase::Open { uid, seen, latest, saving } = &mut self.phase else { return None };
        // Mid-gesture or showing a preview, the document on screen isn't the one to keep.
        let settled = s.docs.iter().find(|d| d.uid == *uid && d.interaction.is_none() && d.text_preview.is_none() && d.preview.is_none());
        if let Some(ds) = settled
            && !seen.matches(ds)
        {
            *seen = Contents::of(ds);
            **latest = FileSnapshot::of(ds);
            self.policy.changed(now);
        }
        if self.policy.due(now) {
            // A snapshot marks the document saved only if no other save was stored since it was
            // taken, so one taken before the last save ended is taken again.
            if let Some(ds) = settled {
                **latest = FileSnapshot::of(ds);
            }
            self.policy.started(now);
            match latest.encode() {
                Ok(bytes) => *saving = Some((self.store.save(&self.key, &self.name, bytes), latest.clone())),
                Err(e) => {
                    log::warn!("couldn't write the document's file ({e}); it stays unsaved and is tried again");
                    self.policy.finished(now, false);
                }
            }
        }
        self.policy.wait(now)
    }
}

fn describe(reply: &Result<StoreReply, StoreError>) -> String {
    match reply {
        Ok(other) => format!("unexpected answer {other:?}"),
        Err(e) => e.to_string(),
    }
}
