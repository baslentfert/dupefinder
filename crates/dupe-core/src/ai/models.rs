//! The ONNX models behind semantic search and face analysis, and fetching
//! them.
//!
//! Nothing here ships inside the installer. The multilingual search model is
//! well over a gigabyte, and most people who install a duplicate finder never
//! want it, so each feature is a separate download the user opts into and can
//! delete again. Every file is checked against its expected size afterwards,
//! because a truncated model otherwise fails later with an opaque runtime
//! error.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// A group of models that is downloaded and enabled together.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Feature {
    /// Text → photo search (multilingual CLIP).
    Search,
    /// Face detection, age estimation and "same person" matching.
    Faces,
}

impl Feature {
    pub const ALL: [Feature; 2] = [Feature::Search, Feature::Faces];

    pub fn models(self) -> &'static [Model] {
        match self {
            Feature::Search => &SEARCH_MODELS,
            Feature::Faces => &FACE_MODELS,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Model {
    pub file: &'static str,
    pub url: &'static str,
    pub bytes: u64,
}

pub const CLIP_VISUAL: Model = Model {
    file: "clip_visual.onnx",
    url: "https://huggingface.co/immich-app/XLM-Roberta-Base-ViT-B-32__laion5b_s13b_b90k/resolve/main/visual/model.onnx",
    bytes: 351_613_724,
};
pub const CLIP_TEXT: Model = Model {
    file: "clip_text.onnx",
    url: "https://huggingface.co/immich-app/XLM-Roberta-Base-ViT-B-32__laion5b_s13b_b90k/resolve/main/textual/model.onnx",
    bytes: 1_113_269_728,
};
pub const CLIP_TOKENIZER: Model = Model {
    file: "tokenizer.json",
    url: "https://huggingface.co/immich-app/XLM-Roberta-Base-ViT-B-32__laion5b_s13b_b90k/resolve/main/textual/tokenizer.json",
    bytes: 17_082_734,
};
pub const FACE_DETECTOR: Model = Model {
    file: "scrfd.onnx",
    url: "https://huggingface.co/immich-app/buffalo_s/resolve/main/detection/model.onnx",
    bytes: 2_524_817,
};
pub const FACE_RECOGNIZER: Model = Model {
    file: "arcface.onnx",
    url: "https://huggingface.co/immich-app/buffalo_s/resolve/main/recognition/model.onnx",
    bytes: 13_616_099,
};
pub const FACE_AGE: Model = Model {
    file: "genderage.onnx",
    url: "https://huggingface.co/public-data/insightface/resolve/main/models/buffalo_l/genderage.onnx",
    bytes: 1_322_532,
};

const SEARCH_MODELS: [Model; 3] = [CLIP_VISUAL, CLIP_TEXT, CLIP_TOKENIZER];
const FACE_MODELS: [Model; 3] = [FACE_DETECTOR, FACE_RECOGNIZER, FACE_AGE];

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FeatureStatus {
    pub feature: Feature,
    pub installed: bool,
    pub total_bytes: u64,
    /// Bytes still to download.
    pub missing_bytes: u64,
}

pub fn path_of(dir: &Path, model: &Model) -> PathBuf {
    dir.join(model.file)
}

fn present(dir: &Path, model: &Model) -> bool {
    std::fs::metadata(path_of(dir, model))
        .map(|m| m.len() == model.bytes)
        .unwrap_or(false)
}

pub fn status(dir: &Path) -> Vec<FeatureStatus> {
    Feature::ALL
        .iter()
        .map(|&feature| {
            let models = feature.models();
            let missing: u64 = models
                .iter()
                .filter(|m| !present(dir, m))
                .map(|m| m.bytes)
                .sum();
            FeatureStatus {
                feature,
                installed: missing == 0,
                total_bytes: models.iter().map(|m| m.bytes).sum(),
                missing_bytes: missing,
            }
        })
        .collect()
}

pub fn is_installed(dir: &Path, feature: Feature) -> bool {
    feature.models().iter().all(|m| present(dir, m))
}

pub fn remove(dir: &Path, feature: Feature) {
    for model in feature.models() {
        let _ = std::fs::remove_file(path_of(dir, model));
    }
}

/// Progress of a download: bytes of the whole feature so far.
pub struct DownloadProgress {
    pub file: &'static str,
    pub done: u64,
    pub total: u64,
}

/// Fetch whatever `feature` is missing. Resumable at file granularity: a file
/// is written under a `.part` name and only renamed once it is complete and
/// the right size.
pub fn download(
    dir: &Path,
    feature: Feature,
    cancel: &AtomicBool,
    mut progress: impl FnMut(DownloadProgress),
) -> Result<()> {
    std::fs::create_dir_all(dir)?;

    let models = feature.models();
    let total: u64 = models.iter().map(|m| m.bytes).sum();
    let mut done: u64 = models
        .iter()
        .filter(|m| present(dir, m))
        .map(|m| m.bytes)
        .sum();

    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_connect(Some(std::time::Duration::from_secs(20)))
        .timeout_recv_body(Some(std::time::Duration::from_secs(60)))
        .build()
        .into();

    for model in models {
        if present(dir, model) {
            continue;
        }

        let target = path_of(dir, model);
        let part = target.with_extension("part");

        let response = agent
            .get(model.url)
            .call()
            .map_err(|e| Error::Other(format!("download of {} failed: {e}", model.file)))?;
        let mut reader = response.into_body().into_reader();
        let mut out = std::fs::File::create(&part)?;

        let mut buf = vec![0u8; 256 * 1024];
        let mut written: u64 = 0;
        let mut last_report = std::time::Instant::now();
        loop {
            if cancel.load(Ordering::Relaxed) {
                drop(out);
                let _ = std::fs::remove_file(&part);
                return Err(Error::Cancelled);
            }
            let n = reader
                .read(&mut buf)
                .map_err(|e| Error::Other(format!("download of {} failed: {e}", model.file)))?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n])?;
            written += n as u64;

            if last_report.elapsed().as_millis() >= 150 {
                last_report = std::time::Instant::now();
                progress(DownloadProgress {
                    file: model.file,
                    done: done + written,
                    total,
                });
            }
        }
        out.flush()?;
        drop(out);

        if written != model.bytes {
            let _ = std::fs::remove_file(&part);
            return Err(Error::Other(format!(
                "{} arrived incomplete ({written} of {} bytes); try again",
                model.file, model.bytes
            )));
        }
        std::fs::rename(&part, &target)?;
        done += model.bytes;
        progress(DownloadProgress {
            file: model.file,
            done,
            total,
        });
    }

    Ok(())
}
