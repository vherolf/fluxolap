//! Consolidated-read benchmark: `ops::read_cells` over a compacted cube, for requests from one total
//! up to a large grid. The scan is the same for all of them; what differs is the size of the
//! result every worker sums into, so a cost that grows with the request is spent on accumulators.
//!
//! Usage: `cargo run --release -p xtask -- readbench [cells]` -- defaults to 3,000,000 cells.

use fluxolap_domain::cube::{CubeTable, CUBE_TYPE_NORMAL};
use fluxolap_domain::dimension::{DimensionTable, DIM_TYPE_NORMAL};
use fluxolap_domain::{DatabaseId, ElementId};
use fluxolap_engine::ops;
use fluxolap_storage::{CellValue, Storage};
use std::hint::black_box;
use std::time::Instant;

/// Per dimension: leaves, and the groups they are summed into.
const DIMENSIONS: [(usize, usize); 4] = [(400, 40), (1000, 100), (500, 50), (100, 10)];
const RUNS: usize = 7;

pub fn run(args: &[String]) {
    let cells: usize = args.first().and_then(|a| a.parse().ok()).unwrap_or(3_000_000);
    let database_id: DatabaseId = {
        let mut sm: slotmap::SlotMap<DatabaseId, ()> = slotmap::SlotMap::default();
        sm.insert(())
    };
    let mut dimensions = DimensionTable::new();
    let (mut dim_ids, mut leaves, mut groups) = (Vec::new(), Vec::new(), Vec::new());
    for (d, (n_leaves, n_groups)) in DIMENSIONS.into_iter().enumerate() {
        let id = dimensions.create(database_id, &format!("dim{d}"), DIM_TYPE_NORMAL).expect("create dimension");
        let dim = dimensions.get_mut(id).expect("just created");
        let ls: Vec<ElementId> = (0..n_leaves).map(|i| dim.create_element(&format!("e{i}"), 1).expect("create element")).collect();
        let gs: Vec<ElementId> = ls
            .chunks(n_leaves / n_groups)
            .enumerate()
            .map(|(g, members)| {
                let group = dim.create_element(&format!("g{g}"), 1).expect("create element");
                dim.add_children(group, &members.iter().map(|&l| (l, 1.0)).collect::<Vec<_>>()).expect("add children");
                group
            })
            .collect();
        dim_ids.push(id);
        leaves.push(ls);
        groups.push(gs);
    }
    let mut cubes = CubeTable::new();
    let cube_id = cubes.create(database_id, "bench_cube", dim_ids, CUBE_TYPE_NORMAL).expect("create cube");
    let cube = cubes.get(cube_id).expect("just created");
    let storage = Storage::default();
    storage.cube_created(cube_id, DIMENSIONS.len());

    // Distinct cells, spread over the cube: a step coprime to its size visits every coordinate once.
    let space: usize = DIMENSIONS.iter().map(|d| d.0).product();
    let mut at = 0usize;
    let mut batch = Vec::with_capacity(100_000);
    for i in 0..cells.min(space) {
        at = (at + 1_000_000_007) % space;
        let mut rest = at;
        let path: Vec<ElementId> = leaves
            .iter()
            .map(|ls| {
                let leaf = ls[rest % ls.len()];
                rest /= ls.len();
                leaf
            })
            .collect();
        batch.push((path, CellValue::Numeric((i % 1000) as f64 + 1.0)));
        if batch.len() == 100_000 {
            storage.record_and_set_many(cube_id, std::mem::take(&mut batch));
        }
    }
    storage.record_and_set_many(cube_id, batch);
    storage.shrink_cube(cube_id);
    println!("{} cells, {} threads, median of {RUNS} runs", storage.filled_count(cube_id), std::thread::available_parallelism().map_or(0, |n| n.get()));

    // Groups per dimension in the requested grid.
    for shape in [[1usize, 1, 1, 1], [40, 1, 1, 1], [40, 25, 1, 1], [40, 100, 1, 1], [40, 100, 5, 1], [40, 100, 50, 1], [40, 100, 50, 4]] {
        let mut paths: Vec<Vec<ElementId>> = vec![Vec::new()];
        for (d, &n) in shape.iter().enumerate() {
            paths = paths.iter().flat_map(|p| groups[d][..n].iter().map(move |&g| p.iter().copied().chain([g]).collect())).collect();
        }
        let mut times: Vec<f64> = (0..RUNS)
            .map(|_| {
                let start = Instant::now();
                black_box(ops::read_cells(&dimensions, &storage, cube_id, cube, &paths));
                start.elapsed().as_secs_f64() * 1000.0
            })
            .collect();
        times.sort_by(f64::total_cmp);
        println!("{:>8} cells requested: {:>9.1} ms (best {:.1})", paths.len(), times[RUNS / 2], times[0]);
    }
}
