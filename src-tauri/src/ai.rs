//! Commands for photo search, faces and the models behind them.
//!
//! Same conventions as the rest of the commands: nothing heavy runs on the
//! IPC thread, and long jobs report through events. Model loading, indexing
//! and searching all go through [`blocking`], which moves the work onto a
//! thread meant for it.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use dupe_core::ai::indexer::{self, IndexEvent, IndexJob};
use dupe_core::ai::models::{self, Feature, FeatureStatus};
use dupe_core::ai::store::{LibraryStats, SearchPage, SearchQuery};
use dupe_core::progress::ScanEvent;
use dupe_core::Reporter;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State};

use crate::state::{Activity, AppState};

type CommandResult<T> = Result<T, String>;

async fn blocking<T: Send + 'static>(
    app: &AppHandle,
    work: impl FnOnce(&AppState) -> CommandResult<T> + Send + 'static,
) -> CommandResult<T> {
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        work(&state)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AiStatus {
    pub features: Vec<FeatureStatus>,
    pub stats: LibraryStats,
    pub downloading: bool,
}

#[tauri::command]
pub async fn ai_status(app: AppHandle) -> CommandResult<AiStatus> {
    blocking(&app, |state| {
        // Opening the index also loads it, which is what makes the counts
        // below mean something on the first call of a session.
        state.index_store()?;
        Ok(AiStatus {
            features: models::status(&state.models_dir),
            stats: state.library.read().stats(),
            downloading: state.downloading.load(Ordering::Relaxed),
        })
    })
    .await
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DownloadEvent {
    feature: Feature,
    file: &'static str,
    done: u64,
    total: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DownloadFinished {
    feature: Feature,
    error: Option<String>,
}

#[tauri::command]
pub async fn ai_download(
    app: AppHandle,
    state: State<'_, AppState>,
    feature: Feature,
) -> CommandResult<()> {
    if state.downloading.swap(true, Ordering::SeqCst) {
        return Err("a download is already running".into());
    }
    state.download_cancel.store(false, Ordering::SeqCst);

    let dir = state.models_dir.clone();
    let cancel = state.download_cancel.clone();

    std::thread::spawn(move || {
        let emitter = app.clone();
        let result = models::download(&dir, feature, &cancel, |p| {
            let _ = emitter.emit(
                "ai-download",
                DownloadEvent {
                    feature,
                    file: p.file,
                    done: p.done,
                    total: p.total,
                },
            );
        });

        app.state::<AppState>()
            .downloading
            .store(false, Ordering::SeqCst);

        let error = match result {
            Ok(()) => None,
            Err(dupe_core::Error::Cancelled) => Some("Download cancelled.".to_string()),
            Err(err) => Some(err.to_string()),
        };
        let _ = app.emit("ai-download-finished", DownloadFinished { feature, error });
    });

    Ok(())
}

#[tauri::command]
pub async fn ai_cancel_download(state: State<'_, AppState>) -> CommandResult<()> {
    state.download_cancel.store(true, Ordering::SeqCst);
    Ok(())
}

#[tauri::command]
pub async fn ai_remove_models(app: AppHandle, feature: Feature) -> CommandResult<()> {
    blocking(&app, move |state| {
        if state.activity() == Activity::Indexing {
            return Err("wait for indexing to finish first".into());
        }
        // Loaded models hold their files open on Windows.
        state.any_engine()?.unload_all();
        models::remove(&state.models_dir, feature);
        Ok(())
    })
    .await
}

/// Forget everything the index has learned. Models stay.
#[tauri::command]
pub async fn ai_clear_index(app: AppHandle) -> CommandResult<()> {
    blocking(&app, |state| {
        if state.activity() == Activity::Indexing {
            return Err("wait for indexing to finish first".into());
        }
        state.index_store()?.clear();
        *state.library.write() = Arc::new(Default::default());
        state.people.write().clear();
        Ok(())
    })
    .await
}

#[tauri::command]
pub async fn ai_start_index(
    app: AppHandle,
    state: State<'_, AppState>,
    job: IndexJob,
) -> CommandResult<()> {
    if job.roots.is_empty() {
        return Err("choose at least one folder to index".into());
    }
    if job.search && !models::is_installed(&state.models_dir, Feature::Search) {
        return Err("download the search model first".into());
    }
    if job.faces && !models::is_installed(&state.models_dir, Feature::Faces) {
        return Err("download the face models first".into());
    }

    let engine = state.engine(job.gpu)?;
    let store = {
        let app = app.clone();
        tauri::async_runtime::spawn_blocking(move || app.state::<AppState>().index_store())
            .await
            .map_err(|e| e.to_string())??
    };

    let (reporter, events) = Reporter::channel();
    if !state.begin(Activity::Indexing, reporter.cancel_handle()) {
        return Err("something else is already running".into());
    }

    // The walk reports through the engine's channel; only the running file
    // count is of interest here.
    {
        let app = app.clone();
        std::thread::spawn(move || {
            for event in events {
                if let ScanEvent::Enumerated { files, .. } = event {
                    let _ = app.emit("ai-index", IndexEvent::Enumerating { files });
                }
            }
        });
    }

    std::thread::spawn(move || {
        let emitter = app.clone();
        let result = indexer::run(&engine, &store, &job, &reporter, &move |event| {
            let _ = emitter.emit("ai-index", &event);
        });

        let state = app.state::<AppState>();
        let _ = app.emit("ai-gpu", engine.using_gpu());
        // Records are written as they are produced, so even a cancelled run
        // leaves something worth searching.
        *state.library.write() = Arc::new(store.load_all());
        state.people.write().clear();

        match result {
            Ok(_) => {}
            Err(dupe_core::Error::Cancelled) => {
                let _ = app.emit("scan-cancelled", ());
            }
            Err(err) => {
                let _ = app.emit("scan-failed", err.to_string());
            }
        }
        state.finish();
        let _ = app.emit("ai-index-finished", ());
    });

    Ok(())
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchRequest {
    pub query: Option<String>,
    pub min_age: Option<u8>,
    pub max_age: Option<u8>,
    pub min_faces: Option<u8>,
    pub max_faces: Option<u8>,
    /// Index into the list last returned by `ai_people`.
    pub person: Option<usize>,
    pub taken_from: Option<i64>,
    pub taken_to: Option<i64>,
    pub offset: usize,
    pub limit: usize,
}

#[tauri::command]
pub async fn ai_search(app: AppHandle, request: SearchRequest) -> CommandResult<SearchPage> {
    blocking(&app, move |state| {
        state.index_store()?;

        let phrase = request
            .query
            .as_deref()
            .map(str::trim)
            .filter(|q| !q.is_empty());

        let text = match phrase {
            Some(phrase) => {
                if !models::is_installed(&state.models_dir, Feature::Search) {
                    return Err("download the search model first".into());
                }
                Some(state.any_engine()?.embed_text(phrase).map_err(|e| e.to_string())?)
            }
            None => None,
        };

        let person = match request.person {
            Some(i) => Some(
                state
                    .people
                    .read()
                    .get(i)
                    .ok_or("that person is no longer in the list")?
                    .embedding
                    .clone(),
            ),
            None => None,
        };

        let query = SearchQuery {
            text,
            min_age: request.min_age,
            max_age: request.max_age,
            min_faces: request.min_faces,
            max_faces: request.max_faces,
            person,
            taken_from: request.taken_from,
            taken_to: request.taken_to,
            offset: request.offset,
            limit: request.limit.clamp(1, 500),
        };

        let library = state.library.read().clone();
        Ok(library.search(&query))
    })
    .await
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PersonView {
    /// Position in the list; pass it back as `SearchRequest::person`.
    pub id: usize,
    pub photos: usize,
    pub faces: usize,
    pub typical_age: Option<u8>,
    pub path: PathBuf,
    pub bbox: [f32; 4],
}

#[tauri::command]
pub async fn ai_people(app: AppHandle, min_photos: usize) -> CommandResult<Vec<PersonView>> {
    blocking(&app, move |state| {
        state.index_store()?;
        let library = state.library.read().clone();
        let people = library.people(min_photos.max(2));

        let view = people
            .iter()
            .enumerate()
            .map(|(id, p)| PersonView {
                id,
                photos: p.photos,
                faces: p.faces,
                typical_age: p.typical_age,
                path: p.path.clone(),
                bbox: p.bbox,
            })
            .collect();
        *state.people.write() = people;
        Ok(view)
    })
    .await
}
