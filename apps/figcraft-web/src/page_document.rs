//! The page's own document: `data-document-key` on the canvas names one kept in the browser
//! ([`figcraft_ui_egui::document_store`]), which the page opens in place of the home screen and
//! saves as it changes; `data-document-name` is its name.

use figcraft_ui_egui::document_store::{DocKey, document_name};

/// Which document the canvas's attributes say the page is for.
#[derive(Debug, PartialEq, Eq)]
pub enum Named {
    /// No key: the page is the app itself.
    Nothing,
    Document {
        key: DocKey,
        name: String,
    },
    /// A key no document can be kept under. The page opens nothing: work done in it would be lost.
    Unusable,
}

pub fn named(key: Option<&str>, name: Option<&str>) -> Named {
    match key.map(DocKey::new) {
        None => Named::Nothing,
        Some(None) => Named::Unusable,
        Some(Some(key)) => Named::Document { key, name: document_name(name) },
    }
}

#[cfg(target_arch = "wasm32")]
pub use page::{PageDocument, save_on_panic};

#[cfg(target_arch = "wasm32")]
mod page {
    use std::cell::RefCell;
    use std::rc::Rc;

    use figcraft_engine::Session;
    use figcraft_engine::cmd::file::FileSnapshot;
    use figcraft_ui_egui::document_store::{DocKey, DocumentAutosave, Opening, SaveState, opening_message, save_state_badge};
    use wasm_bindgen::JsCast as _;
    use wasm_bindgen::closure::Closure;

    use crate::document_store::IndexedDbStore;

    /// The page's document, kept in the browser. Clones are the same document.
    #[derive(Clone)]
    pub struct PageDocument(Rc<RefCell<Kept>>);

    struct Kept {
        autosave: DocumentAutosave,
        store: IndexedDbStore,
        key: DocKey,
        name: String,
        /// What the store doesn't have as of the last frame, for the page's last moments.
        unsaved: Option<FileSnapshot>,
        /// Where the page goes once everything is saved.
        leaving: Option<String>,
        shown: Option<Opening>,
    }

    thread_local! {
        /// For the panic hook, which gets nothing passed.
        static DOCUMENT: RefCell<Option<PageDocument>> = const { RefCell::new(None) };
    }

    impl PageDocument {
        pub fn open(key: DocKey, name: String, ctx: &egui::Context) -> Self {
            let store = IndexedDbStore::new(ctx.clone());
            let autosave = DocumentAutosave::start(key.clone(), name.clone(), Box::new(store.clone()));
            let document = Self(Rc::new(RefCell::new(Kept { autosave, store, key, name, unsaved: None, leaving: None, shown: None })));
            document.save_before_leaving();
            DOCUMENT.with(|d| d.replace(Some(document.clone())));
            document
        }

        /// Every frame, hidden or not: open or save the document as it comes due.
        pub fn frame(&self, s: &mut Session, ctx: &egui::Context) {
            let mut kept = self.0.borrow_mut();
            let wait = kept.autosave.frame(s, now_secs());
            if let Some(wait) = wait {
                ctx.request_repaint_after(std::time::Duration::from_secs_f64(wait));
            }
            kept.unsaved = kept.autosave.unsaved();
            let opening = kept.autosave.opening();
            if kept.shown != opening {
                kept.shown = opening;
                crate::web::show_loading(opening.map(opening_message));
            }
            if kept.autosave.state() == Some(SaveState::Saved)
                && let Some(url) = kept.leaving.take()
            {
                drop(kept);
                go(&url);
            }
        }

        /// The document is on screen (not while it is read, or can't be).
        pub fn is_open(&self) -> bool {
            self.0.borrow().autosave.opening().is_none()
        }

        pub fn show_state(&self, ctx: &egui::Context, mirrored: bool) {
            let state = self.0.borrow().autosave.state();
            if let Some(state) = state {
                save_state_badge(ctx, state, mirrored);
            }
        }

        /// The file name a Save of the tab `uid` goes under, when it is the page's document.
        pub fn file_name(&self, uid: u64) -> Option<String> {
            let kept = self.0.borrow();
            (kept.autosave.uid() == Some(uid)).then(|| format!("{}.figcraft", kept.name))
        }

        /// Save at the next frame what isn't saved. True when there is nothing to save.
        pub fn save_now(&self, ctx: &egui::Context) -> bool {
            let mut kept = self.0.borrow_mut();
            kept.autosave.save_now();
            ctx.request_repaint();
            kept.autosave.state() == Some(SaveState::Saved)
        }

        /// Go to `url` once everything is saved. At once when saving fails or this was asked
        /// before: the browser then asks whether to leave.
        pub fn leave_for(&self, url: &str, ctx: &egui::Context) {
            let mut kept = self.0.borrow_mut();
            let waits = kept.leaving.is_none() && matches!(kept.autosave.state(), Some(SaveState::Saving | SaveState::Saved));
            if waits {
                kept.leaving = Some(url.to_string());
                kept.autosave.save_now();
                ctx.request_repaint();
            } else {
                drop(kept);
                go(url);
            }
        }

        /// Hand the browser what isn't saved, now. False when some of it couldn't be.
        fn save_at_once(&self) -> bool {
            // The page's last moments can come in the middle of a frame that stopped.
            let Ok(mut kept) = self.0.try_borrow_mut() else { return false };
            let Some(unsaved) = kept.unsaved.take() else { return true };
            match unsaved.encode() {
                Ok(bytes) => kept.store.save_at_once(&kept.key, &kept.name, &bytes),
                Err(e) => {
                    log::error!("couldn't write the document's file as the page closed: {e}");
                    false
                }
            }
        }

        /// Save as the page is hidden or closed: a hidden page may never run again. Closing with
        /// changes unsaved asks first.
        fn save_before_leaving(&self) {
            let Some(window) = web_sys::window() else { return };
            let document = self.clone();
            let listener = Closure::<dyn FnMut(web_sys::Event)>::new(move |e: web_sys::Event| {
                let hidden = web_sys::window().and_then(|w| w.document()).is_some_and(|d| d.hidden());
                if e.type_() == "visibilitychange" && !hidden {
                    return;
                }
                let unsaved = document.0.try_borrow().map_or(true, |k| k.unsaved.is_some());
                document.save_at_once();
                if unsaved && let Some(e) = e.dyn_ref::<web_sys::BeforeUnloadEvent>() {
                    e.prevent_default();
                    e.set_return_value("unsaved");
                }
            });
            let listener = listener.into_js_value();
            let listen = |target: &web_sys::EventTarget, kind: &str| {
                if let Err(e) = target.add_event_listener_with_callback(kind, listener.unchecked_ref()) {
                    log::error!("couldn't listen for {kind}: {e:?}");
                }
            };
            listen(&window, "beforeunload");
            listen(&window, "pagehide");
            if let Some(page) = window.document() {
                listen(&page, "visibilitychange");
            }
        }
    }

    /// The page stopped on an internal error: hand the browser what isn't saved. `None`: the page
    /// has no document of its own.
    pub fn save_on_panic() -> Option<bool> {
        DOCUMENT.with(|d| d.try_borrow().ok().and_then(|d| d.clone())).map(|d| d.save_at_once())
    }

    fn go(url: &str) {
        if let Some(Err(e)) = web_sys::window().map(|w| w.location().set_href(url)) {
            log::error!("couldn't go to {url}: {e:?}");
        }
    }

    /// Monotonic, unlike the date.
    fn now_secs() -> f64 {
        web_sys::window().and_then(|w| w.performance()).map_or(0.0, |p| p.now() / 1000.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_without_a_key_is_the_app_itself() {
        assert_eq!(named(None, None), Named::Nothing);
        assert_eq!(named(None, Some("Poster")), Named::Nothing);
    }

    #[test]
    fn a_key_names_the_document_and_a_missing_name_has_a_stand_in() {
        let document = |name: &str| Named::Document { key: DocKey::new("user/design").unwrap(), name: name.into() };
        assert_eq!(named(Some("user/design"), Some(" Poster ")), document("Poster"));
        assert_eq!(named(Some("user/design"), None), document("Untitled"));
    }

    #[test]
    fn a_key_nothing_can_be_kept_under_is_not_the_app_itself() {
        assert_eq!(named(Some(""), Some("Poster")), Named::Unusable);
        assert_eq!(named(Some("a\nb"), None), Named::Unusable);
    }
}
