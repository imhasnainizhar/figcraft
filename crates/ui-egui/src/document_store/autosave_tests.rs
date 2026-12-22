use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use figcraft_engine::Session;
use serde_json::json;

use super::{AutosavePolicy, DocKey, DocumentAutosave, DocumentStore, Opening, SaveState, StoreError, StoreReply, Ticket, Tickets};

#[test]
fn a_save_waits_for_a_second_without_changes() {
    let mut p = AutosavePolicy::default();
    p.changed(0.0);
    assert!(!p.due(0.9));
    p.changed(0.5);
    assert!(!p.due(1.4), "a change restarts the wait");
    assert!(p.due(1.5));
    assert_eq!(p.state(), SaveState::Saving);
}

#[test]
fn changes_that_keep_coming_are_saved_within_ten_seconds() {
    let mut p = AutosavePolicy::default();
    let mut now = 0.0;
    while !p.due(now) {
        p.changed(now);
        now += 0.5;
        assert!(now <= 10.0, "no save by {now} s");
    }
}

#[test]
fn one_save_at_a_time_and_changes_made_during_it_are_saved_next() {
    let mut p = AutosavePolicy::default();
    p.changed(0.0);
    p.started(1.0);
    p.changed(1.2);
    assert!(!p.due(20.0), "a second save while the first runs");
    p.finished(20.0, true);
    assert_eq!(p.state(), SaveState::Saving, "the change made during the save is still unsaved");
    assert!(p.due(20.0));
    p.started(20.0);
    p.finished(20.1, true);
    assert_eq!(p.state(), SaveState::Saved);
    assert!(!p.due(100.0));
}

#[test]
fn a_failed_save_keeps_its_changes_and_backs_off_up_to_thirty_seconds() {
    let mut p = AutosavePolicy::default();
    p.changed(0.0);
    let mut now = 1.0;
    for expected in [1.0, 2.0, 4.0, 8.0, 16.0, 30.0, 30.0] {
        assert!(p.due(now));
        p.started(now);
        p.finished(now, false);
        assert_eq!(p.state(), SaveState::Retrying);
        assert_eq!(p.wait(now), Some(expected));
        assert!(!p.due(now + expected - 0.01));
        now += expected;
    }
    // A change during the back-off doesn't hurry the retry.
    p.changed(now - 1.0);
    assert!(p.due(now));
    p.started(now);
    p.finished(now, true);
    assert_eq!(p.state(), SaveState::Saved);
}

#[test]
fn a_save_asked_for_starts_at_once_even_during_a_back_off_and_hurries_only_itself() {
    let mut p = AutosavePolicy::default();
    p.changed(0.0);
    p.save_now();
    assert!(p.due(0.0));
    p.started(0.0);
    p.finished(0.0, false);
    assert!(!p.due(0.5), "a failed save waits again");
    p.save_now();
    assert!(p.due(0.5));
    p.started(0.5);
    p.finished(0.6, true);
    p.changed(1.0);
    assert!(!p.due(1.1), "the next change waits as usual");
}

#[test]
fn asking_to_save_with_nothing_unsaved_does_nothing_until_a_change() {
    let mut p = AutosavePolicy::default();
    p.save_now();
    assert!(!p.due(0.0));
    assert_eq!(p.wait(0.0), None);
    assert_eq!(p.state(), SaveState::Saved);
}

/// A store in memory whose requests are answered only when the test says so, like a real store's
/// on a later frame.
#[derive(Default)]
struct Memory {
    docs: HashMap<String, (String, Vec<u8>)>,
    waiting: Vec<(Ticket, Job)>,
    answered: Vec<(Ticket, Result<StoreReply, StoreError>)>,
    tickets: Tickets,
    fail_saves: bool,
    fail_loads: Option<StoreError>,
}

enum Job {
    Load(String),
    Save(String, String, Vec<u8>),
}

#[derive(Clone, Default)]
struct MemoryStore(Rc<RefCell<Memory>>);

impl MemoryStore {
    /// Answer every request made so far.
    fn settle(&self) {
        let mut m = self.0.borrow_mut();
        for (ticket, job) in std::mem::take(&mut m.waiting) {
            let reply = match job {
                Job::Load(_) if m.fail_loads.is_some() => Err(m.fail_loads.clone().unwrap()),
                Job::Load(key) => Ok(StoreReply::Loaded(m.docs.get(&key).map(|(_, b)| b.clone()))),
                Job::Save(..) if m.fail_saves => Err(StoreError::Io("disk unplugged".into())),
                Job::Save(key, name, bytes) => {
                    m.docs.insert(key, (name, bytes));
                    Ok(StoreReply::Saved)
                }
            };
            m.answered.push((ticket, reply));
        }
    }

    fn saves_waiting(&self) -> usize {
        self.0.borrow().waiting.iter().filter(|(_, j)| matches!(j, Job::Save(..))).count()
    }

    fn pages_kept(&self, key: &str) -> Option<usize> {
        let bytes = self.0.borrow().docs.get(key)?.1.clone();
        Some(figcraft_format::load_bytes(&bytes).ok()?.0.pages.len())
    }
}

impl DocumentStore for MemoryStore {
    fn list(&mut self) -> Ticket {
        self.0.borrow_mut().tickets.issue()
    }
    fn load(&mut self, key: &DocKey) -> Ticket {
        let mut m = self.0.borrow_mut();
        let t = m.tickets.issue();
        m.waiting.push((t, Job::Load(key.as_str().to_string())));
        t
    }
    fn save(&mut self, key: &DocKey, name: &str, bytes: Vec<u8>) -> Ticket {
        let mut m = self.0.borrow_mut();
        let t = m.tickets.issue();
        m.waiting.push((t, Job::Save(key.as_str().to_string(), name.to_string(), bytes)));
        t
    }
    fn delete(&mut self, _: &DocKey) -> Ticket {
        self.0.borrow_mut().tickets.issue()
    }
    fn poll(&mut self) -> Vec<(Ticket, Result<StoreReply, StoreError>)> {
        std::mem::take(&mut self.0.borrow_mut().answered)
    }
}

/// A store keeping, under `key`, a document of three pages named "Old name".
fn store_with_three_pages(key: &str) -> MemoryStore {
    let mut s = Session::new();
    s.execute("page.add", &json!({})).unwrap();
    s.execute("page.add", &json!({})).unwrap();
    s.execute("file.rename", &json!({"name": "Old name"})).unwrap();
    let bytes = figcraft_engine::cmd::file::file_bytes(s.ds().unwrap()).unwrap();
    let store = MemoryStore::default();
    store.0.borrow_mut().docs.insert(key.to_string(), ("Old name".to_string(), bytes));
    store
}

/// `store`'s document for `key` opened in a new session.
fn opened(store: &MemoryStore, key: &str) -> (Session, DocumentAutosave) {
    let mut s = Session::empty();
    let mut autosave = DocumentAutosave::start(DocKey::new(key).unwrap(), "Poster".into(), Box::new(store.clone()));
    autosave.frame(&mut s, 0.0);
    assert!(s.docs.is_empty() && autosave.state().is_none(), "opened before the store answered");
    store.settle();
    autosave.frame(&mut s, 0.0);
    (s, autosave)
}

#[test]
fn the_kept_document_opens_under_the_hosts_name_and_another_key_opens_empty() {
    let store = store_with_three_pages("user-a/d1");
    let (s, _) = opened(&store, "user-a/d1");
    assert_eq!(s.docs.len(), 1);
    assert_eq!(s.docs[0].doc.pages.len(), 3);
    assert_eq!(s.docs[0].doc.name, "Poster");

    let (s, autosave) = opened(&store, "user-b/d1");
    assert_eq!(s.docs.len(), 1);
    assert_eq!(s.docs[0].doc.pages.len(), 1, "another key's document opened");
    assert_eq!(s.docs[0].doc.name, "Poster");
    assert_eq!(autosave.state(), Some(SaveState::Saved));
    assert_eq!(store.pages_kept("user-a/d1"), Some(3));
}

#[test]
fn no_change_is_lost_to_failed_saves_or_to_edits_made_while_saving() {
    let store = MemoryStore::default();
    let (mut s, mut autosave) = opened(&store, "u/d");
    s.execute("page.add", &json!({})).unwrap();
    autosave.frame(&mut s, 0.0);
    autosave.frame(&mut s, 1.0);
    assert_eq!(store.saves_waiting(), 1);

    // It fails; a page added during the back-off rides on the retry.
    store.0.borrow_mut().fail_saves = true;
    store.settle();
    autosave.frame(&mut s, 1.0);
    assert_eq!(autosave.state(), Some(SaveState::Retrying));
    s.execute("page.add", &json!({})).unwrap();
    autosave.frame(&mut s, 1.5);
    assert_eq!(store.saves_waiting(), 0, "retried before the back-off ended");
    autosave.frame(&mut s, 2.0);
    assert_eq!(store.saves_waiting(), 1);

    // It works; a page added while it runs is saved by the next one.
    store.0.borrow_mut().fail_saves = false;
    s.execute("page.add", &json!({})).unwrap();
    autosave.frame(&mut s, 2.5);
    assert_eq!(store.saves_waiting(), 1, "a second save while one runs");
    store.settle();
    autosave.frame(&mut s, 2.5);
    assert_eq!(store.pages_kept("u/d"), Some(3));
    assert_eq!(autosave.state(), Some(SaveState::Saving));
    autosave.frame(&mut s, 3.5);
    store.settle();
    autosave.frame(&mut s, 3.5);
    assert_eq!(store.pages_kept("u/d"), Some(4));
    assert_eq!(autosave.state(), Some(SaveState::Saved));
    assert!(!s.docs[0].is_dirty());
}

#[test]
fn a_store_that_cannot_answer_is_asked_again_instead_of_opening_empty_over_what_it_keeps() {
    let store = store_with_three_pages("u/d");
    store.0.borrow_mut().fail_loads = Some(StoreError::Unavailable("storage is off".into()));
    let (mut s, mut autosave) = opened(&store, "u/d");
    assert!(s.docs.is_empty());
    assert_eq!(autosave.opening(), Some(Opening::Retrying));

    store.0.borrow_mut().fail_loads = None;
    autosave.frame(&mut s, 1.0);
    store.settle();
    autosave.frame(&mut s, 1.0);
    assert_eq!(autosave.opening(), None);
    assert_eq!(s.docs[0].doc.pages.len(), 3);
}

#[test]
fn a_kept_file_that_cannot_be_opened_is_never_written_over() {
    let store = MemoryStore::default();
    store.0.borrow_mut().docs.insert("u/d".into(), ("Poster".into(), b"not a document".to_vec()));
    let (mut s, mut autosave) = opened(&store, "u/d");
    assert_eq!(autosave.opening(), Some(Opening::Unreadable));
    for now in [1.0, 10.0, 60.0] {
        autosave.save_now();
        assert_eq!(autosave.frame(&mut s, now), None);
        store.settle();
    }
    assert_eq!(store.0.borrow().docs["u/d"].1, b"not a document");
}

#[test]
fn a_page_going_away_gets_the_changes_that_are_not_stored_yet() {
    let store = MemoryStore::default();
    let (mut s, mut autosave) = opened(&store, "u/d");
    assert!(autosave.unsaved().is_none());
    s.execute("page.add", &json!({})).unwrap();
    autosave.frame(&mut s, 0.0);
    let bytes = autosave.unsaved().unwrap().encode().unwrap();
    assert_eq!(figcraft_format::load_bytes(&bytes).unwrap().0.pages.len(), 2);

    autosave.save_now();
    autosave.frame(&mut s, 0.1);
    assert!(autosave.unsaved().is_some(), "still on its way to the store");
    store.settle();
    autosave.frame(&mut s, 0.2);
    assert!(autosave.unsaved().is_none());
}

#[test]
fn a_save_due_during_a_gesture_keeps_the_document_from_before_it() {
    let store = MemoryStore::default();
    let (mut s, mut autosave) = opened(&store, "u/d");
    s.execute("page.add", &json!({})).unwrap();
    autosave.frame(&mut s, 0.0);
    s.docs[0].text_preview = Some(s.docs[0].doc.clone());
    s.docs[0].doc_mut().pages.pop();
    autosave.frame(&mut s, 1.0);
    store.settle();
    autosave.frame(&mut s, 1.0);
    assert_eq!(store.pages_kept("u/d"), Some(2));
}
