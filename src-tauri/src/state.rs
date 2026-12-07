//! Shared application state.
//!
//! Results live here rather than being pushed to the front end wholesale: a
//! full-disk scan can produce hundreds of thousands of entries, and shipping
//! that through IPC as one JSON blob would stall the webview for seconds. The
//! UI asks for pages instead.

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use dupe_core::ai::store::{IndexStore, Library, Person};
use dupe_core::ai::Engine;
use dupe_core::orphans::OrphanReport;
use dupe_core::{CancelHandle, ScanResult};
use parking_lot::{Mutex, RwLock};
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Activity {
    Idle,
    Scanning,
    FindingOrphans,
    /// Reading photos to build the search and face index.
    Indexing,
}

pub struct AppState {
    activity: Mutex<ActivitySlot>,
    pub duplicates: RwLock<Option<ScanResult>>,
    /// Roots of the last scan, so a saved report can say what was looked at.
    pub last_roots: RwLock<Vec<PathBuf>>,
    pub orphans: RwLock<Option<OrphanReport>>,
    /// Where the persistent hash cache lives. Kept next to the app's other
    /// data so uninstalling takes it along.
    pub cache_path: PathBuf,

    /// Where the downloaded search and face models live.
    pub models_dir: PathBuf,
    /// The on-disk photo index; opened on first use.
    index_path: PathBuf,
    index: Mutex<Option<Arc<IndexStore>>>,
    /// The loaded models. Created lazily: initialising the runtime is not
    /// free and most sessions never touch it.
    engine: Mutex<Option<(Arc<Engine>, bool)>>,
    /// The searchable in-memory copy of the index.
    pub library: RwLock<Arc<Library>>,
    /// People found in the library, so a click can refer to one by number.
    pub people: RwLock<Vec<Person>>,
    pub downloading: AtomicBool,
    pub download_cancel: Arc<AtomicBool>,
}

struct ActivitySlot {
    activity: Activity,
    cancel: Option<CancelHandle>,
}

impl AppState {
    pub fn new(cache_path: PathBuf) -> Self {
        let base = cache_path
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_default();
        Self {
            models_dir: base.join("models"),
            index_path: base.join("photo-index.redb"),
            index: Mutex::new(None),
            engine: Mutex::new(None),
            library: RwLock::new(Arc::new(Library::default())),
            people: RwLock::new(Vec::new()),
            downloading: AtomicBool::new(false),
            download_cancel: Arc::new(AtomicBool::new(false)),
            activity: Mutex::new(ActivitySlot {
                activity: Activity::Idle,
                cancel: None,
            }),
            duplicates: RwLock::new(None),
            last_roots: RwLock::new(Vec::new()),
            orphans: RwLock::new(None),
            cache_path,
        }
    }

    pub fn index_store(&self) -> Result<Arc<IndexStore>, String> {
        let mut slot = self.index.lock();
        if let Some(store) = slot.as_ref() {
            return Ok(store.clone());
        }
        let store = Arc::new(
            IndexStore::open(&self.index_path).map_err(|e| format!("photo index: {e}"))?,
        );
        // First open of the session: make what is on disk searchable.
        *self.library.write() = Arc::new(store.load_all());
        *slot = Some(store.clone());
        Ok(store)
    }

    /// The models, set up for the GPU or not.
    ///
    /// Asking for the other mode rebuilds the engine; the old one is freed
    /// once nothing is using it.
    pub fn engine(&self, gpu: bool) -> Result<Arc<Engine>, String> {
        let mut slot = self.engine.lock();
        if let Some((engine, current)) = slot.as_ref() {
            if *current == gpu {
                return Ok(engine.clone());
            }
        }
        let engine = Arc::new(Engine::new(&self.models_dir, gpu).map_err(|e| e.to_string())?);
        *slot = Some((engine.clone(), gpu));
        Ok(engine)
    }

    /// Whichever engine exists, or a GPU one if none does. For work that
    /// does not care, such as turning a search phrase into a vector.
    pub fn any_engine(&self) -> Result<Arc<Engine>, String> {
        let current = self.engine.lock().as_ref().map(|(e, _)| e.clone());
        match current {
            Some(engine) => Ok(engine),
            None => self.engine(true),
        }
    }

    pub fn activity(&self) -> Activity {
        self.activity.lock().activity
    }

    /// Claim the engine for `activity`.
    ///
    /// Returns `false` when something is already running: two concurrent scans
    /// would fight over the cache and over the thread pool, and the UI has no
    /// way to show two progress bars anyway.
    pub fn begin(&self, activity: Activity, cancel: CancelHandle) -> bool {
        let mut slot = self.activity.lock();
        if slot.activity != Activity::Idle {
            return false;
        }
        slot.activity = activity;
        slot.cancel = Some(cancel);
        true
    }

    pub fn finish(&self) {
        let mut slot = self.activity.lock();
        slot.activity = Activity::Idle;
        slot.cancel = None;
    }

    /// Ask the running job to stop. No-op when nothing is running.
    pub fn cancel(&self) {
        if let Some(cancel) = &self.activity.lock().cancel {
            cancel.cancel();
        }
    }
}
