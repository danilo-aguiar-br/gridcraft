//! Host modes: a page that runs GridCraft (as an iframe, or in its own document) opens workbooks
//! in it and stores what it saves instead of the browser downloading. The messages and the two
//! transports are `craft-web-host`'s (storytold/craft-libs), the same contract as the other Craft
//! apps' bridges, with the `gridcraft:` prefix. This module is GridCraft's part of it.
//!
//! - `?host=parent` (an `<iframe>`, such as a Nextcloud app) talks to the same-origin parent over
//!   `postMessage`; `data-host="page"` on the canvas (the page's own document, no iframe) uses
//!   DOM `CustomEvent`s on the canvas instead. `?host=parent` wins when both are present. With no
//!   parent, or a parent on another origin, there is no bridge: the normal app with downloads.
//! - `gridcraft:ready` once the app is listening; send a file now. GridCraft reads bytes, so it
//!   says `file: false` and a host sends `bytes`.
//! - `gridcraft:open` (from the host): `{ name, bytes }`. It opens like a workbook picked with
//!   File › Open or dropped on the window; a file over [`MAX_OPEN_BYTES`] is refused before it is
//!   copied.
//! - `gridcraft:save` (to the host): `{ name, saveAs, bytes, export }` for every file GridCraft
//!   would otherwise download. With `export: false`, the host stores the XLSX workbook; with
//!   `export: true`, it stores a separate file (such as a PDF) without replacing the workbook.
//!   `saveAs` remains `false`; it does not distinguish Save from Save As here.
//! - `gridcraft:save-request` (from a page host, no payload): save the workbook the host opened
//!   now, as XLSX, and answer with `gridcraft:save`. It answers `gridcraft:failed` instead when
//!   that workbook is closed, or when XLSX would lose something (nothing is written then). A page
//!   that is about to close asks for the unsaved edits this way.
//! - `gridcraft:theme` (from a page host): `{ theme: "dark" | "light" }` switches the theme now;
//!   `data-theme` on the canvas sets it at start.
//! - A page host edits one file: the app keeps a single workbook (New, Open and Close are refused,
//!   dropped files are ignored), and a workbook the host sends replaces the one shown.
//! - `gridcraft:dirty` whenever unsaved changes appear or go away, `gridcraft:failed` when the
//!   app couldn't start.
//!
//! In both host modes the page starts with an empty workbook instead of a sample, saves and PDF
//! exports are handed to the page rather than downloaded, and `?author=` names the user for new
//! notes and comments.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use craft_web_host::web::{FileData, Host, Message};
use craft_web_host::{Mode, Outgoing, file_name, message_type};
use gridcraft_engine::cmd::file::xlsx_save_losses;
use gridcraft_ui_egui::{Inbox, Services, SheetApp};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast as _, JsValue};

use crate::host_save::{SaveMessage, sync_saved};
use crate::hostmode::open_name;

/// The app id in the host messages (`gridcraft:ready`).
const APP: &str = "gridcraft";

/// The app can be unmounted while its canvas is still in the page.
struct PageListeners {
    canvas: web_sys::HtmlCanvasElement,
    save: Closure<dyn Fn()>,
    theme: Closure<dyn Fn(web_sys::CustomEvent)>,
}

impl Drop for PageListeners {
    fn drop(&mut self) {
        for (kind, callback) in [(SAVE_REQUEST, self.save.as_ref()), (THEME, self.theme.as_ref())] {
            let _ = self.canvas.remove_event_listener_with_callback(&message_type(APP, kind), callback.unchecked_ref());
        }
    }
}

/// The page host's request to save now (`gridcraft:save-request`).
const SAVE_REQUEST: &str = "save-request";

/// The page host's theme switch (`gridcraft:theme`).
const THEME: &str = "theme";

/// The largest workbook taken from the host page, refused before it is copied.
const MAX_OPEN_BYTES: u64 = 512 << 20;

/// The longest user name taken from `?author=`.
const MAX_AUTHOR_CHARS: usize = 200;

#[derive(Clone)]
pub struct Bridge {
    host: Rc<Host>,
    save_target: Rc<SaveTarget>,
    /// Names of the files handed to the host since the last frame.
    saved: Rc<RefCell<Vec<String>>>,
    /// Set by `gridcraft:save-request`; the next frame saves the workbook.
    save_requested: Rc<Cell<bool>>,
    /// Set when the host's file went onto the inbox, until a workbook appears for it: in the next
    /// frame, or later when it waited for its password.
    opening: Rc<Cell<bool>>,
    /// The workbook the host opened (`DocState::uid`), the one a save request saves.
    host_doc: Rc<Cell<Option<u64>>>,
    /// Workbook saves (not exports) a page host gets only when they are of the host's workbook,
    /// checked at the end of the frame they were made in.
    held_saves: Rc<RefCell<Vec<(String, Vec<u8>)>>>,
    /// The workbooks open after the last frame, to tell the host's new one apart.
    known_docs: Rc<RefCell<Vec<u64>>>,
    /// A theme the host asked for (`true`: dark), applied on the next frame.
    theme: Rc<Cell<Option<bool>>>,
    _page_listeners: Option<Rc<PageListeners>>,
}

impl Bridge {
    /// The bridge for this page, or `None` when GridCraft isn't hosted: no `?host=parent` and no
    /// `data-host="page"` on the canvas, an unframed `?host=parent` page (it stays the normal app
    /// with downloads), or a parent on another origin.
    pub fn detect(canvas: &web_sys::HtmlCanvasElement) -> Option<Self> {
        let host = Host::connect(APP, canvas)?;
        let save_target = match host.mode() {
            Mode::Parent => {
                // Host::connect already admitted only a same-origin parent. Keep that origin
                // as the postMessage target so later navigation can't receive workbook bytes.
                let window = web_sys::window()?;
                let parent = window.parent().ok().flatten()?;
                let origin = window.location().origin().ok()?;
                SaveTarget::Parent { parent, origin }
            }
            Mode::Page => SaveTarget::Page(canvas.clone()),
        };
        Some(Self {
            host: Rc::new(host),
            save_target: Rc::new(save_target),
            saved: Rc::default(),
            save_requested: Rc::default(),
            opening: Rc::default(),
            host_doc: Rc::default(),
            known_docs: Rc::default(),
            theme: Rc::default(),
            _page_listeners: None,
            held_saves: Rc::default(),
        })
    }

    /// Whether a page runs GridCraft in its own document (`data-host="page"`).
    pub fn is_page(&self) -> bool {
        matches!(*self.save_target, SaveTarget::Page(_))
    }

    /// `true` for `dark`, `false` for `light`, `None` for anything else.
    pub fn parse_theme(value: &str) -> Option<bool> {
        match value {
            "dark" => Some(true),
            "light" => Some(false),
            _ => None,
        }
    }

    /// The host's theme replaces the system one.
    pub fn set_theme(app: &mut SheetApp, dark: bool) {
        app.ui.dark = dark;
        app.ui.system_theme = false;
    }

    /// Send saved and exported files to the host instead of downloading them, and hear files
    /// from it.
    pub fn connect(&mut self, services: &mut Services, inbox: Inbox, ctx: egui::Context) {
        self.listen(inbox, ctx);
        if self.is_page() {
            // Only the host opens files: no file picker.
            services.open_async = None;
        }
        let bridge = self.clone();
        services.download = Some(Box::new(move |name: &str, bytes: &[u8]| {
            // A page host stores a workbook save over the file it opened, so only that
            // workbook's saves may reach it (`sync` checks); exports go straight through.
            if bridge.is_page() && !SaveMessage::new(name, bytes).export {
                bridge.held_saves.borrow_mut().push((name.to_string(), bytes.to_vec()));
            } else if let Err(e) = bridge.post_save(name, bytes) {
                log::error!("couldn't hand {name} to the page: {e}");
            }
        }));
    }

    /// `?author=`: the host's name for the user signs new notes and comments.
    pub fn set_author(app: &mut SheetApp, author: &str) {
        let author: String = author.trim().chars().take(MAX_AUTHOR_CHARS).collect();
        if !author.is_empty() {
            app.session.prefs.user_name = author;
        }
    }

    pub fn post_ready(&self) {
        let _ = self.host.post_ready(env!("CARGO_PKG_VERSION"), false);
    }

    pub fn post_failed(&self, error: &str) {
        let _ = self.host.post_failed(error, None);
    }

    /// After each frame: a workbook handed to the host this frame counts as saved under the
    /// name it was saved as, and the host hears when unsaved changes appear or go away (the
    /// crate does not repeat a state it already reported).
    pub fn sync(&self, app: &mut SheetApp, ctx: &egui::Context) {
        if let Some(dark) = self.theme.take() {
            Self::set_theme(app, dark);
            ctx.request_repaint();
        }
        // Every successful open adds a workbook from the file and makes it active: the host's file
        // in the frame after it arrived, or later once its password was given. A failed open adds
        // none and keeps the previous host workbook; the host's next file is waited for. The blank
        // workbook the app makes while none is open is not the host's (it is not from a file).
        if self.opening.get()
            && let Some(uid) = app
                .session
                .active()
                .filter(|d| d.trust == gridcraft_engine::Trust::FromFile && !self.known_docs.borrow().contains(&d.uid))
                .map(|d| d.uid)
        {
            self.opening.set(false);
            self.host_doc.set(Some(uid));
            // One workbook: the host's replaces the one shown before.
            while app.single_document
                && let Some(i) = app.session.documents().iter().position(|d| d.uid != uid)
            {
                app.session.close_document(i);
            }
        }
        *self.known_docs.borrow_mut() = app.session.documents().iter().map(|d| d.uid).collect();
        if self.save_requested.take()
            && let Err(e) = self.save_host_doc(app)
        {
            log::error!("host save request failed: {e}");
            self.post_failed(&e);
        }
        // A blank workbook the app made while the host's file wasn't open (a cancelled password,
        // a refused file) must never be stored over that file.
        let host_active = self.host_doc.get().is_some() && app.session.active().map(|d| d.uid) == self.host_doc.get();
        for (name, bytes) in std::mem::take(&mut *self.held_saves.borrow_mut()) {
            let result = if host_active {
                self.post_save(&name, &bytes)
            } else {
                Err("This workbook is not the file the host opened, so it was not saved.".into())
            };
            if let Err(e) = result {
                log::error!("couldn't hand {name} to the page: {e}");
                self.post_failed(&e);
            }
        }
        let saved = std::mem::take(&mut *self.saved.borrow_mut());
        sync_saved(&saved, app);
        self.host.post_dirty(app.session.documents().iter().any(|d| d.is_dirty()));
    }

    fn post_save(&self, path: &str, bytes: &[u8]) -> Result<(), String> {
        let name = self.hand_over(path, bytes)?;
        self.saved.borrow_mut().push(name);
        Ok(())
    }

    /// Posts a file to the host and returns the name it went under.
    fn hand_over(&self, path: &str, bytes: &[u8]) -> Result<String, String> {
        let name = file_name(Some(path), "document");
        self.save_target.post(SaveMessage::new(&name, bytes)).map_err(|e| e.as_string().unwrap_or_else(|| format!("{e:?}")))?;
        Ok(name)
    }

    /// The host asked for a save: the workbook it opened is brought in front, checked for what
    /// XLSX would lose, encoded as File › Save does in the browser and handed over. The workbook
    /// that was in front comes back afterwards.
    fn save_host_doc(&self, app: &mut SheetApp) -> Result<(), String> {
        let uid = self.host_doc.get().ok_or("no workbook from the host is open")?;
        let index = app.session.document_index(uid).ok_or("the workbook the host opened has been closed")?;
        let previous = app.session.active().map(|d| d.uid);
        app.session.set_active(index);
        let result = self.save_active(app);
        if let Some(index) = previous.filter(|p| *p != uid).and_then(|p| app.session.document_index(p)) {
            app.session.set_active(index);
        }
        result
    }

    fn save_active(&self, app: &mut SheetApp) -> Result<(), String> {
        let losses = xlsx_save_losses(&app.session);
        if !losses.is_empty() {
            return Err(format!("not saved: {}", losses.messages().join(" ")));
        }
        let r = app.run("file.saveBytes", serde_json::json!({"format": "xlsx"}))?;
        let bytes = r
            .get("base64")
            .and_then(serde_json::Value::as_str)
            .and_then(gridcraft_engine::io::base64_decode)
            .ok_or("file.saveBytes returned no bytes")?;
        let name = self.hand_over(r.get("name").and_then(serde_json::Value::as_str).unwrap_or("Book.xlsx"), &bytes)?;
        // Marked saved while it is still the active workbook.
        sync_saved(&[name], app);
        Ok(())
    }

    fn listen(&mut self, inbox: Inbox, ctx: egui::Context) {
        // The pinned host crate has no save request, so the page mode hears it on the canvas here.
        if let SaveTarget::Page(canvas) = &*self.save_target {
            let (requested, request_ctx) = (self.save_requested.clone(), ctx.clone());
            let on_request = Closure::<dyn Fn()>::new(move || {
                requested.set(true);
                request_ctx.request_repaint();
            });
            let (theme, theme_ctx) = (self.theme.clone(), ctx.clone());
            let on_theme = Closure::<dyn Fn(web_sys::CustomEvent)>::new(move |event: web_sys::CustomEvent| {
                let value = js_sys::Reflect::get(&event.detail(), &JsValue::from_str("theme")).ok().and_then(|v| v.as_string());
                if let Some(dark) = value.as_deref().and_then(Self::parse_theme) {
                    theme.set(Some(dark));
                    theme_ctx.request_repaint();
                }
            });
            for (kind, callback) in [(SAVE_REQUEST, on_request.as_ref()), (THEME, on_theme.as_ref())] {
                if let Err(error) = canvas.add_event_listener_with_callback(&message_type(APP, kind), callback.unchecked_ref()) {
                    self.post_failed(&format!("failed to register {kind}: {error:?}"));
                }
            }
            self._page_listeners = Some(Rc::new(PageListeners { canvas: canvas.clone(), save: on_request, theme: on_theme }));
        }
        let opening = self.opening.clone();
        self.host.listen(move |message| {
            if let Message::Open { name, data } = message
                && deliver_open(&inbox, &ctx, &name, &data)
            {
                opening.set(true);
            }
        });
    }
}

/// A save-only adapter: the pinned host crate's `post_save` cannot add app-specific fields.
/// All other messages and transport detection still go through `Host`.
enum SaveTarget {
    Parent { parent: web_sys::Window, origin: String },
    Page(web_sys::HtmlCanvasElement),
}

impl SaveTarget {
    fn post(&self, save: SaveMessage<'_>) -> Result<(), JsValue> {
        let buffer = js_sys::Uint8Array::from(save.bytes).buffer();
        let kind = message_type(APP, Outgoing::Save.kind());
        let payload = js_sys::Object::new();
        let set = |key, value: JsValue| js_sys::Reflect::set(&payload, &JsValue::from_str(key), &value);
        set("name", save.name.into())?;
        set("bytes", buffer.clone().into())?;
        set("saveAs", JsValue::FALSE)?;
        set("export", JsValue::from_bool(save.export))?;
        match self {
            Self::Parent { parent, origin } => {
                set("type", kind.as_str().into())?;
                parent.post_message_with_transfer(&payload, origin, &js_sys::Array::of1(&buffer))
            }
            Self::Page(canvas) => {
                let init = web_sys::CustomEventInit::new();
                init.set_detail(&payload.into());
                let event = web_sys::CustomEvent::new_with_event_init_dict(&kind, &init)?;
                canvas.dispatch_event(&event).map(|_| ())
            }
        }
    }
}

/// The file an open message carries, pushed onto the inbox for the next frame, like a dropped
/// file. A host's file is untrusted input: an oversized one is refused before it is copied into
/// the app's memory (the data's own length, not the host's claim). Returns whether it was queued.
fn deliver_open(inbox: &Inbox, ctx: &egui::Context, name: &str, data: &FileData) -> bool {
    let FileData::Bytes(array) = data else {
        log::warn!("host file {name} came as a File; GridCraft reads bytes only; not opened");
        return false;
    };
    if data.size() > MAX_OPEN_BYTES as f64 {
        log::warn!("host file is {} bytes, over the {} MiB host open limit; not opened", data.size(), MAX_OPEN_BYTES >> 20);
        return false;
    }
    inbox.lock().unwrap_or_else(|e| e.into_inner()).push((open_name(name), array.to_vec()));
    ctx.request_repaint();
    true
}
