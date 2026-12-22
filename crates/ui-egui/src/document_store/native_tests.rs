use std::path::PathBuf;
use std::time::{Duration, Instant};

use super::{DocKey, DocumentStore, RedbStore, StoreError, StoreReply, StoredDoc, Ticket};

/// A folder of its own for one test, gone when the test ends.
struct Folder(PathBuf);

impl Folder {
    fn new(test: &str) -> Self {
        let path = std::env::temp_dir().join(format!("figcraft-documents-{}-{test}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        Self(path)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn key(k: &str) -> DocKey {
    DocKey::new(k).unwrap()
}

/// The reply to `ticket`, waiting for the store's thread.
fn reply(store: &mut RedbStore, ticket: Ticket) -> Result<StoreReply, StoreError> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some((_, r)) = store.poll().into_iter().find(|(t, _)| *t == ticket) {
            return r;
        }
        assert!(Instant::now() < deadline, "the store never answered");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn load(store: &mut RedbStore, k: &str) -> Option<Vec<u8>> {
    let t = store.load(&key(k));
    match reply(store, t) {
        Ok(StoreReply::Loaded(bytes)) => bytes,
        other => panic!("load {k}: {other:?}"),
    }
}

fn save(store: &mut RedbStore, k: &str, name: &str, bytes: &[u8]) {
    let t = store.save(&key(k), name, bytes.to_vec());
    assert_eq!(reply(store, t), Ok(StoreReply::Saved));
}

fn list(store: &mut RedbStore) -> Vec<StoredDoc> {
    let t = store.list();
    match reply(store, t) {
        Ok(StoreReply::Listed(docs)) => docs,
        other => panic!("list: {other:?}"),
    }
}

#[test]
fn a_new_store_keeps_nothing_rather_than_failing() {
    let folder = Folder::new("new");
    let mut store = RedbStore::open(&folder.0, || {}).unwrap();
    assert_eq!(load(&mut store, "u1/d1"), None);
    assert!(list(&mut store).is_empty());
}

#[test]
fn saved_documents_load_list_and_delete() {
    let folder = Folder::new("roundtrip");
    let mut store = RedbStore::open(&folder.0, || {}).unwrap();
    save(&mut store, "u1/d1", "Poster", b"poster file");
    assert_eq!(load(&mut store, "u1/d1").as_deref(), Some(&b"poster file"[..]));
    let listed = list(&mut store);
    assert_eq!(listed.len(), 1);
    assert_eq!((listed[0].key.as_str(), listed[0].name.as_str(), listed[0].len), ("u1/d1", "Poster", 11));
    assert!(listed[0].updated_ms > 0);
    let t = store.delete(&key("u1/d1"));
    assert_eq!(reply(&mut store, t), Ok(StoreReply::Deleted));
    assert_eq!(load(&mut store, "u1/d1"), None);
    assert!(list(&mut store).is_empty());
}

#[test]
fn a_save_replaces_the_whole_entry_and_outlives_the_store() {
    let folder = Folder::new("replace");
    {
        let mut store = RedbStore::open(&folder.0, || {}).unwrap();
        save(&mut store, "u1/d1", "First", &[1; 4096]);
        save(&mut store, "u1/d1", "Second", b"short");
    }
    let mut store = RedbStore::open(&folder.0, || {}).unwrap();
    assert_eq!(load(&mut store, "u1/d1").as_deref(), Some(&b"short"[..]));
    let listed = list(&mut store);
    assert_eq!(listed.len(), 1);
    assert_eq!((listed[0].name.as_str(), listed[0].len), ("Second", 5));
}

#[test]
fn keys_never_see_each_others_documents() {
    let folder = Folder::new("isolation");
    let mut store = RedbStore::open(&folder.0, || {}).unwrap();
    save(&mut store, "user-a/d1", "A", b"a's file");
    save(&mut store, "user-b/d1", "B", b"b's file");
    assert_eq!(load(&mut store, "user-a/d1").as_deref(), Some(&b"a's file"[..]));
    assert_eq!(load(&mut store, "user-b/d1").as_deref(), Some(&b"b's file"[..]));
    assert_eq!(load(&mut store, "user-a/d"), None);
    let t = store.delete(&key("user-a/d1"));
    assert_eq!(reply(&mut store, t), Ok(StoreReply::Deleted));
    assert_eq!(load(&mut store, "user-b/d1").as_deref(), Some(&b"b's file"[..]));
}
