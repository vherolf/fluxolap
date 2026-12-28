//! Saves running while the database is used: a write during a save leaves the
//! database dirty, unload keeps a database somebody holds, and two first loads
//! share one copy. (The consistent snapshot, `consistent_snapshot`, has no test
//! here: the gap it closes is too short for a thread to hit reliably.)

use fluxolap_domain::cube::CUBE_TYPE_NORMAL;
use fluxolap_domain::database::DB_TYPE_NORMAL;
use fluxolap_domain::dimension::DIM_TYPE_NORMAL;
use fluxolap_domain::{CubeId, DatabaseId, DimensionId, ElementId};
use fluxolap_engine::{AppState, LoadedDatabase, DATABASE_IN_USE};
use fluxolap_storage::CellValue;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Barrier};

fn temp_dir(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    std::env::temp_dir().join(format!("fluxolap_engine_test_{label}_{}_{nanos}", std::process::id()))
}

struct Db {
    id: DatabaseId,
    dim: DimensionId,
    cube: CubeId,
}

/// A database with a 2-dimension cube: `leaves` x `leaves` leaf cells (enough to make a save take a while), dirty.
fn build(state: &AppState, name: &str, leaves: usize) -> Db {
    let id = state.databases.write().unwrap().create(name, DB_TYPE_NORMAL).unwrap();
    state.insert_new_loaded(id);
    let loaded = state.resolve_loaded(&state.databases.read().unwrap(), id).unwrap();
    let (dim, other, cube, a, b) = {
        let mut dimensions = loaded.dimensions.write().unwrap();
        let dim = dimensions.create(id, "D", DIM_TYPE_NORMAL).unwrap();
        let other = dimensions.create(id, "E", DIM_TYPE_NORMAL).unwrap();
        let a: Vec<ElementId> = (0..leaves).map(|i| dimensions.get_mut(dim).unwrap().create_element(&format!("D{i}"), 1).unwrap()).collect();
        let b: Vec<ElementId> = (0..leaves).map(|i| dimensions.get_mut(other).unwrap().create_element(&format!("E{i}"), 1).unwrap()).collect();
        let cube = loaded.cubes.write().unwrap().create(id, "C", vec![dim, other], CUBE_TYPE_NORMAL).unwrap();
        loaded.storage.cube_created(cube, 2);
        (dim, other, cube, a, b)
    };
    let _ = other;
    let cells: Vec<(Vec<ElementId>, CellValue)> = a.iter().flat_map(|&x| b.iter().map(move |&y| (vec![x, y], CellValue::Numeric(1.0)))).collect();
    loaded.storage.record_and_set_many(cube, cells);
    loaded.mark_dirty();
    Db { id, dim, cube }
}

fn loaded(state: &AppState, id: DatabaseId) -> Arc<LoadedDatabase> {
    state.resolve_loaded(&state.databases.read().unwrap(), id).unwrap()
}

fn saving_file_exists(dir: &Path) -> bool {
    std::fs::read_dir(dir).unwrap().flatten().any(|e| e.file_name().to_string_lossy().ends_with(".saving"))
}

/// A write made while the file is being written (after the snapshot) is not in
/// that file, so the database must stay dirty for the next save.
#[test]
fn a_write_during_a_save_leaves_the_database_dirty() {
    let dir = temp_dir("race_dirty");
    let state = Arc::new(AppState::load_from_dir(&dir).unwrap());
    let db = build(&state, "Big", 600);
    let e0 = loaded(&state, db.id).dimensions.read().unwrap().get(db.dim).unwrap().find_element_by_name("D0").unwrap();
    let cube_other = loaded(&state, db.id).cubes.read().unwrap().get(db.cube).unwrap().dimensions[1];
    let f0 = loaded(&state, db.id).dimensions.read().unwrap().get(cube_other).unwrap().find_element_by_name("E0").unwrap();

    let writer = {
        let (state, dir, id, cube) = (state.clone(), dir.clone(), db.id, db.cube);
        std::thread::spawn(move || {
            // the snapshot is taken once the temporary file appears
            while !saving_file_exists(&dir) {
                std::hint::spin_loop();
            }
            let loaded = state.resolve_loaded(&state.databases.read().unwrap(), id).unwrap();
            loaded.storage.record_and_set(cube, vec![e0, f0], CellValue::Numeric(7.0));
            loaded.mark_dirty();
        })
    };
    state.save_if_dirty(db.id).unwrap();
    writer.join().unwrap();

    let in_file = {
        let path = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).find(|p| p.file_name().unwrap().to_string_lossy().starts_with("db-")).unwrap();
        let (_snapshot, storage) = AppState::load_snapshot_from_path(&path).unwrap();
        fluxolap_storage::Storage::from_snapshot(storage).get(db.cube, &[e0, f0])
    };
    let dirty = loaded(&state, db.id).dirty.load(Ordering::Acquire);
    assert!(dirty || in_file == Some(CellValue::Numeric(7.0)), "the write is neither in the file ({in_file:?}) nor marked dirty");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unload_keeps_a_database_that_somebody_holds() {
    let dir = temp_dir("race_unload");
    let state = AppState::load_from_dir(&dir).unwrap();
    let db = build(&state, "Held", 5);
    let held = loaded(&state, db.id);

    assert!(!state.check_unload(db.id, 0).unwrap(), "idle unload leaves it loaded");
    assert!(state.is_loaded(db.id));
    assert_eq!(state.unload(db.id).unwrap_err().to_string(), DATABASE_IN_USE);
    assert!(state.is_loaded(db.id));
    assert!(!held.dirty.load(Ordering::Acquire), "it was saved all the same");

    drop(held);
    assert!(state.check_unload(db.id, 0).unwrap());
    assert!(!state.is_loaded(db.id));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn two_first_loads_share_one_copy() {
    let dir = temp_dir("race_load");
    let state = Arc::new(AppState::load_from_dir(&dir).unwrap());
    let db = build(&state, "Shared", 50);
    state.unload(db.id).unwrap();

    for _ in 0..20 {
        let barrier = Arc::new(Barrier::new(8));
        let copies: Vec<Arc<LoadedDatabase>> = (0..8)
            .map(|_| {
                let (state, barrier, id) = (state.clone(), barrier.clone(), db.id);
                std::thread::spawn(move || {
                    barrier.wait();
                    state.resolve_loaded(&state.databases.read().unwrap(), id).unwrap()
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|t| t.join().unwrap())
            .collect();
        let registered = loaded(&state, db.id);
        assert!(copies.iter().all(|c| Arc::ptr_eq(c, &registered)), "every caller got the registered copy");
        drop(copies);
        drop(registered);
        state.unload(db.id).unwrap();
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A save that was still writing used to put the file of a database deleted meanwhile back, and a rebuilt registry the
/// database with it.
#[test]
fn a_database_deleted_during_its_save_leaves_no_file() {
    let dir = temp_dir("race_delete");
    let state = Arc::new(AppState::load_from_dir(&dir).unwrap());
    let db = build(&state, "Gone", 600);
    let wire_id = state.databases.read().unwrap().get(db.id).unwrap().wire_id;
    let saving = {
        let (state, id) = (state.clone(), db.id);
        std::thread::spawn(move || state.save_if_dirty(id).map_err(|e| e.to_string()))
    };
    while !saving_file_exists(&dir) && !saving.is_finished() {
        std::hint::spin_loop();
    }
    state.databases.write().unwrap().destroy(db.id).unwrap();
    state.forget(db.id, wire_id);
    saving.join().unwrap().unwrap();
    let files: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name()).filter(|n| n != "registry.bin.zst").collect();
    assert!(files.is_empty(), "{files:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}
