//! End-to-end check of the photo-search pipeline against real models.
//!
//! ```text
//! cargo run --release -p dupe-core --example ai_probe -- <models-dir> <photo-folder> [query...]
//! ```
//!
//! Indexes the folder into a throw-away database, then runs each query and
//! prints the best matches. Prints file names and numbers only.

use std::path::PathBuf;
use std::time::Instant;

use dupe_core::ai::indexer::{self, IndexJob};
use dupe_core::ai::models::{self, Feature};
use dupe_core::ai::store::{IndexStore, SearchQuery};
use dupe_core::ai::Engine;
use dupe_core::Reporter;

fn main() {
    let mut args = std::env::args().skip(1);
    let models_dir = PathBuf::from(args.next().expect("models dir"));
    let folder = PathBuf::from(args.next().expect("photo folder"));
    let queries: Vec<String> = args.collect();

    for feature in Feature::ALL {
        println!(
            "{feature:?} installed: {}",
            models::is_installed(&models_dir, feature)
        );
    }

    let gpu = std::env::var("PROBE_GPU").is_ok();
    let engine = Engine::new(&models_dir, gpu).expect("engine");
    let db = std::env::temp_dir().join("ai_probe_index.redb");
    let _ = std::fs::remove_file(&db);
    let store = IndexStore::open(&db).expect("store");

    let (reporter, _events) = Reporter::channel();
    let job = IndexJob {
        roots: vec![folder],
        search: true,
        faces: true,
        gpu,
    };

    let started = Instant::now();
    let summary = indexer::run(&engine, &store, &job, &reporter, &|event| {
        if let indexer::IndexEvent::Analysing { done, total, faces, .. } = event {
            eprint!("\r{done}/{total} photos, {faces} faces   ");
        }
    })
    .expect("index");
    eprintln!();
    println!("{summary:#?}");
    println!("indexing took {:?}, gpu in use: {}", started.elapsed(), engine.using_gpu());

    let library = store.load_all();
    println!("{:?}", library.stats());

    let mut ages: Vec<u8> = library
        .records
        .iter()
        .flat_map(|r| r.faces.iter().flatten())
        .filter(|f| f.score >= 0.6)
        .map(|f| f.age)
        .collect();
    ages.sort_unstable();
    println!("ages of trusted faces: {ages:?}");

    for q in queries {
        let t = Instant::now();
        let text = engine.embed_text(&q).expect("embed text");
        let page = library.search(&SearchQuery {
            text: Some(text),
            limit: 5,
            ..Default::default()
        });
        println!("\n\"{q}\"  ({} candidates, {:?})", page.total, t.elapsed());
        for hit in page.hits {
            println!(
                "  {:.3}  {}  faces: {:?}",
                hit.score,
                hit.path.file_name().unwrap().to_string_lossy(),
                hit.faces.iter().map(|f| f.age).collect::<Vec<_>>()
            );
        }
    }

    let people = library.people(2);
    println!("\npeople with 2+ photos: {}", people.len());
    for p in people.iter().take(5) {
        println!("  {} photos, {} faces, typical age {:?}", p.photos, p.faces, p.typical_age);
    }
}
