//! Database/dimension creation with system/attribute
//! auto-provisioning. An API layer creates databases and dimensions
//! through `create_database` / `create_dimension` rather than the bare
//! domain tables, so the system and attribute dimensions and cubes are
//! always set up.

use crate::ops::{map_cube_error, map_database_error, map_dimension_error, map_element_error};
use crate::state::{AppState, LoadedDatabase};
use fluxolap_domain::cube::{Cube, CubeTable, CUBE_TYPE_ATTRIBUTE};
use fluxolap_domain::dimension::{Dimension, DimensionTable, ElementType, DIM_TYPE_ATTRIBUTE, DIM_TYPE_NORMAL, DIM_TYPE_SYSTEM, DIM_TYPE_USER_INFO};
use fluxolap_domain::{CubeId, DatabaseId, DimensionId, DomainError, ElementId};
use fluxolap_error::{ErrorCode, FluxolapError};
use std::collections::HashSet;

/// Name of the database-wide system dimension the engine (and,
/// client-side, the embedded connector's `FluxolapDatabase`)
/// auto-provisions on database creation. Its elements are one per real
/// dimension in the database; metadata utilities (`DimensionMetadataUtil`
/// on the Java side) attach TYPE/INFO/MASTER attribute values directly
/// onto them, exactly like any other dimension's attributes.
pub const SYSTEM_DIMENSION_NAME: &str = "#_DIMENSION_";

/// Auto-provisions `dim_id`'s (named `dim_name`) attribute dimension +
/// cube -- the automatic attribute backing every normal dimension gets,
/// matching the embedded connector's client-side Java equivalent
/// (`FluxolapDatabase.provisionAttributeBacking`).
/// Both entities share the identical name `"#_<dim_name>_"` (distinct
/// namespaces: dimensions vs. cubes, matching the Java client's own
/// naming), and the attribute cube's dimension order is
/// `[attribute, target]` -- the same cell-path convention the Java
/// client's attribute read/write helpers use
/// (`[attributeElementWire, targetElementWire]`).
///
/// A genuine name collision (a dimension or cube already named
/// `"#_<dim_name>_"`) is reported as a normal error via the usual
/// `DuplicateName` mapping, not swallowed -- matches what the Java
/// client would do too.
pub fn provision_attribute_backing(
    dimensions: &mut DimensionTable,
    cubes: &mut CubeTable,
    database_id: DatabaseId,
    dim_id: DimensionId,
    dim_name: &str,
) -> Result<CubeId, FluxolapError> {
    let attr_name = format!("#_{dim_name}_");
    let attr_dim_id = dimensions.create(database_id, &attr_name, DIM_TYPE_ATTRIBUTE).map_err(map_dimension_error)?;
    cubes.create(database_id, &attr_name, vec![attr_dim_id, dim_id], CUBE_TYPE_ATTRIBUTE).map_err(map_cube_error)
}

/// Refuses `dim_name` if the names of a normal dimension's attribute dimension or cube are taken: checked before
/// anything is created or renamed, which would otherwise stop halfway. `except` may have them (a rename's own).
fn check_attribute_names(dimensions: &DimensionTable, cubes: &CubeTable, database_id: DatabaseId, dim_name: &str, except: (Option<DimensionId>, Option<CubeId>)) -> Result<(), FluxolapError> {
    let attr_name = format!("#_{dim_name}_");
    if dimensions.find_by_name(database_id, &attr_name).is_some_and(|id| Some(id) != except.0) {
        return Err(map_dimension_error(DomainError::DuplicateName(attr_name)));
    }
    if cubes.find_by_name(database_id, &attr_name).is_some_and(|id| Some(id) != except.1) {
        return Err(map_cube_error(DomainError::DuplicateName(attr_name)));
    }
    Ok(())
}

/// Removes the cells of `elements` of dimension `dim_id`, matched exactly, from the cubes that use it: for
/// elements that are deleted (attribute cubes included: they hold values at consolidated elements too).
/// Call it with the dimension table's write guard held, so that no write to such an element can follow.
pub fn forget_elements(loaded: &LoadedDatabase, database_id: DatabaseId, dim_id: DimensionId, elements: &HashSet<ElementId>) {
    forget_elements_in(loaded, database_id, dim_id, elements, |_| true);
}

/// Removes the cells of base elements that were given children, `before` being the elements that had some
/// already: a consolidated element's value is the sum of its children, its own cell would only be hidden until it
/// is a base element again. Attribute cubes keep theirs, an attribute belongs to the element itself.
/// Call it like `forget_elements`, after the change. Costs one scan of each cube that uses the
/// dimension, and nothing if no element became consolidated.
pub fn forget_newly_consolidated(loaded: &LoadedDatabase, database_id: DatabaseId, dim_id: DimensionId, dim: &Dimension, before: &HashSet<ElementId>) {
    let new: HashSet<ElementId> = dim.consolidated().difference(before).copied().collect();
    forget_elements_in(loaded, database_id, dim_id, &new, |cube| cube.cube_type != CUBE_TYPE_ATTRIBUTE);
}

fn forget_elements_in(loaded: &LoadedDatabase, database_id: DatabaseId, dim_id: DimensionId, elements: &HashSet<ElementId>, which: impl Fn(&Cube) -> bool) {
    if elements.is_empty() {
        return;
    }
    let cubes = loaded.cubes.read().unwrap_or_else(fluxolap_storage::unpoison);
    for (cube_id, cube) in cubes.list_in_database(database_id).filter(|(_, cube)| which(cube)) {
        for d in (0..cube.dimensions.len()).filter(|&d| cube.dimensions[d] == dim_id) {
            loaded.storage.forget_elements(cube_id, d, elements);
        }
    }
}

/// Adds `dimension_name` as a numeric base element into the
/// always-present system dimension (`SYSTEM_DIMENSION_NAME`) -- mirrors
/// the real server's automatic behavior on dimension creation, and the
/// Java client's `FluxolapDatabase.registerInSystemDimension`. A no-op
/// if the system dimension doesn't exist yet in `dimensions` (can't
/// happen via `create_database`, which always provisions it first, but
/// kept defensive rather than asserting -- same posture as the Java side).
pub fn register_in_system_dimension(dimensions: &mut DimensionTable, database_id: DatabaseId, dimension_name: &str) {
    let Some(system_dim_id) = dimensions.find_by_name(database_id, SYSTEM_DIMENSION_NAME) else { return };
    let Some(system_dim) = dimensions.get_mut(system_dim_id) else { return };
    let _ = system_dim.create_element(dimension_name, ElementType::Numeric as u32);
}

/// Creates the database-wide system dimension (`SYSTEM_DIMENSION_NAME`)
/// -- called once, right after a database is created (see
/// `create_database`). Matches the Java client's
/// `FluxolapDatabase.provisionSystemDimension`. Unlike a user-created
/// normal dimension, this is never itself routed through
/// `register_in_system_dimension` (that would try to add an element for
/// it into itself, which doesn't exist yet) -- it *does* get attribute
/// backing of its own, though, matching the Java side exactly.
///
/// Can only fail if the system dimension (or its own attribute backing)
/// is somehow already present, which cannot happen on a database that
/// was truly just created -- propagated as a real error rather than
/// asserted, purely as defense in depth.
pub fn provision_system_dimension(loaded: &LoadedDatabase, database_id: DatabaseId) -> Result<(), FluxolapError> {
    let mut dimensions = loaded.dimensions.write().unwrap_or_else(fluxolap_storage::unpoison);
    let mut cubes = loaded.cubes.write().unwrap_or_else(fluxolap_storage::unpoison);
    let system_dim_id = dimensions.create(database_id, SYSTEM_DIMENSION_NAME, DIM_TYPE_SYSTEM).map_err(map_dimension_error)?;
    let cube_id = provision_attribute_backing(&mut dimensions, &mut cubes, database_id, system_dim_id, SYSTEM_DIMENSION_NAME)?;
    // Registered with the storage like every other cube (sized to its two dimensions): left to the
    // first write, a cube holding only strings got a partition whose numeric table knew no
    // dimension count, and compacting it made the cube unreadable.
    loaded.storage.cube_created(cube_id, 2);
    Ok(())
}

/// Creates and registers a new database, loads it, provisions its system
/// dimension (unconditionally, regardless of `db_type`, matching
/// `FluxolapConnection.addDatabase`), and persists the registry.
pub fn create_database(state: &AppState, name: &str, db_type: u32) -> Result<DatabaseId, FluxolapError> {
    let mut databases = state.databases.write().unwrap_or_else(fluxolap_storage::unpoison);
    let id = databases.create(name, db_type).map_err(map_database_error)?;
    state.insert_new_loaded(id);
    let loaded = state.resolve_loaded(&databases, id)?;
    drop(databases);
    provision_system_dimension(&loaded, id)?;
    loaded.mark_dirty();
    state.save_registry().map_err(|e| FluxolapError::internal(e.to_string()))?;
    Ok(id)
}

/// Creates a dimension in an already-loaded database, auto-provisioned
/// like the Java client's `FluxolapDatabase.addDimension` does it: a `DIM_TYPE_NORMAL` or
/// `DIM_TYPE_USER_INFO` dimension is registered as an element of the
/// system dimension, plus -- `DIM_TYPE_NORMAL` only -- gets its own
/// attribute dimension/cube. A `DIM_TYPE_SYSTEM`/`DIM_TYPE_ATTRIBUTE`
/// dimension created directly gets neither, avoiding
/// attribute-on-attribute regress.
pub fn create_dimension(loaded: &LoadedDatabase, database_id: DatabaseId, name: &str, dim_type: u32) -> Result<DimensionId, FluxolapError> {
    let mut dimensions = loaded.dimensions.write().unwrap_or_else(fluxolap_storage::unpoison);
    if dim_type == DIM_TYPE_NORMAL && dimensions.find_by_name(database_id, name).is_none() {
        let cubes = loaded.cubes.read().unwrap_or_else(fluxolap_storage::unpoison);
        check_attribute_names(&dimensions, &cubes, database_id, name, (None, None))?;
    }
    let id = dimensions.create(database_id, name, dim_type).map_err(map_dimension_error)?;
    if dim_type == DIM_TYPE_NORMAL || dim_type == DIM_TYPE_USER_INFO {
        if dim_type == DIM_TYPE_NORMAL {
            let mut cubes = loaded.cubes.write().unwrap_or_else(fluxolap_storage::unpoison);
            let cube_id = provision_attribute_backing(&mut dimensions, &mut cubes, database_id, id, name)?;
            loaded.storage.cube_created(cube_id, 2); // see provision_system_dimension
        }
        register_in_system_dimension(&mut dimensions, database_id, name);
    }
    drop(dimensions);
    loaded.mark_dirty();
    Ok(id)
}

/// The attribute dimension/cube pair `provision_attribute_backing` created
/// for `dim_id`, if it's still there: an attribute dimension named
/// `"#_<name>_"` and an attribute cube of the same name over
/// `[attribute, dim_id]`.
fn attribute_backing(dimensions: &DimensionTable, cubes: &CubeTable, database_id: DatabaseId, dim_id: DimensionId, dim_name: &str) -> (Option<DimensionId>, Option<CubeId>) {
    let attr_name = format!("#_{dim_name}_");
    let attr_dim = dimensions.find_by_name(database_id, &attr_name).filter(|&id| dimensions.get(id).is_some_and(|d| d.dim_type == DIM_TYPE_ATTRIBUTE));
    let attr_cube = cubes.find_by_name(database_id, &attr_name).filter(|&id| {
        cubes.get(id).is_some_and(|c| c.cube_type == CUBE_TYPE_ATTRIBUTE && c.dimensions.len() == 2 && c.dimensions[1] == dim_id && Some(c.dimensions[0]) == attr_dim)
    });
    (attr_dim, attr_cube)
}

/// The dimension whose attributes `cube_id` holds, if it is the attribute cube provisioned for one that still
/// exists. Without that cube the dimension would have no attributes and could get none.
fn attribute_cube_of<'a>(dimensions: &'a DimensionTable, cubes: &CubeTable, database_id: DatabaseId, cube_id: CubeId) -> Option<&'a str> {
    let &[_, target] = cubes.get(cube_id)?.dimensions.as_slice() else { return None };
    let name = dimensions.get(target)?.name.as_str();
    (attribute_backing(dimensions, cubes, database_id, target, name).1 == Some(cube_id)).then_some(name)
}

/// Destroys a cube and its cells. Refused with `CUBE_UNDELETABLE` for the
/// attribute cube of a dimension: it goes with the dimension
/// (`destroy_dimension`). Other cubes of type attribute or system are a
/// client's own, the engine makes none, and can be destroyed.
pub fn destroy_cube(loaded: &LoadedDatabase, database_id: DatabaseId, cube_id: CubeId) -> Result<(), FluxolapError> {
    let dimensions = loaded.dimensions.read().unwrap_or_else(fluxolap_storage::unpoison);
    let mut cubes = loaded.cubes.write().unwrap_or_else(fluxolap_storage::unpoison);
    if let Some(name) = attribute_cube_of(&dimensions, &cubes, database_id, cube_id) {
        let message = format!("the cube holds the attributes of dimension '{name}' and is deleted with it");
        return Err(FluxolapError::new(ErrorCode::CUBE_UNDELETABLE, "cube undeletable", message));
    }
    cubes.destroy(cube_id).map_err(map_cube_error)?;
    loaded.storage.cube_destroyed(cube_id);
    drop(cubes);
    loaded.mark_dirty();
    Ok(())
}

/// Renames a cube. Refused with `CUBE_UNRENAMABLE` for the attribute cube of
/// a dimension: it is found by its name, and is renamed with the dimension
/// (`rename_dimension`).
pub fn rename_cube(loaded: &LoadedDatabase, database_id: DatabaseId, cube_id: CubeId, new_name: &str) -> Result<(), FluxolapError> {
    let dimensions = loaded.dimensions.read().unwrap_or_else(fluxolap_storage::unpoison);
    let mut cubes = loaded.cubes.write().unwrap_or_else(fluxolap_storage::unpoison);
    if cubes.get(cube_id).is_some_and(|c| c.name == new_name) {
        return Ok(());
    }
    if let Some(name) = attribute_cube_of(&dimensions, &cubes, database_id, cube_id) {
        let message = format!("the cube holds the attributes of dimension '{name}' and is renamed with it");
        return Err(FluxolapError::new(ErrorCode::CUBE_UNRENAMABLE, "cube unrenamable", message));
    }
    cubes.rename(cube_id, new_name).map_err(map_cube_error)?;
    drop(cubes);
    loaded.mark_dirty();
    Ok(())
}

/// Why a dimension is the engine's own, if it is: the database's system
/// dimension, or the attribute dimension of another one.
fn provisioned_dimension(dimensions: &DimensionTable, cubes: &CubeTable, database_id: DatabaseId, dim_id: DimensionId) -> Option<String> {
    let dim = dimensions.get(dim_id)?;
    if dim.dim_type == DIM_TYPE_SYSTEM && dim.name == SYSTEM_DIMENSION_NAME {
        return Some("it is the database's system dimension".to_string());
    }
    let cube_id = cubes.find_by_name(database_id, &dim.name).filter(|&id| cubes.get(id).is_some_and(|c| c.dimensions[0] == dim_id))?;
    attribute_cube_of(dimensions, cubes, database_id, cube_id).map(|name| format!("it holds the attributes of dimension '{name}'"))
}

/// Destroys a dimension together with what `create_dimension` provisioned
/// for it: its attribute cube (and that cube's cells) and attribute
/// dimension, and its element in the system dimension. Refused with
/// `DIMENSION_IN_USE` while any other cube still uses the dimension --
/// dropping it anyway would leave that cube pointing at nothing -- and with
/// `DIMENSION_UNDELETABLE` for the engine's own (`provisioned_dimension`).
pub fn destroy_dimension(loaded: &LoadedDatabase, database_id: DatabaseId, dim_id: DimensionId) -> Result<(), FluxolapError> {
    let mut dimensions = loaded.dimensions.write().unwrap_or_else(fluxolap_storage::unpoison);
    let mut cubes = loaded.cubes.write().unwrap_or_else(fluxolap_storage::unpoison);
    let name = dimensions.get(dim_id).ok_or_else(FluxolapError::dimension_not_found)?.name.clone();
    if let Some(reason) = provisioned_dimension(&dimensions, &cubes, database_id, dim_id) {
        return Err(FluxolapError::new(ErrorCode::DIMENSION_UNDELETABLE, "dimension undeletable", format!("the dimension can't be deleted, {reason}")));
    }
    let (attr_dim, attr_cube) = attribute_backing(&dimensions, &cubes, database_id, dim_id, &name);

    if let Some((_, cube)) = cubes.list_in_database(database_id).find(|&(id, c)| Some(id) != attr_cube && c.dimensions.contains(&dim_id)) {
        return Err(FluxolapError::dimension_in_use(&cube.name));
    }
    if let Some(cube_id) = attr_cube {
        cubes.destroy(cube_id).map_err(map_cube_error)?;
        loaded.storage.cube_destroyed(cube_id);
    }
    if let Some(attr_dim_id) = attr_dim.filter(|&id| !cubes.list_in_database(database_id).any(|(_, c)| c.dimensions.contains(&id))) {
        dimensions.destroy(attr_dim_id).map_err(map_dimension_error)?;
    }
    dimensions.destroy(dim_id).map_err(map_dimension_error)?;
    if let Some(system_dim) = dimensions.find_by_name(database_id, SYSTEM_DIMENSION_NAME).and_then(|id| dimensions.get_mut(id)) {
        if let Some(element) = system_dim.find_element_by_name(&name) {
            let _ = system_dim.destroy_element(element);
        }
    }
    drop(cubes);
    drop(dimensions);
    loaded.mark_dirty();
    Ok(())
}

/// Renames a dimension and keeps what `create_dimension` provisioned for
/// it in step: the attribute dimension and cube become `"#_<new_name>_"`,
/// and its element in the system dimension is renamed too. Refused with
/// `DIMENSION_UNRENAMABLE` for the engine's own (`provisioned_dimension`).
pub fn rename_dimension(loaded: &LoadedDatabase, database_id: DatabaseId, dim_id: DimensionId, new_name: &str) -> Result<(), FluxolapError> {
    let mut dimensions = loaded.dimensions.write().unwrap_or_else(fluxolap_storage::unpoison);
    let mut cubes = loaded.cubes.write().unwrap_or_else(fluxolap_storage::unpoison);
    let old_name = dimensions.get(dim_id).ok_or_else(FluxolapError::dimension_not_found)?.name.clone();
    if old_name == new_name {
        return Ok(());
    }
    if let Some(reason) = provisioned_dimension(&dimensions, &cubes, database_id, dim_id) {
        return Err(FluxolapError::new(ErrorCode::DIMENSION_UNRENAMABLE, "dimension unrenamable", format!("the dimension can't be renamed, {reason}")));
    }
    let (attr_dim, attr_cube) = attribute_backing(&dimensions, &cubes, database_id, dim_id, &old_name);

    if (attr_dim.is_some() || attr_cube.is_some()) && dimensions.find_by_name(database_id, new_name).is_none() {
        check_attribute_names(&dimensions, &cubes, database_id, new_name, (attr_dim, attr_cube))?;
    }
    dimensions.rename(dim_id, new_name).map_err(map_dimension_error)?;
    let new_attr_name = format!("#_{new_name}_");
    if let Some(id) = attr_dim {
        dimensions.rename(id, &new_attr_name).map_err(map_dimension_error)?;
    }
    if let Some(id) = attr_cube {
        cubes.rename(id, &new_attr_name).map_err(map_cube_error)?;
    }
    if let Some(system_dim) = dimensions.find_by_name(database_id, SYSTEM_DIMENSION_NAME).and_then(|id| dimensions.get_mut(id)) {
        if let Some(element) = system_dim.find_element_by_name(&old_name) {
            system_dim.rename_element(element, new_name).map_err(map_element_error)?;
        }
    }
    drop(cubes);
    drop(dimensions);
    loaded.mark_dirty();
    Ok(())
}
