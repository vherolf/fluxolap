//! A registry rebuilt from the database files (it was missing or unreadable) gives the databases new ids; their tables are
//! retargeted to them at load, so the databases keep their dimensions and cubes. Before, they looked empty: the tables kept
//! the id of the registry that wrote the file, and every lookup filters by the database's id.

use fluxolap_domain::cube::CUBE_TYPE_NORMAL;
use fluxolap_domain::database::DB_TYPE_NORMAL;
use fluxolap_domain::dimension::DIM_TYPE_NORMAL;
use fluxolap_engine::AppState;
use fluxolap_storage::CellValue;

#[test]
fn a_database_keeps_its_structure_after_the_registry_was_rebuilt() {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let dir = std::env::temp_dir().join(format!("fluxolap_engine_test_registry_rebuild_{}_{nanos}", std::process::id()));
    {
        let state = AppState::load_from_dir(&dir).unwrap();
        // a database before it, so the rebuilt registry hands out a different id
        for name in ["First", "Shop"] {
            let id = state.databases.write().unwrap().create(name, DB_TYPE_NORMAL).unwrap();
            state.insert_new_loaded(id);
            let loaded = state.resolve_loaded(&state.databases.read().unwrap(), id).unwrap();
            let dim = loaded.dimensions.write().unwrap().create(id, "D", DIM_TYPE_NORMAL).unwrap();
            let a = loaded.dimensions.write().unwrap().get_mut(dim).unwrap().create_element("A", 1).unwrap();
            let cube = loaded.cubes.write().unwrap().create(id, "C", vec![dim], CUBE_TYPE_NORMAL).unwrap();
            loaded.storage.cube_created(cube, 1);
            loaded.storage.record_and_set(cube, vec![a], CellValue::Numeric(3.0));
            loaded.mark_dirty();
        }
        state.save_all().unwrap();
        let first = state.databases.read().unwrap().find_by_name("First").unwrap();
        state.forget(first, state.databases.read().unwrap().get(first).unwrap().wire_id);
    }
    std::fs::remove_file(dir.join("registry.bin.zst")).unwrap();

    let state = AppState::load_from_dir(&dir).unwrap();
    let id = state.databases.read().unwrap().find_by_name("Shop").unwrap();
    let loaded = state.resolve_loaded(&state.databases.read().unwrap(), id).unwrap();
    assert_eq!(loaded.dimensions.read().unwrap().list_in_database(id).count(), 1, "the dimension is found under the new id");
    let cube = loaded.cubes.read().unwrap().find_by_name(id, "C").expect("the cube is found under the new id");
    let dim = loaded.cubes.read().unwrap().get(cube).unwrap().dimensions[0];
    let a = loaded.dimensions.read().unwrap().get(dim).unwrap().find_element_by_name("A").unwrap();
    assert_eq!(loaded.storage.get(cube, &[a]), Some(CellValue::Numeric(3.0)));
    let _ = std::fs::remove_dir_all(&dir);
}
