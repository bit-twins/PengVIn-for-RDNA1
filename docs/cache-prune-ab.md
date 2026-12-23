# Over-budget shader-catalog A/B (local candidate, not a scored hardware result)

**Question:** Does reclaiming files from a previous, inactive cache identity interfere less
with the running title? This is not a shader speed change. A clean warm cache under
budget is a negative control, not the primary experiment. No change to hit/miss keys,
translation usage accounting, eviction ranking, or compiled payloads. Unlike a global
deferred queue, the old fork's translation-hit counters remain exact: its save queue
runs work synchronously on overflow, and dropping touches changes eviction order.

**CPU checks**

- Run `cargo test --locked -p pengvin-gpu --lib d3d12x::object_store::catalog::prune::tests`.
  The cases cover legacy-schema migration/query plan, publication between planning and
  deletion (including identical re-registration), multi-batch cleanup and a live copy
  of the same key in another store. No Vulkan device required by those tests.
- The old catalog keys binaries by (root,key); here `EXPLAIN QUERY PLAN SELECT root
  FROM binaries WHERE key=?` should switch from a scan to a covering search using
  `binaries_by_key`. Creating that secondary index is a **one-time migration cost**
  and uses additional disk. Report first and later launches separately.
- All root/digest enumeration and initial file probes run without a writer. Recheck
  **only missing candidates** under the SQLite writer (up to eight probes/row
  deletes per transaction), because a file may have been published between phases.
  SQLite's data_version alone need not change for an identical UPSERT. A failed
  filesystem check other than not-found is **not** an eviction.
- A background writer timeout can leave stale metadata, not deleted live payloads;
  check logs for `shader prune metadata cleanup incomplete`. This is best-effort
  metadata maintenance, not a promise of a hard upper bound on disk latency.

**Dot verification:** Using the actual Rust prune module, exact catalog schema and path helpers
in a CPU-only harness (rusqlite 0.43.0 bundled), all three tests above passed. As an
illustrative query-only check using Python SQLite, 750 equally matched key lookups in
40,000 synthetic binary rows took 1.774 s with a covering-index scan versus 0.008 s
with an indexed search. This single run excludes index-build, file I/O, write
transactions and frame time; it is not an FPS or end-to-end trim claim.

**Paired die58 test** (do not touch installed binaries or the player's cache)

1. Use two build directories or existing known-good binaries: baseline `0dd61cb`
   and this branch only. Same release profile, compiler, driver/ICD, route, seed,
   clocks, 8 GiB card, 1080p output, internal 1280x720, identical quality and FG off.
2. With the application stopped, snapshot the *whole* shader cache, with an active
   identity and at least one old idle identity with enough evictable .sobj/.zst
   files. Copy SQLite/WAL as one quiescent set. Preserve **internal** hard links:
   `cp -a --reflink=auto "$SOURCE_CACHE" "$EMPTY_TRIAL_PATH"` (destination must
   not already exist). Do not use hard links *back to* the source. Restore a
   fresh identical snapshot for **each** trial. Use an offline throwaway copy.
3. Point each trial's `[paths] cache` at its own copy. In the *test* config only
   set `[run] shader_cache = "512M"` if that snapshot can actually be trimmed
   to ~512 MiB, or choose one fixed cap just below its starting on-disk size.
   `shader-objects/budget.bin` memoizes the last check for 600 s when the limit
   matches. On the disposable master snapshot move it aside *once* before
   making trial copies, or use a different cap. Active-store bytes are protected.
4. Run at least three alternating pairs (AB, BA, AB) using the host's existing
   accepted route command. Do not run two GPU processes at once. Validate the
   same starting catalog/idle identity, effective cap, `shader cache budget`
   and `shader cache trimmed` timestamps, bytes and comparable nonzero
   `evicted` counts. A missing trim or mismatched workload invalidates the pair.
   Cold migration: also record process start → first present and peak disk use;
   isolate steady trim by testing upgraded snapshots with the index already built.
5. Compare trim elapsed time and frame p95/p99/max and >100 ms stalls **during**
   the trim and for an equal post-trim interval; also log time to first present,
   route mean FPS, warm misses, shader errors, busy/locked warnings and rejected
   runs. If trimming ends before presentations, report startup time only. Check
   `PRAGMA quick_check` on both quiescent cache copies and a warm reopen. Repeat
   with an identical comfortably under-budget cache as negative control.
   Reject on wrong cache hits, lost re-saves, new failures, or reproducible tail
   regression. No claim of a steady-FPS gain without paired hardware results.
