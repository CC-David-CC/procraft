//! WebOS Files uses the same layered package reader and writer as the desktop editor.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use js_sys::{Function, Object, Promise, Reflect, Uint8Array};
use procraft_core::CanvasSession;
use procraft_engine::playground::std::fs;
use wasm_bindgen::prelude::*;

use crate::{App, files};

struct Artwork {
    directory: String,
    session: Arc<CanvasSession>,
    saved_edits: u64,
    activation: u64,
}

impl Artwork {
    fn identity(&self) -> &str {
        Path::new(&self.directory).file_name().and_then(|name| name.to_str()).unwrap_or(&self.directory)
    }

    fn revision(&self, edits: u64) -> String {
        format!("{}:{edits}", self.activation)
    }

    fn modified(&self) -> bool {
        self.session.edits() != self.saved_edits
    }
}

#[derive(Default)]
struct Projects {
    active: Option<Artwork>,
    unsaved: HashSet<String>,
    activation: u64,
}

impl Projects {
    fn observe(&mut self, app: &App) {
        if let (Some(current), Some(session)) = (&self.active, &app.session)
            && Arc::ptr_eq(&current.session, session)
        {
            return;
        }
        if let Some(previous) = self.active.take().filter(Artwork::modified) {
            self.unsaved.insert(previous.identity().to_owned());
        }
        if let (Some(directory), Some(session)) = (&app.artwork, &app.session) {
            self.activation += 1;
            self.active = Some(Artwork {
                directory: directory.clone(),
                session: session.clone(),
                saved_edits: session.edits(),
                activation: self.activation,
            });
        }
    }
}

struct Input {
    name: String,
    bytes: Vec<u8>,
    import: bool,
    resolve: Function,
    reject: Function,
}

thread_local! {
    static ENABLED: Cell<bool> = const { Cell::new(false) };
    static READY: Cell<bool> = const { Cell::new(false) };
    static REQUEST: Cell<Option<&'static str>> = const { Cell::new(None) };
    static INPUT: RefCell<Option<Input>> = const { RefCell::new(None) };
    static PROJECTS: RefCell<Projects> = RefCell::new(Projects::default());
}

pub(super) fn configure(enabled: bool) {
    ENABLED.set(enabled);
}

pub(super) fn request(action: &'static str) -> bool {
    if !ENABLED.get() {
        return false;
    }
    REQUEST.set(Some(action));
    true
}

pub(super) fn after_event(app: &mut App) {
    if !ENABLED.get() {
        return;
    }
    READY.set(app.screen.is_some());
    PROJECTS.with_borrow_mut(|projects| projects.observe(app));
    let Some(mut input) = INPUT.take() else { return };
    let result = receive(app, &mut input);
    PROJECTS.with_borrow_mut(|projects| projects.observe(app));
    let _ = match result {
        Ok(()) => input.resolve.call1(&JsValue::UNDEFINED, &JsValue::TRUE),
        Err(error) => input.reject.call1(&JsValue::UNDEFINED, &js_sys::Error::new(&error)),
    };
}

fn receive(app: &mut App, input: &mut Input) -> Result<(), String> {
    let path = PathBuf::from("/webos/open").join(&input.name);
    fs::put(&path, std::mem::take(&mut input.bytes));
    let result = if input.import {
        app.session.as_ref().ok_or_else(|| "Open an artwork to import a layer.".to_owned())
            .and_then(|session| app.ui.import_workspace_picture(session, &path))
    } else {
        open_artwork(app, &path)
    };
    fs::take(&path);
    if let Some(screen) = &app.screen {
        screen.window.request_redraw();
    }
    result
}

fn open_artwork(app: &mut App, path: &Path) -> Result<(), String> {
    let extension = path.extension().and_then(|ext| ext.to_str()).unwrap_or_default();
    let (session, package) = if extension.eq_ignore_ascii_case("procraft") {
        let session = CanvasSession::open_package(path.to_string_lossy().into_owned())
            .map_err(|error| error.to_string())?;
        (session, Some(path.to_path_buf()))
    } else {
        files::open_artwork_files(vec![path.to_path_buf()])
            .ok_or_else(|| "ProCraft could not open this artwork.".to_owned())?
    };
    if !app.leave_artwork() {
        return Err("ProCraft could not keep the current artwork.".to_owned());
    }
    let directory = app.gallery.store.new_folder(app.artwork_folder());
    if let Some(package) = package {
        crate::timelapse::take_package(&package, &directory);
    }
    app.open_artwork(session, directory);
    Ok(())
}

fn input_file(name: &str, bytes: Vec<u8>, import: bool) -> Result<Promise, JsValue> {
    if !READY.get() || INPUT.with_borrow(Option::is_some) {
        return Err(js_sys::Error::new("ProCraft is not ready for another file.").into());
    }
    if name.is_empty() || matches!(name, "." | "..")
        || name.chars().any(|character| character.is_control() || matches!(character, '/' | '\\'))
    {
        return Err(js_sys::Error::new("Choose one valid artwork name.").into());
    }
    let mut bytes = Some(bytes);
    let promise = Promise::new(&mut |resolve, reject| {
        INPUT.set(Some(Input {name: name.to_owned(), bytes: bytes.take().unwrap_or_default(), import, resolve, reject}));
    });
    crate::web::wake();
    Ok(promise)
}

#[wasm_bindgen]
pub fn workspace_ready() -> bool {
    READY.get()
}

#[wasm_bindgen]
pub fn project_identity() -> Option<String> {
    PROJECTS.with_borrow(|projects| projects.active.as_ref().map(|artwork| artwork.identity().to_owned()))
}

#[wasm_bindgen]
pub fn project_dirty() -> bool {
    PROJECTS.with_borrow(|projects| {
        !projects.unsaved.is_empty() || projects.active.as_ref().is_some_and(Artwork::modified)
    })
}

#[wasm_bindgen]
pub fn open_project(name: &str, bytes: Vec<u8>) -> Result<Promise, JsValue> {
    input_file(name, bytes, false)
}

#[wasm_bindgen]
pub fn import_file(name: &str, bytes: Vec<u8>) -> Result<Promise, JsValue> {
    input_file(name, bytes, true)
}

#[wasm_bindgen]
pub fn take_file_request() -> Option<String> {
    REQUEST.take().map(str::to_owned)
}

#[wasm_bindgen]
pub fn project_snapshot() -> Result<JsValue, JsValue> {
    PROJECTS.with_borrow(|projects| {
        let artwork = projects.active.as_ref().ok_or_else(|| js_sys::Error::new("Open or create an artwork first."))?;
        let path = Path::new("/webos/save/artwork.procraft");
        let time_lapse = procraft_core::TimeLapse::new(artwork.directory.clone()).for_package();
        let exported = artwork.session.export_package(path.to_string_lossy().into_owned(), files::seed(), Some(time_lapse));
        let bytes = fs::take(path);
        exported.map_err(|error| js_sys::Error::new(&error.to_string()))?;
        let bytes = bytes.ok_or_else(|| js_sys::Error::new("ProCraft did not produce an artwork package."))?;
        let snapshot = Object::new();
        Reflect::set(&snapshot, &"bytes".into(), &Uint8Array::from(bytes.as_slice()))?;
        Reflect::set(&snapshot, &"revision".into(), &artwork.revision(artwork.session.edits()).into())?;
        Ok(snapshot.into())
    })
}

#[wasm_bindgen]
pub fn project_saved(revision: &str, _: &str) -> bool {
    PROJECTS.with_borrow_mut(|projects| {
        let Some(artwork) = projects.active.as_mut() else { return false };
        let edits = artwork.session.edits();
        if artwork.revision(edits) != revision {
            return false;
        }
        artwork.saved_edits = edits;
        projects.unsaved.remove(artwork.identity());
        true
    })
}
