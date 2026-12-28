//! Cells, batch-first. A cell is addressed by its path: one element per
//! cube dimension (id or name). A path containing a consolidated element
//! reads as the weighted sum of its base cells and, when written,
//! splashes the value down to them.
//!
//! - `PUT /cells` writes many cells, in order, with consecutive base-cell
//!   writes stored in one storage call; `mode` `add` adds to the stored
//!   values, `splash: false` stores values as they are (attribute cubes).
//! - `POST /cells/clear` clears the cells of an area (`DELETE /cells`: all).
//! - `POST /cells/query` reads many cells (explicit paths or an area).
//! - `GET /cells` pages through the stored base cells.
//! - `POST /cells/export` streams the stored cells of an area, one per line.
//! - `GET`/`PUT /cells/{path}` read/write one cell, path as `3,17,5`.

use crate::dto::{CellClear, CellDto, CellExportQuery, CellKind, CellList, CellPage, CellQuery, CellStreamQuery, CellValueWrite, CellWriteBatch, ClearResult, Value, WriteMode};
use crate::error::{ApiError, ApiResult, Json, Path, Query, blocking, respond};
use crate::resolve::{self, cube_id, database, wire_path};
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use slotmap::SecondaryMap;
use fluxolap_domain::ElementId;
use fluxolap_engine::{ops, AppState};
use fluxolap_storage::CellValue;
use fluxolap_error::FluxolapError;

const DEFAULT_EXPORT_LIMIT: usize = 1000;
const MAX_EXPORT_LIMIT: usize = 100_000;

/// Opens the cube `$cube` of database `$db` for the rest of the handler:
/// binds the loaded database, read guards on its dimensions and cubes,
/// and the resolved cube id and cube.
macro_rules! open_cube {
    ($state:expr, $db:expr, $cube:expr => $loaded:ident, $dimensions:ident, $cube_id:ident, $cube_ref:ident) => {
        let db = database(&$state, $db)?;
        let $loaded = db.loaded;
        let $dimensions = $loaded.dimensions.read().unwrap_or_else(fluxolap_storage::unpoison);
        let cubes = $loaded.cubes.read().unwrap_or_else(fluxolap_storage::unpoison);
        let $cube_id = cube_id(&cubes, db.id, $cube)?;
        let $cube_ref = cubes.get($cube_id).expect("just found");
    };
}

fn cell_dto(wire: Vec<u32>, value: Option<CellValue>) -> CellDto {
    CellDto { path: wire, value: value.map(Value::from_cell) }
}

/// Pages through the cube's stored base cells.
#[utoipa::path(get, path = "/api/v1/databases/{db}/cubes/{cube}/cells", tag = "cells",
    params(("db" = u32, Path, description = "Database id"), ("cube" = u32, Path, description = "Cube id"), CellExportQuery),
    responses((status = 200, body = CellPage), (status = 404, body = crate::error::Problem, content_type = "application/problem+json")))]
pub async fn export(State(state): State<AppState>, Path((db, cube)): Path<(u32, u32)>, Query(q): Query<CellExportQuery>) -> ApiResult<Response> {
    respond(move || {
        open_cube!(state, db, cube => loaded, dimensions, cube_id, cube);
        let limit = q.limit.unwrap_or(DEFAULT_EXPORT_LIMIT).clamp(1, MAX_EXPORT_LIMIT);
        let mut items = Vec::with_capacity(limit.min(1024));
        let mut skipped = 0;
        let mut more = false;
        loaded.storage.scan_in_order(cube_id, &[], |path, value| {
            match (q.kind, value) {
                (Some(CellKind::Numeric), CellValue::String(_)) | (Some(CellKind::String), CellValue::Numeric(_)) => return true,
                _ => {}
            }
            let Some(wire) = wire_path(&dimensions, cube, path) else { return true };
            if skipped < q.offset {
                skipped += 1;
                return true;
            }
            if items.len() == limit {
                more = true;
                return false;
            }
            items.push(cell_dto(wire, Some(value.clone())));
            true
        });
        Ok(axum::Json(CellPage { items, next_offset: more.then_some(q.offset + limit) }))
    })
    .await
}

/// Bytes of NDJSON gathered before they are handed to the response.
const STREAM_CHUNK_BYTES: usize = 1 << 20;
/// Chunks waiting for the client: how far the export may run ahead of a slow reader.
const STREAM_CHUNKS_AHEAD: usize = 4;

/// Streams the stored cells of an area as NDJSON: one line per cell, `[id, ..., id, value]` with one element id per cube
/// dimension and the value a number or a string, then a last line `{"total": n}` -- a reader that doesn't get it has lost
/// the end of the answer. Without `area`, every stored cell of the cube; with `area`, the stored cells whose element in every
/// dimension is in its list, a consolidated element standing for its base elements and an empty list for all of the
/// dimension's base elements. Nothing aggregates (that is `cells/query`). `consolidate: false` takes the elements as they
/// are, a consolidated one for itself and an empty list for all elements: an attribute cube has values at both.
///
/// For reads of any size: the cube is read from a frozen view (`Storage::open_view`) one storage block at a time, written
/// out while the client reads, and holds no lock while it streams -- writes go on meanwhile and don't show in it. Neither
/// side holds the whole answer, and nothing is skipped and read again as with `GET /cells`' offsets.
#[utoipa::path(post, path = "/api/v1/databases/{db}/cubes/{cube}/cells/export", tag = "cells",
    params(("db" = u32, Path, description = "Database id"), ("cube" = u32, Path, description = "Cube id")), request_body = CellStreamQuery,
    responses(
        (status = 200, description = "NDJSON: one `[id, ..., id, value]` per line, then `{\"total\": n}`", content_type = "application/x-ndjson"),
        (status = 404, body = crate::error::Problem, content_type = "application/problem+json"),
        (status = 422, body = crate::error::Problem, content_type = "application/problem+json"),
    ))]
pub async fn export_stream(State(state): State<AppState>, Path((db, cube)): Path<(u32, u32)>, Json(q): Json<CellStreamQuery>) -> ApiResult<Response> {
    let kind = q.kind;
    let (view, wire) = blocking(move || {
        open_cube!(state, db, cube => loaded, dimensions, cube_id, cube);
        let n = cube.dimensions.len();
        // Per dimension the elements a cell may have, with their wire ids (copied: a later change of a dimension doesn't
        // touch a running export).
        let mut wanted: Vec<Vec<ElementId>> = Vec::with_capacity(n);
        match &q.area {
            None => {
                for &dim_id in &cube.dimensions {
                    let dim = dimensions.get(dim_id).expect("cube references a live dimension");
                    wanted.push(dim.list_elements().map(|(id, _)| id).collect());
                }
            }
            Some(groups) => {
                let resolved = resolve::area(&dimensions, cube, groups)?;
                for (d, elements) in resolved.into_iter().enumerate() {
                    let dim = dimensions.get(cube.dimensions[d]).expect("cube references a live dimension");
                    if !q.consolidate {
                        wanted.push(if elements.is_empty() { dim.list_elements().map(|(id, _)| id).collect() } else { elements });
                        continue;
                    }
                    let mut seen = std::collections::HashSet::new();
                    let mut leaves = Vec::new();
                    if elements.is_empty() {
                        leaves.extend(dim.list_elements().map(|(id, _)| id).filter(|&id| dim.children_of(id).is_empty()));
                    }
                    for id in elements {
                        if dim.children_of(id).is_empty() {
                            if seen.insert(id) {
                                leaves.push(id);
                            }
                        } else {
                            leaves.extend(dim.expand_to_base(id).into_iter().map(|(leaf, _)| leaf).filter(|&leaf| seen.insert(leaf)));
                        }
                    }
                    wanted.push(leaves);
                }
            }
        }
        let mut wire: Vec<SecondaryMap<ElementId, u32>> = Vec::with_capacity(n);
        for (d, elements) in wanted.iter().enumerate() {
            let dim = dimensions.get(cube.dimensions[d]).expect("cube references a live dimension");
            let mut map = SecondaryMap::with_capacity(elements.len());
            for &id in elements {
                if let Some(element) = dim.get_element(id) {
                    map.insert(id, element.wire_id);
                }
            }
            wire.push(map);
        }
        let prefix = ops::selective_prefix(&dimensions, cube, |d| wanted[d].clone());
        Ok((loaded.storage.open_view(cube_id, &prefix), wire))
    })
    .await?;
    let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(STREAM_CHUNKS_AHEAD);
    tokio::task::spawn_blocking(move || {
        let mut buf: Vec<u8> = Vec::with_capacity(STREAM_CHUNK_BYTES + (1 << 16));
        let mut total: u64 = 0;
        let mut ids = itoa::Buffer::new();
        if let Some(view) = view {
            let mut position = Default::default();
            loop {
                let more = view.read_chunk(&mut position, |path, value| {
                    match (kind, value) {
                        (Some(CellKind::Numeric), CellValue::String(_)) | (Some(CellKind::String), CellValue::Numeric(_)) => return,
                        _ => {}
                    }
                    let start = buf.len();
                    buf.push(b'[');
                    for (d, &element) in path.iter().enumerate() {
                        let Some(&id) = wire[d].get(element) else {
                            buf.truncate(start); // not in the area (or a cell left behind by a deleted element)
                            return;
                        };
                        buf.extend_from_slice(ids.format(id).as_bytes());
                        buf.push(b',');
                    }
                    match value {
                        CellValue::Numeric(v) => serde_json::to_writer(&mut buf, v),
                        CellValue::String(s) => serde_json::to_writer(&mut buf, s),
                    }
                    .expect("writing to a Vec doesn't fail");
                    buf.extend_from_slice(b"]\n");
                    total += 1;
                });
                if buf.len() >= STREAM_CHUNK_BYTES {
                    let chunk = Bytes::from(std::mem::replace(&mut buf, Vec::with_capacity(STREAM_CHUNK_BYTES + (1 << 16))));
                    if tx.blocking_send(chunk).is_err() {
                        return; // the client went away
                    }
                }
                if !more {
                    break;
                }
            }
        }
        buf.extend_from_slice(format!("{{\"total\":{total}}}\n").as_bytes());
        let _ = tx.blocking_send(Bytes::from(buf));
    });
    let body = Body::from_stream(futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|chunk| (Ok::<_, std::convert::Infallible>(chunk), rx))
    }));
    Ok(([(header::CONTENT_TYPE, "application/x-ndjson")], body).into_response())
}

/// Reads many cells: either `paths` (one element list per cell) or an
/// `area` (one element list per dimension, read as their cartesian
/// product). Results are in request order; with `skip_empty`, cells
/// without a value are left out. `consolidate: false` reads what is stored
/// at each path itself, also at a consolidated one -- an attribute cube's
/// values, as `splash: false` wrote them.
#[utoipa::path(post, path = "/api/v1/databases/{db}/cubes/{cube}/cells/query", tag = "cells",
    params(("db" = u32, Path, description = "Database id"), ("cube" = u32, Path, description = "Cube id")), request_body = CellQuery,
    responses(
        (status = 200, body = CellList),
        (status = 404, body = crate::error::Problem, content_type = "application/problem+json"),
        (status = 422, body = crate::error::Problem, content_type = "application/problem+json"),
    ))]
pub async fn query(State(state): State<AppState>, Path((db, cube)): Path<(u32, u32)>, Json(q): Json<CellQuery>) -> ApiResult<Response> {
    respond(move || {
        open_cube!(state, db, cube => loaded, dimensions, cube_id, cube);
        let paths: Vec<Vec<ElementId>> = match (q.paths, q.area) {
            (Some(paths), None) => {
                if paths.len() > ops::MAX_AREA_CELLS {
                    return Err(FluxolapError::max_cell_reached().into());
                }
                paths.iter().enumerate().map(|(i, p)| resolve::path(&dimensions, cube, p).map_err(|e| e.at(i))).collect::<ApiResult<_>>()?
            }
            (None, Some(area)) => {
                let per_dim = resolve::area(&dimensions, cube, &area)?;
                if ops::product_size(&per_dim).is_none_or(|n| n > ops::MAX_AREA_CELLS) {
                    return Err(FluxolapError::max_cell_reached().into());
                }
                ops::cartesian_product(&per_dim)
            }
            _ => return Err(ApiError::unprocessable("give either `paths` or `area`")),
        };
        let values = if q.consolidate { ops::read_cells(&dimensions, &loaded.storage, cube_id, cube, &paths) } else { loaded.storage.get_many(cube_id, &paths) };
        let items: Vec<CellDto> = paths
            .iter()
            .zip(values)
            .filter(|(_, v)| !(q.skip_empty && v.is_none()))
            .map(|(p, v)| cell_dto(wire_path(&dimensions, cube, p).expect("path elements were just resolved"), v))
            .collect();
        Ok(axum::Json(CellList { total: items.len(), items }))
    })
    .await
}

/// Writes many cells, in order. `null` clears a cell; at a consolidated
/// path a number splashes down to the base cells and `null` clears them
/// all. Every path is checked before anything is written; a splash
/// refused for its size (422, with `index`) leaves the items before it
/// written.
///
/// `mode: "add"` adds each number to the stored value instead (`null`
/// adds nothing); every path must be a base cell and every value a number,
/// checked before anything is written. `splash: false` stores every value
/// as it is at its path, consolidated or not -- an attribute cube's values.
#[utoipa::path(put, path = "/api/v1/databases/{db}/cubes/{cube}/cells", tag = "cells",
    params(("db" = u32, Path, description = "Database id"), ("cube" = u32, Path, description = "Cube id")), request_body = CellWriteBatch,
    responses(
        (status = 204),
        (status = 404, body = crate::error::Problem, content_type = "application/problem+json"),
        (status = 422, body = crate::error::Problem, content_type = "application/problem+json"),
    ))]
pub async fn write_many(State(state): State<AppState>, Path((db, cube)): Path<(u32, u32)>, Json(batch): Json<CellWriteBatch>) -> ApiResult<Response> {
    respond(move || {
        open_cube!(state, db, cube => loaded, dimensions, cube_id, cube);
        if batch.mode == WriteMode::Add && !batch.splash {
            return Err(ApiError::unprocessable("`splash: false` goes with `mode` `set` only"));
        }
        let entries = batch
            .items
            .into_iter()
            .enumerate()
            .map(|(i, w)| Ok((resolve::path(&dimensions, cube, &w.path).map_err(|e| e.at(i))?, w.value)))
            .collect::<ApiResult<Vec<_>>>()?;
        match batch.mode {
            WriteMode::Add => {
                let mut deltas = Vec::with_capacity(entries.len());
                let mut items = Vec::with_capacity(entries.len());
                for (i, (path, value)) in entries.into_iter().enumerate() {
                    if !ops::is_leaf_path(&dimensions, cube, &path) {
                        return Err(ApiError::unprocessable("`mode` `add` writes base cells only, not consolidated coordinates").at(i));
                    }
                    let delta = match value {
                        None => 0.0,
                        Some(Value::Number(n)) => n,
                        Some(Value::Text(_)) => return Err(ApiError::unprocessable("`mode` `add` takes numbers only").at(i)),
                    };
                    if delta != 0.0 {
                        items.push(i);
                        deltas.push((path, delta));
                    }
                }
                let result = loaded.storage.add_and_record_many(cube_id, deltas, true);
                // After the write, as everywhere: a save in between would take the mark and not have the cells.
                loaded.mark_dirty();
                result.map_err(|i| ApiError::unprocessable("the sum would be beyond the range of a number").at(items[i]))?;
            }
            WriteMode::Set if !batch.splash => {
                loaded.storage.record_and_set_many(cube_id, entries.into_iter().map(|(path, value)| (path, Value::to_cell(value))));
                loaded.mark_dirty();
            }
            WriteMode::Set => {
                let entries = entries.into_iter().map(|(path, value)| (path, Value::to_cell(value))).collect();
                let result = ops::write_cells(&dimensions, &loaded.storage, cube_id, cube, entries);
                loaded.mark_dirty();
                result.map_err(|(i, e)| ApiError::from(e).at(i))?;
            }
        }
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

/// Compacts the cube: moves the cells written last into its compressed store, which is smaller and
/// faster to read. For a client that has finished loading; the server does it by itself for a cube that collects
/// many new cells, and when it saves one. Changes no value.
#[utoipa::path(post, path = "/api/v1/databases/{db}/cubes/{cube}/compact", tag = "cubes",
    params(("db" = u32, Path, description = "Database id"), ("cube" = u32, Path, description = "Cube id")),
    responses((status = 204), (status = 404, body = crate::error::Problem, content_type = "application/problem+json")))]
pub async fn compact(State(state): State<AppState>, Path((db, cube)): Path<(u32, u32)>) -> ApiResult<Response> {
    respond(move || {
        let db = database(&state, db)?;
        let id = cube_id(&db.loaded.cubes.read().unwrap_or_else(fluxolap_storage::unpoison), db.id, cube)?;
        db.loaded.storage.shrink_cube(id);
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

/// Clears every cell of the cube.
#[utoipa::path(delete, path = "/api/v1/databases/{db}/cubes/{cube}/cells", tag = "cells",
    params(("db" = u32, Path, description = "Database id"), ("cube" = u32, Path, description = "Cube id")),
    responses((status = 204), (status = 404, body = crate::error::Problem, content_type = "application/problem+json")))]
pub async fn clear(State(state): State<AppState>, Path((db, cube)): Path<(u32, u32)>) -> ApiResult<Response> {
    respond(move || {
        open_cube!(state, db, cube => loaded, _dimensions, cube_id, _cube);
        loaded.storage.clear_cube(cube_id);
        loaded.mark_dirty();
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

/// Clears the stored cells of an area: one element list per dimension, a
/// consolidated element standing for its base elements and an empty list
/// for the whole dimension; without `area` the whole cube. Only stored
/// cells are visited, however large the area.
#[utoipa::path(post, path = "/api/v1/databases/{db}/cubes/{cube}/cells/clear", tag = "cells",
    params(("db" = u32, Path, description = "Database id"), ("cube" = u32, Path, description = "Cube id")), request_body = CellClear,
    responses(
        (status = 200, body = ClearResult),
        (status = 404, body = crate::error::Problem, content_type = "application/problem+json"),
        (status = 422, body = crate::error::Problem, content_type = "application/problem+json"),
    ))]
pub async fn clear_area(State(state): State<AppState>, Path((db, cube)): Path<(u32, u32)>, Json(q): Json<CellClear>) -> ApiResult<Response> {
    respond(move || {
        open_cube!(state, db, cube => loaded, dimensions, cube_id, cube);
        let area: Vec<Option<Vec<ElementId>>> = match &q.area {
            None => vec![None; cube.dimensions.len()],
            Some(groups) => resolve::area(&dimensions, cube, groups)?.into_iter().map(|elements| (!elements.is_empty()).then_some(elements)).collect(),
        };
        let cleared = ops::clear_area(&dimensions, &loaded.storage, cube_id, cube, &area);
        loaded.mark_dirty();
        Ok(axum::Json(ClearResult { cleared }))
    })
    .await
}

/// Reads one cell. `path` is comma-separated element ids (or names; a
/// number is always an id).
#[utoipa::path(get, path = "/api/v1/databases/{db}/cubes/{cube}/cells/{path}", tag = "cells",
    params(("db" = u32, Path, description = "Database id"), ("cube" = u32, Path, description = "Cube id"), ("path" = String, Path, description = "Element per dimension, comma-separated, e.g. `3,17,5` or `North,Jan`. A number is always an element id; to address an element whose name is a number (a year, say), use `POST .../cells/query`, where `\"2025\"` is a name and `2025` an id.")),
    responses(
        (status = 200, body = CellDto),
        (status = 404, body = crate::error::Problem, content_type = "application/problem+json"),
        (status = 422, body = crate::error::Problem, content_type = "application/problem+json"),
    ))]
pub async fn get(State(state): State<AppState>, Path((db, cube, path)): Path<(u32, u32, String)>) -> ApiResult<Response> {
    respond(move || {
        open_cube!(state, db, cube => loaded, dimensions, cube_id, cube);
        let path = resolve::path(&dimensions, cube, &resolve::path_segment(&path))?;
        let value = ops::read_cell(&dimensions, &loaded.storage, cube_id, cube, &path);
        Ok(axum::Json(cell_dto(wire_path(&dimensions, cube, &path).expect("path elements were just resolved"), value)))
    })
    .await
}

/// Writes one cell and returns its new value.
#[utoipa::path(put, path = "/api/v1/databases/{db}/cubes/{cube}/cells/{path}", tag = "cells",
    params(("db" = u32, Path, description = "Database id"), ("cube" = u32, Path, description = "Cube id"), ("path" = String, Path, description = "Element per dimension, comma-separated, e.g. `3,17,5` or `North,Jan`. A number is always an element id; to address an element whose name is a number (a year, say), use `POST .../cells/query`, where `\"2025\"` is a name and `2025` an id.")),
    request_body = CellValueWrite,
    responses(
        (status = 200, body = CellDto),
        (status = 404, body = crate::error::Problem, content_type = "application/problem+json"),
        (status = 422, body = crate::error::Problem, content_type = "application/problem+json"),
    ))]
pub async fn put(State(state): State<AppState>, Path((db, cube, path)): Path<(u32, u32, String)>, Json(req): Json<CellValueWrite>) -> ApiResult<Response> {
    respond(move || {
        open_cube!(state, db, cube => loaded, dimensions, cube_id, cube);
        let path = resolve::path(&dimensions, cube, &resolve::path_segment(&path))?;
        ops::write_cells(&dimensions, &loaded.storage, cube_id, cube, vec![(path.clone(), Value::to_cell(req.value))]).map_err(|(_, e)| ApiError::from(e))?;
        loaded.mark_dirty();
        let value = ops::read_cell(&dimensions, &loaded.storage, cube_id, cube, &path);
        Ok(axum::Json(cell_dto(wire_path(&dimensions, cube, &path).expect("path elements were just resolved"), value)))
    })
    .await
}
