//! The job that walks folders and fills the index.
//!
//! Decoding photos is what dominates, so it runs on every core in parallel
//! while a single thread feeds the models; the two overlap through a small
//! bounded queue, so neither waits on the other for long.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::mpsc::sync_channel;
use std::time::{Duration, Instant};

use half::f16;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use super::clip;
use super::faces::WORKING_SIDE;
use super::store::{IndexStore, PhotoRecord, StoredFace};
use super::Engine;
use crate::config::ScanConfig;
use crate::error::{Error, Result};
use crate::images::{decode, exif_taken_at};
use crate::model::FileEntry;
use crate::progress::Reporter;

/// Photos decoded together before the models see them.
const CHUNK: usize = 16;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexJob {
    pub roots: Vec<PathBuf>,
    pub search: bool,
    pub faces: bool,
    /// Use the GPU (DirectML) when there is one. Falls back to the CPU.
    #[serde(default = "yes")]
    pub gpu: bool,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexSummary {
    pub photos_seen: u64,
    pub analysed: u64,
    pub already_known: u64,
    pub faces_found: u64,
    pub failed: u64,
    pub removed: u64,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum IndexEvent {
    #[serde(rename_all = "camelCase")]
    Enumerating { files: u64 },
    #[serde(rename_all = "camelCase")]
    Analysing {
        done: u64,
        total: u64,
        faces: u64,
        path: PathBuf,
    },
    #[serde(rename_all = "camelCase")]
    Finished { summary: IndexSummary },
}

struct Todo {
    entry: usize,
    record: PhotoRecord,
    need_clip: bool,
    need_faces: bool,
}

struct Loaded {
    todo: Todo,
    image: Option<(Vec<u8>, u32, u32)>,
    clip_input: Option<Vec<f32>>,
}

pub fn run(
    engine: &Engine,
    store: &IndexStore,
    job: &IndexJob,
    reporter: &Reporter,
    emit: &(dyn Fn(IndexEvent) + Sync),
) -> Result<IndexSummary> {
    let started = Instant::now();

    if !job.search && !job.faces {
        return Err(Error::Other("choose search, faces or both".into()));
    }
    if job.search {
        engine.ensure_visual()?;
    }
    if job.faces {
        engine.ensure_faces()?;
    }

    let cfg = ScanConfig {
        roots: job.roots.clone(),
        // Icons and thumbnails are not photos worth searching for.
        min_size: 30 * 1024,
        ..ScanConfig::default()
    };
    crate::scan::walk::validate_roots(&cfg)?;
    let mut entries = crate::scan::enumerate(&cfg, reporter)?;

    entries.retain(|e| decode::is_image_extension(&e.path));
    emit(IndexEvent::Enumerating {
        files: entries.len() as u64,
    });
    let all: Vec<usize> = (0..entries.len()).collect();
    crate::exact::resolve_ids(&mut entries, &all);
    reporter.check_cancelled()?;

    let mut summary = IndexSummary {
        photos_seen: entries.len() as u64,
        ..Default::default()
    };

    // Decide what each photo still needs.
    let mut keep: HashSet<[u8; 40]> = HashSet::new();
    let mut todo: Vec<Todo> = Vec::new();
    for (i, entry) in entries.iter().enumerate() {
        let Some(key) = entry.cache_key() else {
            continue;
        };
        keep.insert(super::store::key_bytes(&key));

        let known = store.get(&key);
        let need_clip = job.search && known.as_ref().is_none_or(|r| r.clip.is_none());
        let need_faces = job.faces && known.as_ref().is_none_or(|r| r.faces.is_none());

        if !need_clip && !need_faces {
            summary.already_known += 1;
            // A moved file keeps its identity; keep its path current.
            if let Some(record) = known {
                if record.path != entry.path {
                    let mut record = record;
                    record.path = entry.path.clone();
                    store.put(&key, &record);
                }
            }
            continue;
        }

        let mut record = known.unwrap_or(PhotoRecord {
            path: entry.path.clone(),
            taken_at: None,
            clip: None,
            faces: None,
        });
        record.path = entry.path.clone();
        todo.push(Todo {
            entry: i,
            record,
            need_clip,
            need_faces,
        });
    }

    let total = todo.len() as u64;
    let mut done = 0u64;
    let mut last_emit = Instant::now() - Duration::from_secs(1);

    let (tx, rx) = sync_channel::<Vec<Loaded>>(2);
    let entries_ref: &[FileEntry] = &entries;

    let outcome: Result<()> = std::thread::scope(|scope| {
        // Producer: decode and preprocess on all cores.
        let producer = scope.spawn(move || {
            let mut todo = todo;
            while !todo.is_empty() {
                if reporter.is_cancelled() {
                    break;
                }
                let rest = todo.split_off(CHUNK.min(todo.len()));
                let chunk = std::mem::replace(&mut todo, rest);

                let loaded: Vec<Loaded> = chunk
                    .into_par_iter()
                    .map(|mut item| {
                        let path = &entries_ref[item.entry].path;
                        match decode::load_preview(path, WORKING_SIDE) {
                            Ok(preview) => {
                                if item.record.taken_at.is_none() {
                                    item.record.taken_at = exif_taken_at(path);
                                }
                                let clip_input = if item.need_clip {
                                    clip::preprocess(&preview.rgb, preview.width, preview.height)
                                } else {
                                    None
                                };
                                Loaded {
                                    todo: item,
                                    image: Some((preview.rgb, preview.width, preview.height)),
                                    clip_input,
                                }
                            }
                            Err(err) => {
                                reporter.skipped(path.clone(), err.to_string());
                                Loaded {
                                    todo: item,
                                    image: None,
                                    clip_input: None,
                                }
                            }
                        }
                    })
                    .collect();

                if tx.send(loaded).is_err() {
                    break;
                }
            }
        });

        // Consumer: this thread owns inference.
        let mut visual = engine.visual.lock();
        let mut face_engine = engine.faces.lock();

        for batch in rx {
            reporter.check_cancelled()?;

            // Image model, one batch.
            let wanted: Vec<usize> = batch
                .iter()
                .enumerate()
                .filter(|(_, l)| l.clip_input.is_some())
                .map(|(i, _)| i)
                .collect();
            let mut vectors: Vec<Option<Vec<f16>>> = vec![None; batch.len()];
            if let (Some(model), false) = (visual.as_mut(), wanted.is_empty()) {
                let inputs: Vec<Vec<f32>> = wanted
                    .iter()
                    .map(|&i| batch[i].clip_input.clone().expect("filtered above"))
                    .collect();
                let embedded = model.embed(&inputs)?;
                for (&slot, vector) in wanted.iter().zip(embedded) {
                    vectors[slot] = Some(vector.iter().map(|&x| f16::from_f32(x)).collect());
                }
            }

            for (slot, mut loaded) in batch.into_iter().enumerate() {
                let key = entries[loaded.todo.entry].cache_key();

                match loaded.image.take() {
                    None => summary.failed += 1,
                    Some((rgb, w, h)) => {
                        if let Some(vector) = vectors[slot].take() {
                            loaded.todo.record.clip = Some(vector);
                        }
                        if loaded.todo.need_faces {
                            if let Some(model) = face_engine.as_mut() {
                                let found = model.analyse(&rgb, w, h)?;
                                summary.faces_found += found.len() as u64;
                                loaded.todo.record.faces = Some(
                                    found
                                        .into_iter()
                                        .map(|f| StoredFace {
                                            bbox: f.bbox,
                                            score: f.score,
                                            age: f.age,
                                            embedding: f
                                                .embedding
                                                .iter()
                                                .map(|&x| f16::from_f32(x))
                                                .collect(),
                                        })
                                        .collect(),
                                );
                            }
                        }
                        if let Some(key) = key {
                            store.put(&key, &loaded.todo.record);
                        }
                        summary.analysed += 1;
                    }
                }

                done += 1;
                if last_emit.elapsed() >= Duration::from_millis(200) {
                    last_emit = Instant::now();
                    emit(IndexEvent::Analysing {
                        done,
                        total,
                        faces: summary.faces_found,
                        path: loaded.todo.record.path.clone(),
                    });
                }
            }
        }

        let _ = producer.join();
        Ok(())
    });

    store.flush();
    outcome?;
    reporter.check_cancelled()?;

    summary.removed = store.prune(&job.roots, &keep) as u64;
    summary.elapsed_ms = started.elapsed().as_millis() as u64;
    emit(IndexEvent::Finished {
        summary: summary.clone(),
    });
    Ok(summary)
}
