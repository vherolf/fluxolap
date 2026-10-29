//! Saves are atomic (a database file is either the old one or the complete
//! new one, through a temporary `.<name>.<pid>-<n>.saving` file renamed over
//! it), a leftover temporary file is never taken for a database file and is
//! removed at the start, and `save_all` saves every other database and the
//! registry when one fails.

use fluxolap_domain::cube::CUBE_TYPE_NORMAL;
use fluxolap_domain::database::DB_TYPE_NORMAL;
use fluxolap_domain::dimension::DIM_TYPE_NORMAL;
use fluxolap_domain::DatabaseId;
use fluxolap_engine::AppState;
use fluxolap_storage::CellValue;
use std::path::{Path, PathBuf};

fn temp_dir(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    std::env::temp_dir().join(format!("fluxolap_engine_test_{label}_{}_{nanos}", std::process::id()))
}

/// A database `name` with one 1-dimension cube "Sales" and the cell "Widget" set to `value`, marked dirty.
fn build(state: &AppState, name: &str, value: f64) -> (DatabaseId, u32) {
    let database_id = state.databases.write().unwrap().create(name, DB_TYPE_NORMAL).unwrap();
    let wire_id = state.databases.read().unwrap().get(database_id).unwrap().wire_id;
    state.insert_new_loaded(database_id);
    let loaded = state.resolve_loaded(&state.databases.read().unwrap(), database_id).unwrap();
    let (cube_id, leaf) = {
        let mut dimensions = loaded.dimensions.write().unwrap();
        let products = dimensions.create(database_id, "Products", DIM_TYPE_NORMAL).unwrap();
        let leaf = dimensions.get_mut(products).unwrap().create_element("Widget", 1).unwrap();
        let cube_id = loaded.cubes.write().unwrap().create(database_id, "Sales", vec![products], CUBE_TYPE_NORMAL).unwrap();
        loaded.storage.cube_created(cube_id, 1);
        (cube_id, leaf)
    };
    loaded.storage.record_and_set(cube_id, vec![leaf], CellValue::Numeric(value));
    loaded.mark_dirty();
    (database_id, wire_id)
}

/// Sets "Widget" in the loaded database and marks it dirty.
fn set(state: &AppState, database_id: DatabaseId, value: f64) {
    let loaded = state.resolve_loaded(&state.databases.read().unwrap(), database_id).unwrap();
    let cube_id = loaded.cubes.read().unwrap().find_by_name(database_id, "Sales").unwrap();
    let dim_id = loaded.cubes.read().unwrap().get(cube_id).unwrap().dimensions[0];
    let leaf = loaded.dimensions.read().unwrap().get(dim_id).unwrap().find_element_by_name("Widget").unwrap();
    loaded.storage.record_and_set(cube_id, vec![leaf], CellValue::Numeric(value));
    loaded.mark_dirty();
}

/// "Widget" of database `name`, read through a fresh `AppState` on `dir` (a restart).
fn read_after_restart(dir: &Path, name: &str) -> Option<CellValue> {
    let state = AppState::load_from_dir(dir).unwrap();
    let databases = state.databases.read().unwrap();
    let database_id = databases.find_by_name(name)?;
    let loaded = state.resolve_loaded(&databases, database_id).unwrap();
    let cube_id = loaded.cubes.read().unwrap().find_by_name(database_id, "Sales").unwrap();
    let dim_id = loaded.cubes.read().unwrap().get(cube_id).unwrap().dimensions[0];
    let leaf = loaded.dimensions.read().unwrap().get(dim_id).unwrap().find_element_by_name("Widget").unwrap();
    loaded.storage.get(cube_id, &[leaf])
}

fn file_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    names
}

#[test]
fn a_save_replaces_the_file_and_leaves_no_temporary_file() {
    let dir = temp_dir("atomic_replace");
    let state = AppState::load_from_dir(&dir).unwrap();
    let (database_id, wire_id) = build(&state, "Shop", 1.0);
    state.save_all().unwrap();
    set(&state, database_id, 2.0);
    state.save_all().unwrap();

    assert_eq!(file_names(&dir), vec![format!("db-{wire_id}-Shop.bin.zst"), "registry.bin.zst".to_string()]);
    assert_eq!(read_after_restart(&dir, "Shop"), Some(CellValue::Numeric(2.0)));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A crash after the temporary file is complete but before the rename leaves a
/// valid file claiming the same `wire_id`: the start must keep using the real one.
#[test]
fn a_leftover_temporary_file_is_not_taken_for_the_database() {
    let dir = temp_dir("atomic_leftover");
    let state = AppState::load_from_dir(&dir).unwrap();
    let (database_id, wire_id) = build(&state, "Shop", 1.0);
    state.save_all().unwrap();
    let real = dir.join(format!("db-{wire_id}-Shop.bin.zst"));
    std::fs::copy(&real, dir.join(format!(".db-{wire_id}-Shop.bin.zst.saving"))).unwrap();
    std::fs::write(dir.join(".registry.bin.zst.saving"), b"cut off").unwrap();
    set(&state, database_id, 2.0);
    state.save_if_dirty(database_id).unwrap();
    drop(state);

    assert_eq!(read_after_restart(&dir, "Shop"), Some(CellValue::Numeric(2.0)), "the stale temporary copy (1.0) must never win");
    assert_eq!(file_names(&dir), vec![format!("db-{wire_id}-Shop.bin.zst"), "registry.bin.zst".to_string()], "leftovers removed at the start");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A crash during a database's first save, before the rename, leaves only the
/// temporary file: the database counts as never saved (the start prunes it, as
/// for any registry entry without a file), not as loaded from that file.
#[test]
fn a_database_with_only_a_temporary_file_counts_as_never_saved() {
    let dir = temp_dir("atomic_first_save");
    let state = AppState::load_from_dir(&dir).unwrap();
    build(&state, "Shop", 1.0);
    let (_fresh, fresh_wire) = build(&state, "Fresh", 5.0);
    state.save_all().unwrap();
    drop(state);
    let real = dir.join(format!("db-{fresh_wire}-Fresh.bin.zst"));
    std::fs::rename(&real, dir.join(format!(".db-{fresh_wire}-Fresh.bin.zst.saving"))).unwrap();

    assert_eq!(read_after_restart(&dir, "Fresh"), None);
    assert_eq!(read_after_restart(&dir, "Shop"), Some(CellValue::Numeric(1.0)));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A save that fails before the rename (here: the directory is read-only, so
/// the temporary file can't be created) leaves the previous file as it was,
/// and the database stays dirty for the next save.
#[cfg(unix)]
#[test]
fn a_failed_save_leaves_the_previous_file_and_the_database_dirty() {
    use std::os::unix::fs::PermissionsExt;
    let dir = temp_dir("atomic_failed");
    let state = AppState::load_from_dir(&dir).unwrap();
    let (database_id, _wire_id) = build(&state, "Shop", 1.0);
    state.save_all().unwrap();
    set(&state, database_id, 2.0);
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    if std::fs::File::create(dir.join("probe")).is_ok() {
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        return; // running as root: a read-only directory doesn't stop the write
    }

    assert!(state.save_if_dirty(database_id).is_err());
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(read_after_restart(&dir, "Shop"), Some(CellValue::Numeric(1.0)));
    let loaded = state.resolve_loaded(&state.databases.read().unwrap(), database_id).unwrap();
    assert!(loaded.dirty.load(std::sync::atomic::Ordering::Acquire), "a failed save keeps the database dirty");
    drop(loaded);
    state.save_if_dirty(database_id).unwrap();
    assert_eq!(read_after_restart(&dir, "Shop"), Some(CellValue::Numeric(2.0)));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn save_all_saves_the_others_and_the_registry_when_one_database_fails() {
    let dir = temp_dir("atomic_save_all");
    let state = AppState::load_from_dir(&dir).unwrap();
    let (_a, a_wire) = build(&state, "Alpha", 1.0);
    build(&state, "Beta", 2.0);
    build(&state, "Gamma", 3.0);
    // Alpha's target is a non-empty directory: its rename fails.
    let blocker = dir.join(format!("db-{a_wire}-Alpha.bin.zst"));
    std::fs::create_dir_all(blocker.join("x")).unwrap();

    let err = state.save_all().expect_err("Alpha can't be saved").to_string();
    assert!(err.contains("database Alpha"), "the error names the database: {err}");
    assert!(!err.contains("Beta") && !err.contains("Gamma"), "{err}");
    drop(state);

    std::fs::remove_dir_all(&blocker).unwrap();
    assert_eq!(read_after_restart(&dir, "Beta"), Some(CellValue::Numeric(2.0)));
    assert_eq!(read_after_restart(&dir, "Gamma"), Some(CellValue::Numeric(3.0)));
    let _ = std::fs::remove_dir_all(&dir);
}
