Suggested improvements we maybe decide about later

# fluxolap review: bugs and improvements

fluxolap 1.0 was reviewed with Sonnet 5.5. The findings come from a read-only sweep of the server crates, and the top items were re-checked against the code. Nothing was built or run, and fluxoterm, fluxoscope and the LibreOffice client were only skimmed. What has been fixed since is under **Done** at the end.

## Open (checked against the code on 2026-12-28)

- **No `spawn_blocking`** for database export, cell reads and writes and element writes: they run on tokio workers. Saves, imports and the streamed cell export already use it.
- **Undo log of an area lock** grows without bound until the lock is committed or rolled back.
- **`with_dimension_copy`** clones the whole dimension on every element write.
- **System and attribute cubes** can be deleted through the generic endpoints (and then their dimensions).
- **Dockerfile**: floating `rust:1-slim`, unchecked trunk download, runs as root, no `.dockerignore`, no HEALTHCHECK.

## Suggested order

1. **Dockerfile**: pin versions, add a non-root user and `.dockerignore`.
2. **System and attribute cubes**: refuse to delete them.
3. **Later**: `spawn_blocking` for the remaining heavy work, the dimension clone, a limit for the undo log.

## Verification once fixes are made

- `cargo test --workspace` and `cargo clippy --workspace --all-targets -- -D warnings`.

## Done

Fixed on 2026-12-28, each with a test unless noted:

- **Import validation**: an uploaded database file (`import_database_bytes`) is checked before anything uses it (`validate_database_file`): hierarchies without cycles and with both directions of every edge, unique names and ids, cubes with existing dimensions, every stored cell decodes in order, locks that fit their cube; cells of missing elements are removed. It may decompress to 1 GiB plus 100 times its size (real databases: 7 to 30 times). The number of deleted cells in a file is compared with their paths; a made-up one looped up to 2^64 times without reading a byte. Files of the data directory and `FLUXOLAP_EXAMPLES` are trusted as before. Tests: `state::import_tests` (every byte of a file damaged in four ways: refused, or a database that can be read, saved and compacted), `cold::tests::what_validate_accepts_can_be_read`, `api.rs`. 267 real databases of up to 134 MB are all accepted, in up to 2.6 s.
- **Hierarchy walks without recursion**: `level` and `expand_to_base` keep a stack of their own, so a chain of 200,000 elements no longer overflows the thread's, and visit each consolidated element once, so nested diamonds are no longer exponential. `expand_to_base` gives a leaf once per consolidated parent, not once per path, with the same sum. `Dimension::levels` computes the levels of many elements together. Compared with the recursive ones on 9 million elements of those databases: same levels, weights and order. Tests: `dimension::tests`.
- **Large consolidated reads** (`sum_consolidated`): a scan of the cold tier made one accumulator per block of 128 rows, for an area read an array as large as the request. `ColdRun::par_fold` now keeps one per run of blocks a worker gets, as the hot tier did. 3 million cells, 20 threads: 200,000 requested totals 831 -> about 180 ms, 800,000 4.0 -> 0.9 s, up to 1,000 unchanged. Measure with `cargo run --release -p xtask -- readbench`.
- **`in_flight` metric leak**: counted down by a drop guard, so a client that disconnects no longer leaves its request counted. Test: `stats::tests::a_request_dropped_before_its_answer_is_no_longer_in_flight`.
- **Lock creation race**: `Storage::create_lock` checks for an overlap itself, under the partition lock it creates the lock with, and answers `Err(LockOverlap)`; callers no longer check first. Test: `concurrent_overlapping_locks_are_granted_once`.
- **Duplicate dimensions of a cube** are refused (`DomainError::DuplicateDimension`, 422). Dimensions of another database already were. Tests: `cube::tests::rejects_a_dimension_given_twice`, `api.rs`.
- **Server start**: an invalid `FLUXOLAP_PORT` or an unusable data directory stops the server with an error. Before, it listened on 7777, or ran without persistence and still logged "saved state" at the end. A failed save at shutdown exits with status 1. (A registry that can't be read is rebuilt from the database files since an earlier fix.) Test for the port; the data directory was tried by hand.
- **CI**: `.github/workflows/ci.yml` runs the tests and clippy on pushes to master and on pull requests; releases ran clippy only.

Fixed on 2026-10-29, each with regression tests (`cargo test --workspace` and the clippy gate pass):

- **Non-atomic saves** (was verified finding 1): every file write -- a database's save, the registry, an export -- goes through `write_atomically` in `crates/fluxolap-engine/src/state.rs`: a temporary `.<name>.<pid>-<n>.saving` file next to the target, fsync, rename over it, fsync of the directory. A save cut off by a kill or a full disk leaves the previous file. Leftover temporary files are never taken for database files and are removed at start. Tests: `crates/fluxolap-engine/tests/atomic_save.rs`, `state::write_atomically_tests`.
- **Lost-update race in `save_if_dirty`** (was verified finding 2): the dirty flag is taken (atomic swap) before the snapshot and set again when the save fails, so a write during a save leaves the database dirty. The snapshot holds the dimension and cube read locks until the cells are copied (`consistent_snapshot`), so a file can't hold cells of an element it doesn't have (after a reload, the next new element got that SlotMap key and the stale cells). A per-database save lock makes two saves of one database run one after the other. Tests: `crates/fluxolap-engine/tests/save_races.rs` (the consistent snapshot has none: its window is too short to hit reliably).
- **Unload dropped writes in flight** (related, found while fixing 2): `unload` saves, then drops the database only if it is still clean and nobody else holds it, checked under the `loaded` write lock; otherwise it stays loaded (`check_unload` returns `false`, `unload` answers `DATABASE_IN_USE` after three attempts). Test: `save_races.rs`.
- **`save_all` aborts on the first error** (was verified finding 3): every loaded database and the registry are tried; the error names each failure. Test: `atomic_save.rs`.
- **Splash overwrites existing data** (was verified finding 4): stored cells that sum to 0 are no longer taken for an empty area. Only those cells are set, to `target / (sum of their combined weights)`, so the aggregate reads back as the target and no other base cell is written; refused when their weights cancel out too. Tests: `ops::tests::splash_over_*`.
- **Duplicate element positions** (was verified finding 5): `destroy_elements` renumbers the remaining elements densely in their order (`Dimension::normalize_positions`, ties by wire id); a database loaded from an older file is normalized at load. Test: `dimension::tests::a_delete_keeps_positions_dense_and_normalize_repairs_duplicates`.
- **Lock poisoning cascade**: every lock acquisition in `fluxolap-storage`, `fluxolap-engine` and `fluxolap-api` goes through `fluxolap_storage::unpoison`, which takes a poisoned lock over (logged once per process) instead of panicking on it. Test: `crates/fluxolap-engine/tests/repair_and_poison.rs`.
- **`resolve_loaded` race**: when two first accesses both load the file, the copy registered first wins and the other is dropped unused. Test: `save_races.rs`.
- **`delete_elements` leaves orphan cells at consolidated elements**: the REST API's delete clears the stored cells of every deleted element, matched exactly (attribute cubes store values on consolidated elements), not only the leaves. Files now carry a trailing format-flags section (`u32`, bit 0: no cells of deleted elements); a file without it is scanned once at load (`LoadedDatabase::repair`, about 290 ms per 5 million cells), cells of missing elements are removed and the database is marked dirty so the next save writes the flag. Test: `repair_and_poison.rs`.
- **Undo log of a whole-cube lock**: a whole-cube lock can't be rolled back, only committed, so it no longer journals anything; before, it recorded every write under it, new cells included (about 94 MB per million cells of a 6-dimension cube, copied again by a save running meanwhile). Area locks still journal. Test: `fluxolap-storage` `a_whole_cube_lock_keeps_no_undo_log_and_an_area_lock_still_does`.
- **A rebuilt registry made every database look empty** (found 2026-10-29 while testing, not in the review): a database file keeps the `DatabaseId` of the registry that wrote it, and `rebuild_registry_from_files` (registry missing or unreadable) hands out new ids. The loaded tables still carried the old id, and every lookup filters by it (`list_in_database`, `find_by_name`), so dimensions and cubes were invisible, the data still in memory and on disk. `load_database_data` now retargets a loaded file's tables to the registry's id, as a restore already did. Test: `crates/fluxolap-engine/tests/registry_rebuild.rs`.
- **Compacting an attribute cube of strings made it unreadable** (found 2026-12-13, not in the review): `provision` created the attribute cube of every new dimension without registering it with the storage, so its partition appeared at the first write, and a cube holding only strings had no columns in its numeric table. `HotTier::n_dims` read only that table, so `compact` encoded a cold run with zero dimensions and every later read of the cube panicked ("invalid value tag" in `cold.rs`). The server compacts at 2 million hot cells only, so it rarely showed; a client that compacts after loading attributes hit it at once. `provision` now registers the cubes it creates (`Storage::cube_created`), `n_dims` asks all three hot tables and then the cold run, and `compact` falls back to the paths themselves. Tests: `fluxolap-storage` `compacting_a_lazily_created_cube_of_strings_only_keeps_it_readable`, `crates/fluxolap-engine/tests/auto_provisioning.rs`.
