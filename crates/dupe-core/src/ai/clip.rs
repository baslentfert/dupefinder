//! Multilingual CLIP: one vector per photo, one vector per search phrase,
//! and similarity between the two is the ranking.
//!
//! The image tower runs once per photo at index time. The text tower runs
//! once per query. Because both land in the same 512-dimensional space,
//! "kind op de fiets" finds photos of that without anyone having tagged them.

use std::path::Path;

use image::imageops::FilterType;
use image::RgbImage;
use ort::session::Session;
use ort::value::{Tensor, TensorElementType};
use tokenizers::Tokenizer;

use super::{ort_err, Environment};
use crate::error::{Error, Result};

pub const DIM: usize = 512;
const SIDE: u32 = 224;
const MEAN: [f32; 3] = [0.48145466, 0.4578275, 0.40821073];
const STD: [f32; 3] = [0.26862954, 0.26130258, 0.27577711];
const CONTEXT: usize = 77;

pub struct ClipVisual {
    session: Session,
    input: String,
    pub on_gpu: bool,
}

impl ClipVisual {
    pub fn load(env: &Environment, model: &Path, threads: usize, gpu: bool) -> Result<Self> {
        let (session, on_gpu) = super::open_session(env, model, threads, gpu)?;
        let input = session
            .inputs()
            .first()
            .map(|i| i.name().to_string())
            .ok_or_else(|| Error::Other("clip visual model has no input".into()))?;
        Ok(Self {
            session,
            input,
            on_gpu,
        })
    }

    /// Embed already preprocessed images (see [`preprocess`]).
    ///
    /// The exported model has a fixed batch size of one, so the images go
    /// through one at a time. Decoding, not this, is what the pipeline waits
    /// on, and it overlaps with this on other cores.
    pub fn embed(&mut self, batch: &[Vec<f32>]) -> Result<Vec<[f32; DIM]>> {
        let side = SIDE as usize;
        let mut out = Vec::with_capacity(batch.len());

        for item in batch {
            debug_assert_eq!(item.len(), 3 * side * side);
            let tensor = Tensor::from_array(([1usize, 3, side, side], item.clone()))
                .map_err(ort_err)?;
            let outputs = self
                .session
                .run(ort::inputs![self.input.as_str() => tensor])
                .map_err(ort_err)?;
            let (shape, data) = outputs[0].try_extract_tensor::<f32>().map_err(ort_err)?;

            if data.len() != DIM {
                return Err(Error::Other(format!(
                    "unexpected clip output shape {shape:?}"
                )));
            }
            let mut v = [0f32; DIM];
            v.copy_from_slice(data);
            normalise(&mut v);
            out.push(v);
        }
        Ok(out)
    }
}

/// Resize so the short side is 224, centre-crop to a square and normalise,
/// laid out channel-first as the model expects.
pub fn preprocess(rgb: &[u8], width: u32, height: u32) -> Option<Vec<f32>> {
    let image = RgbImage::from_raw(width, height, rgb.to_vec())?;

    let scale = SIDE as f32 / width.min(height) as f32;
    let new_w = ((width as f32 * scale).round() as u32).max(SIDE);
    let new_h = ((height as f32 * scale).round() as u32).max(SIDE);
    let resized = image::imageops::resize(&image, new_w, new_h, FilterType::CatmullRom);

    let left = (new_w - SIDE) / 2;
    let top = (new_h - SIDE) / 2;

    let plane = (SIDE * SIDE) as usize;
    let mut out = vec![0f32; 3 * plane];
    for y in 0..SIDE {
        for x in 0..SIDE {
            let p = resized.get_pixel(left + x, top + y);
            let i = (y * SIDE + x) as usize;
            for c in 0..3 {
                out[c * plane + i] = (p[c] as f32 / 255.0 - MEAN[c]) / STD[c];
            }
        }
    }
    Some(out)
}

pub struct ClipText {
    session: Session,
    tokenizer: Tokenizer,
    ids_input: String,
    ids_wide: bool,
    mask_input: Option<String>,
}

impl ClipText {
    pub fn load(env: &Environment, model: &Path, tokenizer: &Path, threads: usize) -> Result<Self> {
        let session = Session::builder(env)
            .map_err(ort_err)?
            .with_intra_threads(threads)
            .map_err(ort_err)?
            .commit_from_file(model)
            .map_err(ort_err)?;

        let mut tokenizer = Tokenizer::from_file(tokenizer)
            .map_err(|e| Error::Other(format!("tokenizer: {e}")))?;
        tokenizer
            .with_truncation(Some(tokenizers::TruncationParams {
                max_length: CONTEXT,
                ..Default::default()
            }))
            .map_err(|e| Error::Other(format!("tokenizer: {e}")))?;
        tokenizer.with_padding(Some(tokenizers::PaddingParams {
            strategy: tokenizers::PaddingStrategy::Fixed(CONTEXT),
            pad_id: 1,
            pad_token: "<pad>".into(),
            ..Default::default()
        }));

        let inputs = session.inputs();
        let ids = inputs
            .first()
            .ok_or_else(|| Error::Other("clip text model has no input".into()))?;
        let ids_wide = ids.dtype().tensor_type() == Some(TensorElementType::Int64);
        let ids_input = ids.name().to_string();
        let mask_input = inputs.get(1).map(|i| i.name().to_string());

        Ok(Self {
            session,
            tokenizer,
            ids_input,
            ids_wide,
            mask_input,
        })
    }

    pub fn embed(&mut self, text: &str) -> Result<[f32; DIM]> {
        let encoding = self
            .tokenizer
            .encode(text, true)
            .map_err(|e| Error::Other(format!("tokenizer: {e}")))?;

        let ids = encoding.get_ids();
        let mask = encoding.get_attention_mask();

        let ids_tensor = if self.ids_wide {
            let v: Vec<i64> = ids.iter().map(|&i| i as i64).collect();
            Tensor::from_array(([1usize, ids.len()], v)).map_err(ort_err)?.into_dyn()
        } else {
            let v: Vec<i32> = ids.iter().map(|&i| i as i32).collect();
            Tensor::from_array(([1usize, ids.len()], v)).map_err(ort_err)?.into_dyn()
        };

        let outputs = if let Some(mask_name) = &self.mask_input {
            let mask_tensor = if self.ids_wide {
                let v: Vec<i64> = mask.iter().map(|&i| i as i64).collect();
                Tensor::from_array(([1usize, mask.len()], v)).map_err(ort_err)?.into_dyn()
            } else {
                let v: Vec<i32> = mask.iter().map(|&i| i as i32).collect();
                Tensor::from_array(([1usize, mask.len()], v)).map_err(ort_err)?.into_dyn()
            };
            self.session
                .run(ort::inputs![
                    self.ids_input.as_str() => ids_tensor,
                    mask_name.as_str() => mask_tensor
                ])
                .map_err(ort_err)?
        } else {
            self.session
                .run(ort::inputs![self.ids_input.as_str() => ids_tensor])
                .map_err(ort_err)?
        };

        let (shape, data) = outputs[0].try_extract_tensor::<f32>().map_err(ort_err)?;
        if data.len() < DIM {
            return Err(Error::Other(format!(
                "unexpected clip text output shape {shape:?}"
            )));
        }
        let mut v = [0f32; DIM];
        v.copy_from_slice(&data[..DIM]);
        normalise(&mut v);
        Ok(v)
    }
}

pub fn normalise(v: &mut [f32]) {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        for x in v.iter_mut() {
            *x /= norm;
        }
    }
}
