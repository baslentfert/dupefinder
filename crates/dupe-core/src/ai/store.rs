//! What the index remembers about each photo, on disk and in memory.
//!
//! One record per photo holds its CLIP vector and its faces. Vectors are
//! stored as 16-bit floats: that halves the size (about 1 KiB per photo and
//! another 1 KiB per face) and costs nothing measurable in ranking quality.
//!
//! The whole library is loaded into memory for searching. A brute-force dot
//! product across a hundred thousand 512-number vectors is a few tens of
//! milliseconds, which is why there is no vector database here.

use std::path::{Path, PathBuf};

use half::f16;
use parking_lot::Mutex;
use rayon::prelude::*;
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use serde::Serialize;

use super::clip::DIM;
use super::faces::EMBED_DIM;
use crate::error::{Error, Result};
use crate::model::CacheKey;

const PHOTOS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("photos_v1");
const VERSION: u8 = 1;
const NO_DATE: i64 = i64::MIN;

#[derive(Debug, Clone)]
pub struct StoredFace {
    pub bbox: [f32; 4],
    pub score: f32,
    pub age: u8,
    pub embedding: Vec<f16>,
}

#[derive(Debug, Clone)]
pub struct PhotoRecord {
    pub path: PathBuf,
    pub taken_at: Option<i64>,
    /// `None` until the search model has seen the photo.
    pub clip: Option<Vec<f16>>,
    /// `None` until faces were looked for. `Some(empty)` means "looked, none
    /// found", which must not be retried on every run.
    pub faces: Option<Vec<StoredFace>>,
}

impl PhotoRecord {
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(64 + DIM * 2);
        out.push(VERSION);

        let path = self.path.to_string_lossy();
        out.extend_from_slice(&(path.len() as u32).to_le_bytes());
        out.extend_from_slice(path.as_bytes());
        out.extend_from_slice(&self.taken_at.unwrap_or(NO_DATE).to_le_bytes());

        match &self.clip {
            Some(v) if v.len() == DIM => {
                out.push(1);
                for x in v {
                    out.extend_from_slice(&x.to_bits().to_le_bytes());
                }
            }
            _ => out.push(0),
        }

        match &self.faces {
            None => out.push(0),
            Some(faces) => {
                out.push(1);
                out.push(faces.len().min(255) as u8);
                for face in faces.iter().take(255) {
                    for v in face.bbox {
                        out.extend_from_slice(&v.to_le_bytes());
                    }
                    out.extend_from_slice(&face.score.to_le_bytes());
                    out.push(face.age);
                    for x in &face.embedding {
                        out.extend_from_slice(&x.to_bits().to_le_bytes());
                    }
                }
            }
        }
        out
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let mut r = Reader { bytes, at: 0 };
        if r.u8()? != VERSION {
            return None;
        }
        let len = r.u32()? as usize;
        let path = PathBuf::from(String::from_utf8(r.take(len)?.to_vec()).ok()?);
        let taken = r.i64()?;

        let clip = if r.u8()? == 1 {
            Some(r.f16s(DIM)?)
        } else {
            None
        };

        let faces = if r.u8()? == 1 {
            let count = r.u8()? as usize;
            let mut faces = Vec::with_capacity(count);
            for _ in 0..count {
                let bbox = [r.f32()?, r.f32()?, r.f32()?, r.f32()?];
                let score = r.f32()?;
                let age = r.u8()?;
                let embedding = r.f16s(EMBED_DIM)?;
                faces.push(StoredFace {
                    bbox,
                    score,
                    age,
                    embedding,
                });
            }
            Some(faces)
        } else {
            None
        };

        Some(Self {
            path,
            taken_at: (taken != NO_DATE).then_some(taken),
            clip,
            faces,
        })
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        let slice = self.bytes.get(self.at..self.at + n)?;
        self.at += n;
        Some(slice)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn i64(&mut self) -> Option<i64> {
        Some(i64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn f32(&mut self) -> Option<f32> {
        Some(f32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn f16s(&mut self, n: usize) -> Option<Vec<f16>> {
        let raw = self.take(n * 2)?;
        Some(
            raw.chunks_exact(2)
                .map(|c| f16::from_bits(u16::from_le_bytes([c[0], c[1]])))
                .collect(),
        )
    }
}

pub(crate) fn key_bytes(key: &CacheKey) -> [u8; 40] {
    let mut out = [0u8; 40];
    out[0..8].copy_from_slice(&key.id.volume.to_le_bytes());
    out[8..24].copy_from_slice(&key.id.index.to_le_bytes());
    out[24..32].copy_from_slice(&key.size.to_le_bytes());
    out[32..40].copy_from_slice(&key.mtime.to_le_bytes());
    out
}

/// The on-disk half. Separate from the hash cache so deleting one never costs
/// the other.
pub struct IndexStore {
    db: Database,
    pending: Mutex<Vec<([u8; 40], Vec<u8>)>>,
}

const FLUSH_AT: usize = 256;

impl IndexStore {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let db = Database::create(path).map_err(|e| Error::Cache(e.to_string()))?;
        Ok(Self {
            db,
            pending: Mutex::new(Vec::new()),
        })
    }

    pub fn get(&self, key: &CacheKey) -> Option<PhotoRecord> {
        let txn = self.db.begin_read().ok()?;
        let table = txn.open_table(PHOTOS).ok()?;
        let value = table.get(&key_bytes(key)[..]).ok()??;
        PhotoRecord::decode(value.value())
    }

    pub fn put(&self, key: &CacheKey, record: &PhotoRecord) {
        let mut pending = self.pending.lock();
        pending.push((key_bytes(key), record.encode()));
        if pending.len() >= FLUSH_AT {
            let batch = std::mem::take(&mut *pending);
            drop(pending);
            self.write(batch);
        }
    }

    pub fn flush(&self) {
        let batch = std::mem::take(&mut *self.pending.lock());
        if !batch.is_empty() {
            self.write(batch);
        }
    }

    fn write(&self, batch: Vec<([u8; 40], Vec<u8>)>) {
        let Ok(txn) = self.db.begin_write() else {
            return;
        };
        {
            let Ok(mut table) = txn.open_table(PHOTOS) else {
                return;
            };
            for (key, value) in &batch {
                let _ = table.insert(&key[..], &value[..]);
            }
        }
        let _ = txn.commit();
    }

    /// Drop records for files under `roots` that are no longer there.
    pub fn prune(&self, roots: &[PathBuf], keep: &std::collections::HashSet<[u8; 40]>) -> usize {
        self.flush();
        let mut doomed: Vec<[u8; 40]> = Vec::new();
        if let Ok(txn) = self.db.begin_read() {
            if let Ok(table) = txn.open_table(PHOTOS) {
                if let Ok(iter) = table.iter() {
                    for item in iter.flatten() {
                        let Ok(key) = <[u8; 40]>::try_from(item.0.value()) else {
                            continue;
                        };
                        if keep.contains(&key) {
                            continue;
                        }
                        let Some(record) = PhotoRecord::decode(item.1.value()) else {
                            doomed.push(key);
                            continue;
                        };
                        if roots.iter().any(|r| record.path.starts_with(r)) {
                            doomed.push(key);
                        }
                    }
                }
            }
        }
        if doomed.is_empty() {
            return 0;
        }
        if let Ok(txn) = self.db.begin_write() {
            if let Ok(mut table) = txn.open_table(PHOTOS) {
                for key in &doomed {
                    let _ = table.remove(&key[..]);
                }
            }
            let _ = txn.commit();
        }
        doomed.len()
    }

    pub fn clear(&self) {
        self.pending.lock().clear();
        if let Ok(txn) = self.db.begin_write() {
            let _ = txn.delete_table(PHOTOS);
            let _ = txn.commit();
        }
    }

    pub fn load_all(&self) -> Library {
        self.flush();
        let mut records = Vec::new();
        if let Ok(txn) = self.db.begin_read() {
            if let Ok(table) = txn.open_table(PHOTOS) {
                if let Ok(iter) = table.iter() {
                    for item in iter.flatten() {
                        if let Some(record) = PhotoRecord::decode(item.1.value()) {
                            records.push(record);
                        }
                    }
                }
            }
        }
        Library { records }
    }
}

impl Drop for IndexStore {
    fn drop(&mut self) {
        self.flush();
    }
}

/// The searchable, in-memory view of the index.
#[derive(Default)]
pub struct Library {
    pub records: Vec<PhotoRecord>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryStats {
    pub photos: usize,
    pub with_search: usize,
    pub with_faces: usize,
    pub faces: usize,
}

#[derive(Debug, Clone, Default)]
pub struct SearchQuery {
    /// Embedding of the search phrase.
    pub text: Option<[f32; DIM]>,
    pub min_age: Option<u8>,
    pub max_age: Option<u8>,
    /// Keep only photos with at least this many faces.
    pub min_faces: Option<u8>,
    /// Keep only photos with at most this many faces (0 = no people).
    pub max_faces: Option<u8>,
    /// Keep only photos containing someone who looks like this face.
    pub person: Option<Vec<f32>>,
    pub taken_from: Option<i64>,
    pub taken_to: Option<i64>,
    pub offset: usize,
    pub limit: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HitFace {
    pub bbox: [f32; 4],
    pub age: u8,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Hit {
    pub path: PathBuf,
    /// Cosine similarity to the phrase, or to the reference face; 0 when the
    /// ranking is by date.
    pub score: f32,
    pub taken_at: Option<i64>,
    pub faces: Vec<HitFace>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchPage {
    pub hits: Vec<Hit>,
    pub total: usize,
}

/// Faces below this detector confidence are not trusted for age or identity.
pub const TRUSTED_FACE: f32 = 0.6;
/// Cosine similarity at which two face fingerprints count as the same person.
pub const SAME_PERSON: f32 = 0.40;

pub fn dot(a: &[f32], b: &[f16]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y.to_f32()).sum()
}

impl Library {
    pub fn stats(&self) -> LibraryStats {
        LibraryStats {
            photos: self.records.len(),
            with_search: self.records.iter().filter(|r| r.clip.is_some()).count(),
            with_faces: self.records.iter().filter(|r| r.faces.is_some()).count(),
            faces: self
                .records
                .iter()
                .map(|r| r.faces.as_ref().map_or(0, |f| f.len()))
                .sum(),
        }
    }

    pub fn search(&self, q: &SearchQuery) -> SearchPage {
        let wants_faces = q.min_age.is_some()
            || q.max_age.is_some()
            || q.min_faces.is_some()
            || q.max_faces.is_some()
            || q.person.is_some();

        let mut scored: Vec<(usize, f32)> = self
            .records
            .par_iter()
            .enumerate()
            .filter_map(|(i, record)| {
                if let Some(from) = q.taken_from {
                    if record.taken_at.is_none_or(|t| t < from) {
                        return None;
                    }
                }
                if let Some(to) = q.taken_to {
                    if record.taken_at.is_none_or(|t| t > to) {
                        return None;
                    }
                }

                let mut score = 0.0;

                if wants_faces {
                    // Photos nobody has looked at for faces cannot be judged.
                    let faces = record.faces.as_ref()?;
                    let trusted: Vec<&StoredFace> =
                        faces.iter().filter(|f| f.score >= TRUSTED_FACE).collect();

                    if q.min_faces.is_some_and(|n| (trusted.len() as u8) < n) {
                        return None;
                    }
                    if q.max_faces.is_some_and(|n| trusted.len() as u8 > n) {
                        return None;
                    }
                    if q.min_age.is_some() || q.max_age.is_some() {
                        let lo = q.min_age.unwrap_or(0);
                        let hi = q.max_age.unwrap_or(u8::MAX);
                        if !trusted.iter().any(|f| f.age > 0 && f.age >= lo && f.age <= hi) {
                            return None;
                        }
                    }
                    if let Some(person) = &q.person {
                        let best = trusted
                            .iter()
                            .map(|f| dot(person, &f.embedding))
                            .fold(f32::MIN, f32::max);
                        if best < SAME_PERSON {
                            return None;
                        }
                        score = best;
                    }
                }

                if let Some(text) = &q.text {
                    let clip = record.clip.as_ref()?;
                    score = dot(text, clip);
                }

                Some((i, score))
            })
            .collect();

        if q.text.is_some() || q.person.is_some() {
            scored.sort_by(|a, b| b.1.total_cmp(&a.1));
        } else {
            scored.sort_by_key(|(i, _)| std::cmp::Reverse(self.records[*i].taken_at.unwrap_or(0)));
        }

        let total = scored.len();
        let hits = scored
            .into_iter()
            .skip(q.offset)
            .take(q.limit)
            .map(|(i, score)| {
                let record = &self.records[i];
                Hit {
                    path: record.path.clone(),
                    score,
                    taken_at: record.taken_at,
                    faces: record
                        .faces
                        .iter()
                        .flatten()
                        .filter(|f| f.score >= TRUSTED_FACE)
                        .map(|f| HitFace {
                            bbox: f.bbox,
                            age: f.age,
                        })
                        .collect(),
                }
            })
            .collect();

        SearchPage { hits, total }
    }

    /// Group faces that look like the same person.
    ///
    /// A greedy pass: faces are taken best-first, and each joins the nearest
    /// existing person if it is close enough, otherwise starts a new one. It
    /// is not as accurate as a proper clustering algorithm, but it is linear
    /// in the number of faces and never needs the full pairwise matrix.
    pub fn people(&self, min_photos: usize) -> Vec<Person> {
        struct Ref {
            record: usize,
            face: usize,
            quality: f32,
        }

        let mut faces: Vec<Ref> = Vec::new();
        for (r, record) in self.records.iter().enumerate() {
            for (f, face) in record.faces.iter().flatten().enumerate() {
                let size = (face.bbox[2] - face.bbox[0]).min(face.bbox[3] - face.bbox[1]);
                if face.score >= 0.7 && size >= 0.04 {
                    faces.push(Ref {
                        record: r,
                        face: f,
                        quality: face.score * size,
                    });
                }
            }
        }
        faces.sort_by(|a, b| b.quality.total_cmp(&a.quality));

        struct Cluster {
            centroid: Vec<f32>,
            members: Vec<(usize, usize)>,
        }
        let mut clusters: Vec<Cluster> = Vec::new();

        for face in &faces {
            let embedding = &self.records[face.record].faces.as_ref().unwrap()[face.face].embedding;
            let vector: Vec<f32> = embedding.iter().map(|x| x.to_f32()).collect();

            let best = if clusters.len() > 1024 {
                clusters
                    .par_iter()
                    .enumerate()
                    .map(|(i, c)| (i, dot_f32(&vector, &c.centroid)))
                    .reduce(|| (usize::MAX, f32::MIN), |a, b| if b.1 > a.1 { b } else { a })
            } else {
                clusters
                    .iter()
                    .enumerate()
                    .map(|(i, c)| (i, dot_f32(&vector, &c.centroid)))
                    .fold((usize::MAX, f32::MIN), |a, b| if b.1 > a.1 { b } else { a })
            };

            if best.0 != usize::MAX && best.1 >= SAME_PERSON {
                let c = &mut clusters[best.0];
                let n = c.members.len() as f32;
                // Running mean, kept at unit length so dot = cosine.
                for (m, v) in c.centroid.iter_mut().zip(&vector) {
                    *m = (*m * n + v) / (n + 1.0);
                }
                super::clip::normalise(&mut c.centroid);
                c.members.push((face.record, face.face));
            } else {
                clusters.push(Cluster {
                    centroid: vector,
                    members: vec![(face.record, face.face)],
                });
            }
        }

        let mut people: Vec<Person> = clusters
            .into_iter()
            .filter_map(|c| {
                let photos: std::collections::HashSet<usize> =
                    c.members.iter().map(|m| m.0).collect();
                if photos.len() < min_photos {
                    return None;
                }

                let mut ages: Vec<u8> = c
                    .members
                    .iter()
                    .map(|&(r, f)| self.records[r].faces.as_ref().unwrap()[f].age)
                    .filter(|&a| a > 0)
                    .collect();
                ages.sort_unstable();

                // Members are in quality order, so the first is the best shot.
                let (rr, rf) = c.members[0];
                let rep = &self.records[rr];
                let rep_face = &rep.faces.as_ref().unwrap()[rf];

                Some(Person {
                    photos: photos.len(),
                    faces: c.members.len(),
                    typical_age: ages.get(ages.len() / 2).copied(),
                    path: rep.path.clone(),
                    bbox: rep_face.bbox,
                    embedding: c.centroid,
                })
            })
            .collect();

        people.sort_by_key(|p| std::cmp::Reverse(p.photos));
        people
    }
}

fn dot_f32(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// Someone who appears in several photos.
#[derive(Debug, Clone)]
pub struct Person {
    pub photos: usize,
    pub faces: usize,
    pub typical_age: Option<u8>,
    /// The best photo of this person, and where their face is in it.
    pub path: PathBuf,
    pub bbox: [f32; 4],
    /// Average fingerprint, usable as `SearchQuery::person`.
    pub embedding: Vec<f32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(seed: usize, n: usize) -> Vec<f16> {
        let mut v: Vec<f32> = (0..n).map(|i| ((i * seed) % 7) as f32 - 3.0).collect();
        super::super::clip::normalise(&mut v);
        v.into_iter().map(f16::from_f32).collect()
    }

    #[test]
    fn a_record_survives_encoding() {
        let record = PhotoRecord {
            path: PathBuf::from(r"C:\fotos\a b.jpg"),
            taken_at: Some(1_700_000_000),
            clip: Some(unit(3, DIM)),
            faces: Some(vec![StoredFace {
                bbox: [0.1, 0.2, 0.3, 0.4],
                score: 0.9,
                age: 34,
                embedding: unit(5, EMBED_DIM),
            }]),
        };
        let back = PhotoRecord::decode(&record.encode()).unwrap();
        assert_eq!(back.path, record.path);
        assert_eq!(back.taken_at, record.taken_at);
        assert_eq!(back.clip, record.clip);
        let face = &back.faces.unwrap()[0];
        assert_eq!(face.age, 34);
        assert_eq!(face.bbox, [0.1, 0.2, 0.3, 0.4]);
    }

    #[test]
    fn photos_not_yet_analysed_are_distinct_from_photos_with_no_faces() {
        let looked = PhotoRecord {
            path: "a".into(),
            taken_at: None,
            clip: None,
            faces: Some(vec![]),
        };
        let not_looked = PhotoRecord {
            faces: None,
            ..looked.clone()
        };
        assert!(PhotoRecord::decode(&looked.encode()).unwrap().faces.is_some());
        assert!(PhotoRecord::decode(&not_looked.encode()).unwrap().faces.is_none());
    }

    #[test]
    fn age_filter_needs_a_trusted_face_in_range() {
        let face = |age, score| StoredFace {
            bbox: [0.0, 0.0, 0.5, 0.5],
            score,
            age,
            embedding: unit(2, EMBED_DIM),
        };
        let lib = Library {
            records: vec![
                PhotoRecord {
                    path: "child".into(),
                    taken_at: None,
                    clip: None,
                    faces: Some(vec![face(6, 0.9)]),
                },
                PhotoRecord {
                    path: "adult".into(),
                    taken_at: None,
                    clip: None,
                    faces: Some(vec![face(40, 0.9)]),
                },
                PhotoRecord {
                    path: "blurry-child".into(),
                    taken_at: None,
                    clip: None,
                    faces: Some(vec![face(6, 0.3)]),
                },
            ],
        };
        let page = lib.search(&SearchQuery {
            min_age: Some(3),
            max_age: Some(10),
            limit: 10,
            ..Default::default()
        });
        assert_eq!(page.total, 1);
        assert_eq!(page.hits[0].path, PathBuf::from("child"));
    }
}
