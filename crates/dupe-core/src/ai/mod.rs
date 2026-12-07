//! Understanding what is *in* photos: text search, faces and ages.
//!
//! Everything runs locally through ONNX Runtime. Nothing is uploaded, and no
//! per-photo cost is incurred beyond CPU time spent once per file: results
//! are cached under the same file identity the hash cache uses, so a photo is
//! only ever analysed again if it changes.
//!
//! Layout:
//!
//! * [`models`] — which model files exist, and downloading them.
//! * [`clip`] — photo and text → vectors in one shared space.
//! * [`faces`] — face detection, age estimate and fingerprint.
//! * [`store`] — persistence, in-memory library, searching, grouping people.
//! * [`indexer`] — the job that walks a folder and fills the store.

pub mod clip;
pub mod faces;
pub mod indexer;
pub mod models;
pub mod store;

use std::path::{Path, PathBuf};

use std::sync::atomic::{AtomicBool, Ordering};

use ort::ep;
use ort::session::Session;
use parking_lot::Mutex;

pub use ort::environment::Environment;

use crate::error::{Error, Result};
use clip::{ClipText, ClipVisual};
use faces::FaceEngine;
use models::Feature;

pub(crate) fn ort_err<E: std::fmt::Display>(err: E) -> Error {
    Error::Other(format!("onnx runtime: {err}"))
}

/// Open an ONNX model, on the GPU through DirectML when asked to.
///
/// Returns whether the GPU is actually in use. DirectML can be missing (old
/// Windows, no DirectX 12 device) or refuse a particular model, and neither
/// should stop indexing: it quietly falls back to the CPU and says so.
pub(crate) fn open_session(
    env: &Environment,
    path: &Path,
    threads: usize,
    gpu: bool,
) -> Result<(Session, bool)> {
    if gpu {
        let attempt = (|| -> std::result::Result<Session, String> {
            Session::builder(env)
                .map_err(|e| e.to_string())?
                .with_execution_providers([ep::DirectML::default().build().error_on_failure()])
                .map_err(|e| e.to_string())?
                // DirectML needs these three: it does not support memory
                // patterns or parallel graph execution.
                .with_memory_pattern(false)
                .map_err(|e| e.to_string())?
                .with_parallel_execution(false)
                .map_err(|e| e.to_string())?
                .commit_from_file(path)
                .map_err(|e| e.to_string())
        })();
        match attempt {
            Ok(session) => return Ok((session, true)),
            Err(err) => {
                tracing::warn!(%err, ?path, "DirectML unavailable for this model, using the CPU");
            }
        }
    }

    let session = Session::builder(env)
        .map_err(ort_err)?
        .with_intra_threads(threads)
        .map_err(ort_err)?
        .commit_from_file(path)
        .map_err(ort_err)?;
    Ok((session, false))
}

/// The loaded models. Each is created the first time it is needed and kept,
/// because loading the text model alone takes seconds.
pub struct Engine {
    env: Environment,
    dir: PathBuf,
    threads: usize,
    gpu: bool,
    on_gpu: AtomicBool,
    pub(crate) visual: Mutex<Option<ClipVisual>>,
    text: Mutex<Option<ClipText>>,
    pub(crate) faces: Mutex<Option<FaceEngine>>,
}

impl Engine {
    pub fn new(model_dir: &Path, gpu: bool) -> Result<Self> {
        let env = ort::init().build().map_err(ort_err)?;
        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        Ok(Self {
            env,
            dir: model_dir.to_path_buf(),
            threads,
            gpu,
            on_gpu: AtomicBool::new(false),
            visual: Mutex::new(None),
            text: Mutex::new(None),
            faces: Mutex::new(None),
        })
    }

    /// Whether any model is currently running on the GPU.
    pub fn using_gpu(&self) -> bool {
        self.on_gpu.load(Ordering::Relaxed)
    }

    pub fn model_dir(&self) -> &Path {
        &self.dir
    }

    pub fn is_installed(&self, feature: Feature) -> bool {
        models::is_installed(&self.dir, feature)
    }

    /// Make sure the image model for `feature` is loaded.
    pub(crate) fn ensure_visual(&self) -> Result<()> {
        let mut slot = self.visual.lock();
        if slot.is_none() {
            let model = ClipVisual::load(
                &self.env,
                &models::path_of(&self.dir, &models::CLIP_VISUAL),
                self.threads,
                self.gpu,
            )?;
            if model.on_gpu {
                self.on_gpu.store(true, Ordering::Relaxed);
            }
            *slot = Some(model);
        }
        Ok(())
    }

    pub(crate) fn ensure_faces(&self) -> Result<()> {
        let mut slot = self.faces.lock();
        if slot.is_none() {
            let model = FaceEngine::load(
                &self.env,
                &models::path_of(&self.dir, &models::FACE_DETECTOR),
                &models::path_of(&self.dir, &models::FACE_RECOGNIZER),
                &models::path_of(&self.dir, &models::FACE_AGE),
                self.threads,
                self.gpu,
            )?;
            if model.on_gpu {
                self.on_gpu.store(true, Ordering::Relaxed);
            }
            *slot = Some(model);
        }
        Ok(())
    }

    /// Turn a search phrase into a vector. Loads the text model on first use.
    pub fn embed_text(&self, query: &str) -> Result<[f32; clip::DIM]> {
        let mut slot = self.text.lock();
        if slot.is_none() {
            *slot = Some(ClipText::load(
                &self.env,
                &models::path_of(&self.dir, &models::CLIP_TEXT),
                &models::path_of(&self.dir, &models::CLIP_TOKENIZER),
                self.threads,
            )?);
        }
        slot.as_mut().expect("just filled").embed(query)
    }

    /// Release the text model's memory (over a gigabyte once loaded).
    pub fn unload_text(&self) {
        *self.text.lock() = None;
    }

    /// Release everything, e.g. before the model files are deleted.
    pub fn unload_all(&self) {
        *self.text.lock() = None;
        *self.visual.lock() = None;
        *self.faces.lock() = None;
        self.on_gpu.store(false, Ordering::Relaxed);
    }
}
