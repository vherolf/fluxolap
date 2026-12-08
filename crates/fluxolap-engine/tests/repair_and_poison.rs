//! A database loaded from a file written before 2026-10-29 that holds cells of
//! deleted elements is repaired (the cells removed, the database dirty so the
//! next save keeps it and writes the "cells checked" flag), a file with the
//! flag is not scanned again, and a lock poisoned by a panic doesn't make the
//! database unusable.

use fluxolap_domain::cube::CUBE_TYPE_NORMAL;
use fluxolap_domain::database::DB_TYPE_NORMAL;
use fluxolap_domain::dimension::DIM_TYPE_NORMAL;
use fluxolap_domain::{CubeId, DatabaseId, ElementId};
use fluxolap_engine::AppState;
use fluxolap_storage::CellValue;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;

fn temp_dir(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    std::env::temp_dir().join(format!("fluxolap_engine_test_{label}_{}_{nanos}", std::process::id()))
}

/// Database "T": dimension "D" (A, B), cube "C" over it with A = 1 and B = 2.
fn build(state: &AppState) -> (DatabaseId, CubeId, ElementId, ElementId) {
    let id = state.databases.write().unwrap().create("T", DB_TYPE_NORMAL).unwrap();
    state.insert_new_loaded(id);
    let loaded = state.resolve_loaded(&state.databases.read().unwrap(), id).unwrap();
    let dim = loaded.dimensions.write().unwrap().create(id, "D", DIM_TYPE_NORMAL).unwrap();
    let (a, b) = {
        let mut dims = loaded.dimensions.write().unwrap();
        let d = dims.get_mut(dim).unwrap();
        (d.create_element("A", 1).unwrap(), d.create_element("B", 1).unwrap())
    };
    let cube = loaded.cubes.write().unwrap().create(id, "C", vec![dim], CUBE_TYPE_NORMAL).unwrap();
    loaded.storage.cube_created(cube, 1);
    loaded.storage.record_and_set(cube, vec![a], CellValue::Numeric(1.0));
    loaded.storage.record_and_set(cube, vec![b], CellValue::Numeric(2.0));
    loaded.mark_dirty();
    (id, cube, a, b)
}

/// Turns the database file into one written before 2026-10-29: without the
/// trailing format flags (a bincode `u32`, the last 4 bytes).
fn strip_flags_section(dir: &std::path::Path) {
    let path = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.path()).find(|p| p.file_name().unwrap().to_string_lossy().starts_with("db-")).unwrap();
    let bytes = zstd::decode_all(std::fs::File::open(&path).unwrap()).unwrap();
    assert_eq!(u32::from_le_bytes(bytes[bytes.len() - 4..].try_into().unwrap()), 1, "the flags section is last");
    std::fs::write(&path, zstd::encode_all(&bytes[..bytes.len() - 4], 0).unwrap()).unwrap();
}

#[test]
fn cells_of_deleted_elements_are_removed_at_load() {
    let dir = temp_dir("repair_orphans");
    let state = AppState::load_from_dir(&dir).unwrap();
    let (id, cube, a, b) = build(&state);
    {
        // a delete as before 2026-10-29: the element goes, its cell stays
        let loaded = state.resolve_loaded(&state.databases.read().unwrap(), id).unwrap();
        let dim = loaded.cubes.read().unwrap().get(cube).unwrap().dimensions[0];
        loaded.dimensions.write().unwrap().get_mut(dim).unwrap().destroy_elements(&[b]).unwrap();
        assert_eq!(loaded.storage.filled_count(cube), 2);
    }
    state.save_all().unwrap();
    drop(state);
    strip_flags_section(&dir);

    let state = AppState::load_from_dir(&dir).unwrap();
    let id = state.databases.read().unwrap().find_by_name("T").unwrap();
    let loaded = state.resolve_loaded(&state.databases.read().unwrap(), id).unwrap();
    let cube = loaded.cubes.read().unwrap().find_by_name(id, "C").unwrap();
    assert_eq!(loaded.storage.filled_count(cube), 1, "B's cell is gone");
    assert_eq!(loaded.storage.get(cube, &[a]), Some(CellValue::Numeric(1.0)));
    assert!(loaded.dirty.load(Ordering::Acquire), "the repair is saved with the next save");
    drop(loaded);
    state.save_all().unwrap();
    drop(state);

    // saved with the flag now: the next load doesn't scan, and the database stays clean
    let state = AppState::load_from_dir(&dir).unwrap();
    let loaded = state.resolve_loaded(&state.databases.read().unwrap(), id).unwrap();
    assert!(!loaded.dirty.load(Ordering::Acquire), "a checked file is loaded as it is");
    assert_eq!(loaded.storage.filled_count(cube), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_lock_poisoned_by_a_panic_leaves_the_database_usable() {
    let dir = temp_dir("poison");
    let state = Arc::new(AppState::load_from_dir(&dir).unwrap());
    let (id, cube, a, _b) = build(&state);
    let loaded = state.resolve_loaded(&state.databases.read().unwrap(), id).unwrap();
    let poisoner = {
        let loaded = loaded.clone();
        std::thread::spawn(move || {
            let _dims = loaded.dimensions.write().unwrap();
            let _cubes = loaded.cubes.write().unwrap();
            panic!("a bug while both locks are held");
        })
    };
    assert!(poisoner.join().is_err());
    assert!(loaded.dimensions.is_poisoned() && loaded.cubes.is_poisoned());
    drop(loaded);

    state.save_if_dirty(id).unwrap();
    state.unload(id).unwrap();
    let loaded = state.resolve_loaded(&state.databases.read().unwrap(), id).unwrap();
    assert_eq!(loaded.storage.get(cube, &[a]), Some(CellValue::Numeric(1.0)));
    let _ = std::fs::remove_dir_all(&dir);
}
