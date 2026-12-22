//! The browser's [`DocumentStore`]: an IndexedDB database of this page's site. Each document is one
//! record under its key, `{ name, updatedMs, bytes }` (`bytes`: an `ArrayBuffer` of the `.figcraft`
//! file), so a page of the same site can delete a document it no longer lists.

use std::cell::RefCell;
use std::rc::Rc;

use figcraft_ui_egui::document_store::{DocKey, DocumentStore, StoreError, StoreReply, StoredDoc, Ticket, Tickets};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast as _, JsValue};
use wasm_bindgen_futures::JsFuture;

const DATABASE: &str = "figcraft-documents";
const VERSION: u32 = 1;
const DOCUMENTS: &str = "documents";
const NAME: &str = "name";
const UPDATED_MS: &str = "updatedMs";
const BYTES: &str = "bytes";

type Answer = Result<StoreReply, StoreError>;

/// Cheap to clone: every clone is the same store.
#[derive(Clone)]
pub struct IndexedDbStore(Rc<Shared>);

struct Shared {
    ctx: egui::Context,
    /// The open database (`None` until first used, and after the browser closed it).
    db: RefCell<Option<web_sys::IdbDatabase>>,
    tickets: RefCell<Tickets>,
    answers: RefCell<Vec<(Ticket, Answer)>>,
}

impl IndexedDbStore {
    /// A store that wakes `ctx` for a frame with each answer.
    pub fn new(ctx: egui::Context) -> Self {
        Self(Rc::new(Shared { ctx, db: RefCell::default(), tickets: RefCell::default(), answers: RefCell::default() }))
    }

    fn ask(&self, work: impl AsyncFnOnce(web_sys::IdbDatabase) -> Answer + 'static) -> Ticket {
        let ticket = self.0.tickets.borrow_mut().issue();
        let shared = self.0.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let answer = match shared.database().await {
                Ok(db) => work(db).await,
                Err(e) => Err(e),
            };
            shared.answers.borrow_mut().push((ticket, answer));
            shared.ctx.request_repaint();
        });
        ticket
    }

    /// Hand `bytes` to the browser before returning, for a page about to go away: nothing here
    /// runs after it. False when the database isn't open.
    pub fn save_at_once(&self, key: &DocKey, name: &str, bytes: &[u8]) -> bool {
        let db = self.0.db.borrow().clone();
        db.is_some_and(|db| put(&db, key, name, bytes).inspect_err(|e| log::error!("couldn't save the document as the page closed: {e:?}")).is_ok())
    }
}

impl DocumentStore for IndexedDbStore {
    fn list(&mut self) -> Ticket {
        self.ask(list)
    }

    fn load(&mut self, key: &DocKey) -> Ticket {
        let key = key.clone();
        self.ask(async move |db| load(&db, &key).await)
    }

    fn save(&mut self, key: &DocKey, name: &str, bytes: Vec<u8>) -> Ticket {
        let (key, name) = (key.clone(), name.to_string());
        self.ask(async move |db| {
            let stored = committed(&put(&db, &key, &name, &bytes).map_err(failed)?);
            // The browser has its own copy now.
            drop(bytes);
            stored.await.map(|()| StoreReply::Saved)
        })
    }

    fn delete(&mut self, key: &DocKey) -> Ticket {
        let key = key.clone();
        self.ask(async move |db| {
            let transaction = documents(&db, web_sys::IdbTransactionMode::Readwrite).map_err(failed)?;
            transaction.object_store(DOCUMENTS).and_then(|s| s.delete(&key.as_str().into())).map_err(failed)?;
            committed(&transaction).await.map(|()| StoreReply::Deleted)
        })
    }

    fn poll(&mut self) -> Vec<(Ticket, Answer)> {
        self.0.answers.take()
    }
}

impl Shared {
    /// The database, opened (and made) when it isn't open.
    async fn database(self: &Rc<Self>) -> Result<web_sys::IdbDatabase, StoreError> {
        if let Some(db) = self.db.borrow().clone() {
            return Ok(db);
        }
        let unavailable = |e: JsValue| StoreError::Unavailable(describe(&e));
        let factory =
            web_sys::window().and_then(|w| w.indexed_db().ok().flatten()).ok_or_else(|| StoreError::Unavailable("the browser offers none".into()))?;
        let request = factory.open_with_u32(DATABASE, VERSION).map_err(unavailable)?;
        let made = request.clone();
        let make = Closure::<dyn FnMut()>::new(move || {
            // A failure here fails the open, with its reason.
            let db = made.result().ok().and_then(|db| db.dyn_into::<web_sys::IdbDatabase>().ok());
            if let Some(Err(e)) = db.map(|db| db.create_object_store(DOCUMENTS)) {
                log::error!("couldn't make the document database: {e:?}");
            }
        });
        request.set_onupgradeneeded(Some(make.as_ref().unchecked_ref()));
        let db: web_sys::IdbDatabase = done(&request).await.map_err(unavailable)?.dyn_into().map_err(unavailable)?;
        request.set_onupgradeneeded(None);
        self.keep(&db);
        Ok(db)
    }

    /// Keep `db` open until the browser closes it or another page wants to change or delete the
    /// database; the next request opens it again.
    fn keep(self: &Rc<Self>, db: &web_sys::IdbDatabase) {
        let shared = Rc::downgrade(self);
        let gone = Closure::<dyn FnMut(web_sys::Event)>::new(move |e: web_sys::Event| {
            if let Some(db) = e.target().and_then(|t| t.dyn_into::<web_sys::IdbDatabase>().ok()) {
                db.close();
            }
            if let Some(shared) = shared.upgrade() {
                shared.db.replace(None);
            }
        });
        let gone = gone.into_js_value();
        db.set_onversionchange(Some(gone.unchecked_ref()));
        db.set_onclose(Some(gone.unchecked_ref()));
        self.db.replace(Some(db.clone()));
    }
}

fn documents(db: &web_sys::IdbDatabase, mode: web_sys::IdbTransactionMode) -> Result<web_sys::IdbTransaction, JsValue> {
    db.transaction_with_str_and_mode(DOCUMENTS, mode)
}

/// Replace `key`'s record, as one change; the transaction that does it.
fn put(db: &web_sys::IdbDatabase, key: &DocKey, name: &str, bytes: &[u8]) -> Result<web_sys::IdbTransaction, JsValue> {
    let record = js_sys::Object::new();
    js_sys::Reflect::set(&record, &NAME.into(), &name.into())?;
    js_sys::Reflect::set(&record, &UPDATED_MS.into(), &js_sys::Date::now().into())?;
    js_sys::Reflect::set(&record, &BYTES.into(), &js_sys::Uint8Array::from(bytes).buffer())?;
    let transaction = documents(db, web_sys::IdbTransactionMode::Readwrite)?;
    transaction.object_store(DOCUMENTS)?.put_with_key(&record, &key.as_str().into())?;
    // Committed here, not when this task ends: a page that is closing has no later. Called by name:
    // web-sys marks its own binding deprecated and offers no other.
    js_sys::Reflect::get(&transaction, &"commit".into())?.dyn_into::<js_sys::Function>()?.call0(&transaction)?;
    Ok(transaction)
}

async fn load(db: &web_sys::IdbDatabase, key: &DocKey) -> Answer {
    let request = documents(db, web_sys::IdbTransactionMode::Readonly)
        .and_then(|t| t.object_store(DOCUMENTS))
        .and_then(|s| s.get(&key.as_str().into()))
        .map_err(failed)?;
    let record = done(&request).await.map_err(failed)?;
    if record.is_undefined() {
        return Ok(StoreReply::Loaded(None));
    }
    Ok(StoreReply::Loaded(Some(js_sys::Uint8Array::new(file(&record)?.as_ref()).to_vec())))
}

async fn list(db: web_sys::IdbDatabase) -> Answer {
    let store = documents(&db, web_sys::IdbTransactionMode::Readonly).and_then(|t| t.object_store(DOCUMENTS)).map_err(failed)?;
    let (keys, records) = (store.get_all_keys().map_err(failed)?, store.get_all().map_err(failed)?);
    // Both listened to before either is waited for: an answer nobody listens to yet is missed.
    let (keys, records) = (done(&keys), done(&records));
    let (keys, records) = (js_sys::Array::from(&keys.await.map_err(failed)?), js_sys::Array::from(&records.await.map_err(failed)?));
    let mut listed = Vec::new();
    for (key, record) in keys.iter().zip(records.iter()) {
        let key = key.as_string().and_then(|k| DocKey::new(&k)).ok_or_else(|| StoreError::Corrupt("its key isn't text".into()))?;
        listed.push(StoredDoc {
            key,
            name: field(&record, NAME)?.as_string().unwrap_or_default(),
            updated_ms: field(&record, UPDATED_MS)?.as_f64().unwrap_or(0.0).max(0.0) as u64,
            len: u64::from(file(&record)?.byte_length()),
        });
    }
    Ok(StoreReply::Listed(listed))
}

fn field(record: &JsValue, name: &str) -> Result<JsValue, StoreError> {
    js_sys::Reflect::get(record, &name.into()).map_err(|_| StoreError::Corrupt("it isn't a record".into()))
}

fn file(record: &JsValue) -> Result<js_sys::ArrayBuffer, StoreError> {
    field(record, BYTES)?.dyn_into().map_err(|_| StoreError::Corrupt("it has no file".into()))
}

/// `request`'s result once it succeeds, its error if it fails. Listens at once, not when awaited.
fn done(request: &web_sys::IdbRequest) -> impl Future<Output = Result<JsValue, JsValue>> + use<> {
    let answered = JsFuture::from(js_sys::Promise::new(&mut |resolve, reject| {
        request.set_onsuccess(Some(&resolve));
        request.set_onerror(Some(&reject));
    }));
    let request = request.clone();
    async move {
        let failed = answered.await.is_err();
        request.set_onsuccess(None);
        request.set_onerror(None);
        if failed { Err(request.error().ok().flatten().map_or(JsValue::NULL, JsValue::from)) } else { request.result() }
    }
}

/// Once `transaction` is in the database; its error if it was rolled back. Listens at once.
fn committed(transaction: &web_sys::IdbTransaction) -> impl Future<Output = Result<(), StoreError>> + use<> {
    let ended = JsFuture::from(js_sys::Promise::new(&mut |resolve, reject| {
        transaction.set_oncomplete(Some(&resolve));
        transaction.set_onabort(Some(&reject));
    }));
    let transaction = transaction.clone();
    async move {
        let rolled_back = ended.await.is_err();
        transaction.set_oncomplete(None);
        transaction.set_onabort(None);
        if rolled_back { Err(failed(transaction.error().map_or(JsValue::NULL, JsValue::from))) } else { Ok(()) }
    }
}

fn failed(e: JsValue) -> StoreError {
    let named = |name: &str| e.dyn_ref::<web_sys::DomException>().is_some_and(|e| e.name() == name);
    if named("QuotaExceededError") { StoreError::QuotaExceeded } else { StoreError::Io(describe(&e)) }
}

fn describe(e: &JsValue) -> String {
    e.dyn_ref::<web_sys::DomException>().map_or_else(|| format!("{e:?}"), |e| format!("{}: {}", e.name(), e.message()))
}
