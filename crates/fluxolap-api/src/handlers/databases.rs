use crate::dto::{DatabaseCreate, DatabaseDto, DatabaseList, DatabaseUpdate, NameQuery, PageQuery, ServerDto};
use crate::error::{ApiResult, Json, Path, Query, respond};
use crate::resolve::internal;
use crate::PREFIX;
use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::Response;
use fluxolap_engine::{ops, provision, AppState};
use fluxolap_error::FluxolapError;

/// Writes every loaded database that changed since its last save to disk,
/// and the registry. Writes are kept in memory until a save, an unload or
/// the server's shutdown: a client that loads data calls this when it is
/// done, so a crash afterwards loses nothing.
#[utoipa::path(post, path = "/api/v1/save", tag = "server", responses(
    (status = 204),
    (status = 500, body = crate::error::Problem, content_type = "application/problem+json", description = "A database or the registry failed to save; the others were saved"),
))]
pub async fn save_all(State(state): State<AppState>) -> ApiResult<Response> {
    respond(move || {
        state.save_all().map_err(internal)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

/// Writes one database to disk if it changed since its last save.
#[utoipa::path(post, path = "/api/v1/databases/{db}/save", tag = "databases", params(("db" = u32, Path, description = "Database id")), responses(
    (status = 204),
    (status = 404, body = crate::error::Problem, content_type = "application/problem+json"),
))]
pub async fn save(State(state): State<AppState>, Path(db): Path<u32>) -> ApiResult<Response> {
    respond(move || {
        let id = crate::resolve::database(&state, db)?.id;
        state.save_if_dirty(id).map_err(internal)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

/// Server name and version.
#[utoipa::path(get, path = "/api/v1", tag = "server", responses((status = 200, body = ServerDto)))]
pub async fn server() -> axum::Json<ServerDto> {
    axum::Json(ServerDto { name: "fluxolap".to_string(), version: env!("CARGO_PKG_VERSION").to_string() })
}

/// Lists databases.
#[utoipa::path(get, path = "/api/v1/databases", tag = "databases", params(NameQuery, PageQuery), responses((status = 200, body = DatabaseList)))]
pub async fn list(State(state): State<AppState>, Query(name): Query<NameQuery>, Query(page): Query<PageQuery>) -> ApiResult<Response> {
    respond(move || {
        let databases = state.databases.read().unwrap_or_else(fluxolap_storage::unpoison);
        let mut items: Vec<DatabaseDto> = databases.list().filter(|db| name.name.as_ref().is_none_or(|n| *n == db.name)).map(DatabaseDto::new).collect();
        items.sort_by_key(|d| d.id);
        let (items, total) = page.apply(items);
        Ok(axum::Json(DatabaseList { items, total }))
    })
    .await
}

/// Creates a database, with its `#_DIMENSION_` system dimension.
#[utoipa::path(post, path = "/api/v1/databases", tag = "databases", request_body = DatabaseCreate, responses(
    (status = 201, body = DatabaseDto, headers(("Location" = String))),
    (status = 409, body = crate::error::Problem, content_type = "application/problem+json"),
    (status = 422, body = crate::error::Problem, content_type = "application/problem+json"),
))]
pub async fn create(State(state): State<AppState>, Json(req): Json<DatabaseCreate>) -> ApiResult<Response> {
    respond(move || {
        let id = provision::create_database(&state, &req.name, req.db_type.raw())?;
        let databases = state.databases.read().unwrap_or_else(fluxolap_storage::unpoison);
        let dto = DatabaseDto::new(databases.get(id).expect("just created"));
        let location = format!("{PREFIX}/databases/{}", dto.id);
        Ok((StatusCode::CREATED, [(header::LOCATION, location)], axum::Json(dto)))
    })
    .await
}

/// Gets one database.
#[utoipa::path(get, path = "/api/v1/databases/{db}", tag = "databases", params(("db" = u32, Path, description = "Database id")), responses(
    (status = 200, body = DatabaseDto),
    (status = 404, body = crate::error::Problem, content_type = "application/problem+json"),
))]
pub async fn get(State(state): State<AppState>, Path(db): Path<u32>) -> ApiResult<Response> {
    respond(move || {
        let databases = state.databases.read().unwrap_or_else(fluxolap_storage::unpoison);
        let id = databases.find_by_wire_id(db).ok_or_else(FluxolapError::database_not_found)?;
        Ok(axum::Json(DatabaseDto::new(databases.get(id).expect("just found"))))
    })
    .await
}

/// Renames a database.
#[utoipa::path(patch, path = "/api/v1/databases/{db}", tag = "databases", params(("db" = u32, Path, description = "Database id")), request_body = DatabaseUpdate, responses(
    (status = 200, body = DatabaseDto),
    (status = 404, body = crate::error::Problem, content_type = "application/problem+json"),
    (status = 409, body = crate::error::Problem, content_type = "application/problem+json"),
))]
pub async fn update(State(state): State<AppState>, Path(db): Path<u32>, Json(req): Json<DatabaseUpdate>) -> ApiResult<Response> {
    respond(move || {
        let id = state.databases.read().unwrap_or_else(fluxolap_storage::unpoison).find_by_wire_id(db).ok_or_else(FluxolapError::database_not_found)?;
        if let Some(name) = &req.name {
            state.rename_database(id, name)?;
        }
        let databases = state.databases.read().unwrap_or_else(fluxolap_storage::unpoison);
        let dto = DatabaseDto::new(databases.get(id).ok_or_else(FluxolapError::database_not_found)?);
        Ok(axum::Json(dto))
    })
    .await
}

/// Deletes a database and its data file.
#[utoipa::path(delete, path = "/api/v1/databases/{db}", tag = "databases", params(("db" = u32, Path, description = "Database id")), responses(
    (status = 204),
    (status = 404, body = crate::error::Problem, content_type = "application/problem+json"),
))]
pub async fn delete(State(state): State<AppState>, Path(db): Path<u32>) -> ApiResult<Response> {
    respond(move || {
        let mut databases = state.databases.write().unwrap_or_else(fluxolap_storage::unpoison);
        let id = databases.find_by_wire_id(db).ok_or_else(FluxolapError::database_not_found)?;
        databases.destroy(id).map_err(ops::map_database_error)?;
        drop(databases);
        state.forget(id, db);
        state.save_registry().map_err(internal)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

// Only documents the import/export bodies as a binary file in the OpenAPI spec.
/// A fluxolap database file (`.bin.zst`), as raw bytes.
#[derive(utoipa::ToSchema)]
#[schema(value_type = String, format = Binary)]
pub struct DatabaseFile(#[allow(dead_code)] Vec<u8>);

/// Imports a database file (as written by `GET .../export`, or a shipped
/// example) under the name it carries. The request body is the raw file.
#[utoipa::path(post, path = "/api/v1/databases/import", tag = "databases",
    request_body(content = DatabaseFile, content_type = "application/octet-stream", description = "A fluxolap database file (`.bin.zst`)"),
    responses(
        (status = 201, body = DatabaseDto, headers(("Location" = String))),
        (status = 409, body = crate::error::Problem, content_type = "application/problem+json", description = "A database with the file's name exists"),
        (status = 422, body = crate::error::Problem, content_type = "application/problem+json", description = "Not a fluxolap database file"),
    ))]
pub async fn import(State(state): State<AppState>, body: axum::body::Bytes) -> ApiResult<Response> {
    respond(move || {
        let id = state.import_database_bytes(&body)?;
        let databases = state.databases.read().unwrap_or_else(fluxolap_storage::unpoison);
        let dto = DatabaseDto::new(databases.get(id).expect("just imported"));
        let location = format!("{PREFIX}/databases/{}", dto.id);
        Ok((StatusCode::CREATED, [(header::LOCATION, location)], axum::Json(dto)))
    })
    .await
}

/// Downloads a database as a file that `POST /databases/import` (or the
/// server's `FLUXOLAP_EXAMPLES` / data directory) can load again.
#[utoipa::path(get, path = "/api/v1/databases/{db}/export", tag = "databases", params(("db" = u32, Path, description = "Database id")),
    responses(
        (status = 200, content_type = "application/octet-stream", body = DatabaseFile, description = "The database file (`.bin.zst`)"),
        (status = 404, body = crate::error::Problem, content_type = "application/problem+json"),
    ))]
pub async fn export(State(state): State<AppState>, Path(db): Path<u32>) -> ApiResult<Response> {
    respond(move || {
        let (id, name) = {
            let databases = state.databases.read().unwrap_or_else(fluxolap_storage::unpoison);
            let id = databases.find_by_wire_id(db).ok_or_else(FluxolapError::database_not_found)?;
            (id, databases.get(id).expect("just found").name.clone())
        };
        let bytes = state.export_database_bytes(id)?;
        let file_name: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || "-_.".contains(c) { c } else { '_' }).collect();
        Ok((
            [
                (header::CONTENT_TYPE, "application/octet-stream".to_string()),
                (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{file_name}.bin.zst\"")),
            ],
            bytes,
        ))
    })
    .await
}
