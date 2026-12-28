use crate::dto::{CubeCreate, CubeDto, CubeList, CubeQuery, CubeUpdate, PageQuery};
use crate::error::{ApiResult, Json, Path, Query, respond};
use crate::resolve::{cube_id, database, dimension_ref};
use crate::PREFIX;
use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::Response;
use fluxolap_engine::{ops, provision, AppState};

/// Lists a database's cubes.
#[utoipa::path(get, path = "/api/v1/databases/{db}/cubes", tag = "cubes",
    params(("db" = u32, Path, description = "Database id"), CubeQuery, PageQuery),
    responses((status = 200, body = CubeList), (status = 404, body = crate::error::Problem, content_type = "application/problem+json")))]
pub async fn list(State(state): State<AppState>, Path(db): Path<u32>, Query(q): Query<CubeQuery>, Query(page): Query<PageQuery>) -> ApiResult<Response> {
    respond(move || {
        let db = database(&state, db)?;
        let dimensions = db.loaded.dimensions.read().unwrap_or_else(fluxolap_storage::unpoison);
        let cubes = db.loaded.cubes.read().unwrap_or_else(fluxolap_storage::unpoison);
        let dimension = q.dimension.map(|wire| dimensions.find_by_wire_id(db.id, wire));
        let mut items: Vec<CubeDto> = cubes
            .list_in_database(db.id)
            .filter(|(_, c)| q.name.as_ref().is_none_or(|n| *n == c.name))
            .filter(|(_, c)| q.cube_type.is_none_or(|t| t.cube_raw() == c.cube_type))
            .filter(|(_, c)| dimension.is_none_or(|d| d.is_some_and(|d| c.dimensions.contains(&d))))
            .map(|(id, c)| CubeDto::new(&dimensions, c, db.loaded.storage.filled_count(id), db.loaded.storage.modified(id)))
            .collect();
        items.sort_by_key(|c| c.id);
        let (items, total) = page.apply(items);
        Ok(axum::Json(CubeList { items, total }))
    })
    .await
}

/// Creates a cube over the given dimensions.
#[utoipa::path(post, path = "/api/v1/databases/{db}/cubes", tag = "cubes",
    params(("db" = u32, Path, description = "Database id")), request_body = CubeCreate,
    responses(
        (status = 201, body = CubeDto, headers(("Location" = String))),
        (status = 404, body = crate::error::Problem, content_type = "application/problem+json"),
        (status = 409, body = crate::error::Problem, content_type = "application/problem+json"),
        (status = 422, body = crate::error::Problem, content_type = "application/problem+json"),
    ))]
pub async fn create(State(state): State<AppState>, Path(db_wire): Path<u32>, Json(req): Json<CubeCreate>) -> ApiResult<Response> {
    respond(move || {
        let db = database(&state, db_wire)?;
        let dimensions = db.loaded.dimensions.read().unwrap_or_else(fluxolap_storage::unpoison);
        let dim_ids = req.dimensions.iter().enumerate().map(|(i, r)| dimension_ref(&dimensions, db.id, r).map_err(|e| e.at(i))).collect::<ApiResult<Vec<_>>>()?;
        let n_dims = dim_ids.len();
        let mut cubes = db.loaded.cubes.write().unwrap_or_else(fluxolap_storage::unpoison);
        let id = cubes.create(db.id, &req.name, dim_ids, req.cube_type.cube_raw()).map_err(ops::map_cube_error)?;
        db.loaded.storage.cube_created(id, n_dims);
        let dto = CubeDto::new(&dimensions, cubes.get(id).expect("just created"), 0, 0);
        drop(cubes);
        db.loaded.mark_dirty();
        let location = format!("{PREFIX}/databases/{db_wire}/cubes/{}", dto.id);
        Ok((StatusCode::CREATED, [(header::LOCATION, location)], axum::Json(dto)))
    })
    .await
}

/// Gets one cube.
#[utoipa::path(get, path = "/api/v1/databases/{db}/cubes/{cube}", tag = "cubes",
    params(("db" = u32, Path, description = "Database id"), ("cube" = u32, Path, description = "Cube id")),
    responses((status = 200, body = CubeDto), (status = 404, body = crate::error::Problem, content_type = "application/problem+json")))]
pub async fn get(State(state): State<AppState>, Path((db, cube)): Path<(u32, u32)>) -> ApiResult<Response> {
    respond(move || {
        let db = database(&state, db)?;
        let dimensions = db.loaded.dimensions.read().unwrap_or_else(fluxolap_storage::unpoison);
        let cubes = db.loaded.cubes.read().unwrap_or_else(fluxolap_storage::unpoison);
        let id = cube_id(&cubes, db.id, cube)?;
        Ok(axum::Json(CubeDto::new(&dimensions, cubes.get(id).expect("just found"), db.loaded.storage.filled_count(id), db.loaded.storage.modified(id))))
    })
    .await
}

/// Renames a cube. Refused (409) for the attribute cube of a dimension,
/// which is renamed with the dimension.
#[utoipa::path(patch, path = "/api/v1/databases/{db}/cubes/{cube}", tag = "cubes",
    params(("db" = u32, Path, description = "Database id"), ("cube" = u32, Path, description = "Cube id")), request_body = CubeUpdate,
    responses(
        (status = 200, body = CubeDto),
        (status = 404, body = crate::error::Problem, content_type = "application/problem+json"),
        (status = 409, body = crate::error::Problem, content_type = "application/problem+json"),
    ))]
pub async fn update(State(state): State<AppState>, Path((db, cube)): Path<(u32, u32)>, Json(req): Json<CubeUpdate>) -> ApiResult<Response> {
    respond(move || {
        let db = database(&state, db)?;
        let id = cube_id(&db.loaded.cubes.read().unwrap_or_else(fluxolap_storage::unpoison), db.id, cube)?;
        if let Some(name) = &req.name {
            provision::rename_cube(&db.loaded, db.id, id, name)?;
        }
        let dimensions = db.loaded.dimensions.read().unwrap_or_else(fluxolap_storage::unpoison);
        let cubes = db.loaded.cubes.read().unwrap_or_else(fluxolap_storage::unpoison);
        // Not `id`: another request may have deleted the cube since.
        let id = cube_id(&cubes, db.id, cube)?;
        Ok(axum::Json(CubeDto::new(&dimensions, cubes.get(id).expect("just found"), db.loaded.storage.filled_count(id), db.loaded.storage.modified(id))))
    })
    .await
}

/// Deletes a cube and its cells. Refused (409) for the attribute cube of a
/// dimension, which is deleted with the dimension.
#[utoipa::path(delete, path = "/api/v1/databases/{db}/cubes/{cube}", tag = "cubes",
    params(("db" = u32, Path, description = "Database id"), ("cube" = u32, Path, description = "Cube id")),
    responses(
        (status = 204),
        (status = 404, body = crate::error::Problem, content_type = "application/problem+json"),
        (status = 409, body = crate::error::Problem, content_type = "application/problem+json"),
    ))]
pub async fn delete(State(state): State<AppState>, Path((db, cube)): Path<(u32, u32)>) -> ApiResult<Response> {
    respond(move || {
        let db = database(&state, db)?;
        let id = cube_id(&db.loaded.cubes.read().unwrap_or_else(fluxolap_storage::unpoison), db.id, cube)?;
        provision::destroy_cube(&db.loaded, db.id, id)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}
