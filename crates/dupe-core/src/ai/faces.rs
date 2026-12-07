//! Faces: where they are, roughly how old, and who looks like whom.
//!
//! Three small InsightFace models, chained:
//!
//! 1. **SCRFD** finds faces and five landmarks (eyes, nose, mouth corners).
//! 2. The landmarks are used to rotate and scale each face onto a fixed
//!    112×112 template, so the next two models always see an upright face.
//! 3. **MobileFaceNet** turns the aligned face into a 512-number fingerprint;
//!    two photos of the same person land close together. A separate tiny
//!    model estimates age from the face.
//!
//! Age is an estimate, not a measurement, and is typically off by several
//! years. The UI should present it as a range.

use std::path::Path;

use ort::session::Session;
use ort::value::Tensor;

use super::clip::normalise;
use super::{ort_err, Environment};
use crate::error::{Error, Result};

pub const EMBED_DIM: usize = 512;
/// Longest side of the image handed to the face pipeline.
pub const WORKING_SIDE: u32 = 800;

const DET_SIZE: usize = 640;
const DET_THRESHOLD: f32 = 0.5;
const NMS_IOU: f32 = 0.4;
/// Faces smaller than this (on the working image) are too blurry to
/// fingerprint reliably and mostly produce false matches.
const MIN_FACE_PX: f32 = 28.0;

/// Where the five landmarks sit in a 112×112 aligned face (ArcFace template).
const TEMPLATE: [[f32; 2]; 5] = [
    [38.2946, 51.6963],
    [73.5318, 51.5014],
    [56.0252, 71.7366],
    [41.5493, 92.3655],
    [70.7299, 92.2041],
];

#[derive(Debug, Clone)]
pub struct Face {
    /// Left, top, right, bottom as a fraction of the image (0..1).
    pub bbox: [f32; 4],
    pub score: f32,
    /// Estimated age in years; 0 when it could not be estimated.
    pub age: u8,
    pub embedding: [f32; EMBED_DIM],
}

pub struct FaceEngine {
    detector: Session,
    recognizer: Session,
    age: Session,
    det_in: String,
    rec_in: String,
    age_in: String,
    pub on_gpu: bool,
}

struct Detection {
    bbox: [f32; 4],
    score: f32,
    kps: [[f32; 2]; 5],
}

impl FaceEngine {
    pub fn load(
        env: &Environment,
        detector: &Path,
        recognizer: &Path,
        age: &Path,
        threads: usize,
        gpu: bool,
    ) -> Result<Self> {
        let (detector, g1) = super::open_session(env, detector, threads, gpu)?;
        let (recognizer, g2) = super::open_session(env, recognizer, threads, gpu)?;
        let (age, g3) = super::open_session(env, age, threads, gpu)?;

        let first = |s: &Session| -> Result<String> {
            s.inputs()
                .first()
                .map(|i| i.name().to_string())
                .ok_or_else(|| Error::Other("face model has no input".into()))
        };

        Ok(Self {
            det_in: first(&detector)?,
            rec_in: first(&recognizer)?,
            age_in: first(&age)?,
            on_gpu: g1 || g2 || g3,
            detector,
            recognizer,
            age,
        })
    }

    /// Find and describe every usable face in an RGB image.
    pub fn analyse(&mut self, rgb: &[u8], width: u32, height: u32) -> Result<Vec<Face>> {
        let detections = self.detect(rgb, width, height)?;
        let mut faces = Vec::with_capacity(detections.len());

        for det in detections {
            let w = det.bbox[2] - det.bbox[0];
            let h = det.bbox[3] - det.bbox[1];
            if w.min(h) < MIN_FACE_PX {
                continue;
            }

            let embedding = self.embed(rgb, width, height, &det.kps)?;
            let age = self.estimate_age(rgb, width, height, &det.bbox).unwrap_or(0);

            faces.push(Face {
                bbox: [
                    (det.bbox[0] / width as f32).clamp(0.0, 1.0),
                    (det.bbox[1] / height as f32).clamp(0.0, 1.0),
                    (det.bbox[2] / width as f32).clamp(0.0, 1.0),
                    (det.bbox[3] / height as f32).clamp(0.0, 1.0),
                ],
                score: det.score,
                age,
                embedding,
            });
        }
        Ok(faces)
    }

    fn detect(&mut self, rgb: &[u8], width: u32, height: u32) -> Result<Vec<Detection>> {
        // Letterbox into a square canvas, image in the top-left corner.
        let scale = (DET_SIZE as f32 / width as f32).min(DET_SIZE as f32 / height as f32);
        let new_w = ((width as f32 * scale) as usize).clamp(1, DET_SIZE);
        let new_h = ((height as f32 * scale) as usize).clamp(1, DET_SIZE);

        let resized = resize_bilinear(rgb, width as usize, height as usize, new_w, new_h);

        let plane = DET_SIZE * DET_SIZE;
        // Padding is "black" after normalisation: (0 - 127.5) / 128.
        let pad = -127.5 / 128.0;
        let mut input = vec![pad; 3 * plane];
        for y in 0..new_h {
            for x in 0..new_w {
                let src = (y * new_w + x) * 3;
                for c in 0..3 {
                    input[c * plane + y * DET_SIZE + x] = (resized[src + c] - 127.5) / 128.0;
                }
            }
        }

        let tensor = Tensor::from_array(([1usize, 3, DET_SIZE, DET_SIZE], input)).map_err(ort_err)?;
        let outputs = self
            .detector
            .run(ort::inputs![self.det_in.as_str() => tensor])
            .map_err(ort_err)?;

        // The nine outputs are scores, boxes and landmarks at strides 8, 16
        // and 32. Rather than trust their order, sort them by what they are:
        // the trailing size says which kind, the length says which stride.
        let mut scores: Vec<&[f32]> = Vec::new();
        let mut boxes: Vec<&[f32]> = Vec::new();
        let mut points: Vec<&[f32]> = Vec::new();
        for i in 0..outputs.len() {
            let (shape, data) = outputs[i].try_extract_tensor::<f32>().map_err(ort_err)?;
            let last = shape.last().copied().unwrap_or(0);
            match last {
                1 => scores.push(data),
                4 => boxes.push(data),
                10 => points.push(data),
                _ => {}
            }
        }
        if scores.len() != 3 || boxes.len() != 3 || points.len() != 3 {
            return Err(Error::Other(
                "face detector outputs are not the expected scores/boxes/landmarks".into(),
            ));
        }
        for group in [&mut scores, &mut boxes, &mut points] {
            group.sort_by_key(|d| std::cmp::Reverse(d.len()));
        }

        let mut found: Vec<Detection> = Vec::new();
        for (level, stride) in [8usize, 16, 32].into_iter().enumerate() {
            let cells = DET_SIZE / stride;
            let (s, b, k) = (scores[level], boxes[level], points[level]);

            // Two anchors share each cell centre.
            for (i, &score) in s.iter().enumerate() {
                if score < DET_THRESHOLD {
                    continue;
                }
                let cell = i / 2;
                let cx = ((cell % cells) * stride) as f32;
                let cy = ((cell / cells) * stride) as f32;
                let st = stride as f32;

                let d = &b[i * 4..i * 4 + 4];
                let bbox = [
                    (cx - d[0] * st) / scale,
                    (cy - d[1] * st) / scale,
                    (cx + d[2] * st) / scale,
                    (cy + d[3] * st) / scale,
                ];

                let p = &k[i * 10..i * 10 + 10];
                let mut kps = [[0f32; 2]; 5];
                for (n, point) in kps.iter_mut().enumerate() {
                    point[0] = (cx + p[n * 2] * st) / scale;
                    point[1] = (cy + p[n * 2 + 1] * st) / scale;
                }
                found.push(Detection { bbox, score, kps });
            }
        }

        Ok(nms(found))
    }

    fn embed(
        &mut self,
        rgb: &[u8],
        width: u32,
        height: u32,
        kps: &[[f32; 2]; 5],
    ) -> Result<[f32; EMBED_DIM]> {
        let m = similarity(kps, &TEMPLATE);
        let aligned = warp(rgb, width, height, &m, 112);

        let plane = 112 * 112;
        let mut input = vec![0f32; 3 * plane];
        for i in 0..plane {
            for c in 0..3 {
                input[c * plane + i] = (aligned[i * 3 + c] - 127.5) / 127.5;
            }
        }
        let tensor = Tensor::from_array(([1usize, 3, 112, 112], input)).map_err(ort_err)?;
        let outputs = self
            .recognizer
            .run(ort::inputs![self.rec_in.as_str() => tensor])
            .map_err(ort_err)?;
        let (_, data) = outputs[0].try_extract_tensor::<f32>().map_err(ort_err)?;
        if data.len() < EMBED_DIM {
            return Err(Error::Other("face embedding has the wrong size".into()));
        }
        let mut v = [0f32; EMBED_DIM];
        v.copy_from_slice(&data[..EMBED_DIM]);
        normalise(&mut v);
        Ok(v)
    }

    fn estimate_age(&mut self, rgb: &[u8], width: u32, height: u32, bbox: &[f32; 4]) -> Result<u8> {
        // Centre the face in a 96×96 window with some margin around it.
        let cx = (bbox[0] + bbox[2]) / 2.0;
        let cy = (bbox[1] + bbox[3]) / 2.0;
        let size = (bbox[2] - bbox[0]).max(bbox[3] - bbox[1]) * 1.5;
        let s = 96.0 / size.max(1.0);
        let m = [[s, 0.0, 48.0 - cx * s], [0.0, s, 48.0 - cy * s]];
        let crop = warp(rgb, width, height, &m, 96);

        let plane = 96 * 96;
        let mut input = vec![0f32; 3 * plane];
        for i in 0..plane {
            for c in 0..3 {
                input[c * plane + i] = crop[i * 3 + c];
            }
        }
        let tensor = Tensor::from_array(([1usize, 3, 96, 96], input)).map_err(ort_err)?;
        let outputs = self
            .age
            .run(ort::inputs![self.age_in.as_str() => tensor])
            .map_err(ort_err)?;
        let (_, data) = outputs[0].try_extract_tensor::<f32>().map_err(ort_err)?;
        if data.len() < 3 {
            return Ok(0);
        }
        // Output is [female, male, age / 100].
        Ok((data[2] * 100.0).round().clamp(1.0, 100.0) as u8)
    }
}

fn nms(mut found: Vec<Detection>) -> Vec<Detection> {
    found.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut kept: Vec<Detection> = Vec::new();
    for candidate in found {
        if kept.iter().all(|k| iou(&k.bbox, &candidate.bbox) < NMS_IOU) {
            kept.push(candidate);
        }
    }
    kept
}

fn iou(a: &[f32; 4], b: &[f32; 4]) -> f32 {
    let x1 = a[0].max(b[0]);
    let y1 = a[1].max(b[1]);
    let x2 = a[2].min(b[2]);
    let y2 = a[3].min(b[3]);
    let inter = (x2 - x1).max(0.0) * (y2 - y1).max(0.0);
    let area = |r: &[f32; 4]| (r[2] - r[0]).max(0.0) * (r[3] - r[1]).max(0.0);
    let union = area(a) + area(b) - inter;
    if union <= 0.0 {
        0.0
    } else {
        inter / union
    }
}

/// Least-squares rotation + uniform scale + translation taking `src` onto
/// `dst`, as a 2×3 matrix.
///
/// Treating points as complex numbers makes this closed-form: the best
/// rotate-and-scale is a single complex multiplication.
fn similarity(src: &[[f32; 2]; 5], dst: &[[f32; 2]; 5]) -> [[f32; 3]; 2] {
    let n = src.len() as f32;
    let mean = |pts: &[[f32; 2]; 5]| {
        let (x, y) = pts.iter().fold((0.0, 0.0), |a, p| (a.0 + p[0], a.1 + p[1]));
        (x / n, y / n)
    };
    let (smx, smy) = mean(src);
    let (dmx, dmy) = mean(dst);

    let (mut re, mut im, mut energy) = (0.0f32, 0.0f32, 0.0f32);
    for (s, d) in src.iter().zip(dst) {
        let (sx, sy) = (s[0] - smx, s[1] - smy);
        let (dx, dy) = (d[0] - dmx, d[1] - dmy);
        re += sx * dx + sy * dy;
        im += sx * dy - sy * dx;
        energy += sx * sx + sy * sy;
    }
    let energy = energy.max(1e-6);
    let (a, b) = (re / energy, im / energy);

    [
        [a, -b, dmx - (a * smx - b * smy)],
        [b, a, dmy - (b * smx + a * smy)],
    ]
}

/// Apply the forward transform `m` (source → output) to `rgb`, producing a
/// `size`×`size` image as f32 RGB. Sampled by inverse mapping, bilinear.
fn warp(rgb: &[u8], width: u32, height: u32, m: &[[f32; 3]; 2], size: usize) -> Vec<f32> {
    let det = m[0][0] * m[1][1] - m[0][1] * m[1][0];
    let det = if det.abs() < 1e-9 { 1e-9 } else { det };
    let inv = [
        [m[1][1] / det, -m[0][1] / det],
        [-m[1][0] / det, m[0][0] / det],
    ];

    let (w, h) = (width as i32, height as i32);
    let at = |x: i32, y: i32, c: usize| -> f32 {
        let x = x.clamp(0, w - 1) as usize;
        let y = y.clamp(0, h - 1) as usize;
        rgb[(y * width as usize + x) * 3 + c] as f32
    };

    let mut out = vec![0f32; size * size * 3];
    for v in 0..size {
        for u in 0..size {
            let dx = u as f32 - m[0][2];
            let dy = v as f32 - m[1][2];
            let sx = inv[0][0] * dx + inv[0][1] * dy;
            let sy = inv[1][0] * dx + inv[1][1] * dy;

            let x0 = sx.floor();
            let y0 = sy.floor();
            let fx = sx - x0;
            let fy = sy - y0;
            let (x0, y0) = (x0 as i32, y0 as i32);

            for c in 0..3 {
                let top = at(x0, y0, c) * (1.0 - fx) + at(x0 + 1, y0, c) * fx;
                let bottom = at(x0, y0 + 1, c) * (1.0 - fx) + at(x0 + 1, y0 + 1, c) * fx;
                out[(v * size + u) * 3 + c] = top * (1.0 - fy) + bottom * fy;
            }
        }
    }
    out
}

/// Bilinear resize of tightly packed RGB8 into f32 RGB.
fn resize_bilinear(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize) -> Vec<f32> {
    let mut out = vec![0f32; dw * dh * 3];
    let xr = sw as f32 / dw as f32;
    let yr = sh as f32 / dh as f32;
    for y in 0..dh {
        let fy = ((y as f32 + 0.5) * yr - 0.5).max(0.0);
        let y0 = (fy as usize).min(sh - 1);
        let y1 = (y0 + 1).min(sh - 1);
        let wy = fy - y0 as f32;
        for x in 0..dw {
            let fx = ((x as f32 + 0.5) * xr - 0.5).max(0.0);
            let x0 = (fx as usize).min(sw - 1);
            let x1 = (x0 + 1).min(sw - 1);
            let wx = fx - x0 as f32;
            for c in 0..3 {
                let p = |xx: usize, yy: usize| src[(yy * sw + xx) * 3 + c] as f32;
                let top = p(x0, y0) * (1.0 - wx) + p(x1, y0) * wx;
                let bottom = p(x0, y1) * (1.0 - wx) + p(x1, y1) * wx;
                out[(y * dw + x) * 3 + c] = top * (1.0 - wy) + bottom * wy;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn similarity_maps_the_template_onto_itself_as_identity() {
        let m = similarity(&TEMPLATE, &TEMPLATE);
        assert!((m[0][0] - 1.0).abs() < 1e-4);
        assert!(m[0][1].abs() < 1e-4);
        assert!(m[0][2].abs() < 1e-3);
        assert!((m[1][1] - 1.0).abs() < 1e-4);
    }

    #[test]
    fn similarity_recovers_a_scale_and_shift() {
        let mut src = TEMPLATE;
        for p in src.iter_mut() {
            p[0] = p[0] * 2.0 + 10.0;
            p[1] = p[1] * 2.0 + 5.0;
        }
        let m = similarity(&src, &TEMPLATE);
        assert!((m[0][0] - 0.5).abs() < 1e-4, "{m:?}");
        // A source point must land on its template point.
        let x = m[0][0] * src[0][0] + m[0][1] * src[0][1] + m[0][2];
        let y = m[1][0] * src[0][0] + m[1][1] * src[0][1] + m[1][2];
        assert!((x - TEMPLATE[0][0]).abs() < 1e-2 && (y - TEMPLATE[0][1]).abs() < 1e-2);
    }

    #[test]
    fn overlapping_boxes_are_suppressed() {
        let a = Detection {
            bbox: [0.0, 0.0, 10.0, 10.0],
            score: 0.9,
            kps: [[0.0; 2]; 5],
        };
        let b = Detection {
            bbox: [1.0, 1.0, 10.0, 10.0],
            score: 0.8,
            kps: [[0.0; 2]; 5],
        };
        let c = Detection {
            bbox: [50.0, 50.0, 60.0, 60.0],
            score: 0.7,
            kps: [[0.0; 2]; 5],
        };
        assert_eq!(nms(vec![a, b, c]).len(), 2);
    }
}
