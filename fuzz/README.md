# gc-lite fuzz target

`cargo-fuzz` layout (one crate per repo) for the **GC core**: the
pointer-densest code of the stack.

| target | entry point | input |
|---|---|---|
| `gc_graph` | `GcHeap` + `GcRef`/`GcWeak`/scopes | an op stream: build graph → cut edges → incremental mark → sweep (major / two-phase / minor) |

The op stream is the fuzz bytes themselves (no RNG): deterministic replay is
the whole point.

## What the op stream exercises

| op (byte % 16) | action |
|---|---|
| 0,1 | allocate a node with random edges, maybe attach it to a root via `with_write_barrier` |
| 2 | allocate a root (`alloc_root_raw`) |
| 3,4 | mutate a node's edge list inside `with_write_barrier` (rewire/pop/push/clear) |
| 5 | mutate a root's edge lists inside `with_write_barrier` |
| 6 | incremental `mark(pid, small_steps)` — left mid-flight on purpose |
| 7 | full `garbage_collect` |
| 8 | explicit two-phase `sweep_unlink → sweep_drop_payloads → sweep_dispose` |
| 9 | whole-heap minor (`minor_prepare` → `mark_grays_all` → `minor_sweep_unlink`) |
| 10 | `downgrade` a live node to `GcWeak` |
| 11 | `upgrade` a weak across whatever happened in between |
| 12 | `with_new_scope` + `alloc_local` |
| 13 | direct `heap.bind(owner, child)` |
| 14 | memory-pressure knobs (`set_gc_threshold`, `set_gc_threshold_unclamped`, `set_memory_limit`) |
| 15 | read-only queries (`should_gc`, `memory_used`, `contains`, partition stats) |

Notes on what the harness deliberately does NOT do:

- No forged/raw pointers, no dangling `GcRef`: handles are pruned against the
  live set after every sweep.
- No out-of-order internal primitives (`mark_reset` / raw `mark_prepare` are
  test-only restart helpers; an arbitrary reset leaves old nodes White and
  violates the invariant `minor_prepare` asserts).
- Weak consistency is checked in the direction that is actually falsifiable:
  an `upgrade()` that returns `Some` must hand back the same node (pointer +
  payload `val` witness) and it must be in the live set. The converse is not
  asserted because the arena reuses freed addresses.

## Invariants checked on every input

- Every non-root payload is dropped **exactly once** (atomic drop counter ==
  nodes disposed by sweeps + payloads dropped by refused allocations).
- Weak upgrades never return a dead or replaced node.
- Debug builds with `gc_generations` add the generational validator
  (`dbg_assert_no_stale_old_edges`) after every minor.

## Running

With `cargo-fuzz` installed:

```sh
cargo +nightly fuzz run gc_graph -- -max_total_time=600
```

Without `cargo-fuzz` (what the nightly CI leg does; same libFuzzer engine):

```sh
./scripts/fuzz-nightly.sh 600             # release build, 10 min
FUZZ_ASAN=1 ./scripts/fuzz-nightly.sh 600 # AddressSanitizer build (nightly)
FUZZ_OFFLINE=1 ./scripts/fuzz-nightly.sh 60
```

Replaying the corpus without fuzzing: `fuzz/target/release/gc_graph -runs=0 fuzz/corpus/gc_graph`.

## Sanitizer notes

- Build with `-Cllvm-args=-asan-globals=0` when enabling AddressSanitizer
  (linkme globals mis-instrument otherwise).
- The harness is debug-assertion friendly: run it in a debug build too, since
  gc-lite's invariants (node validity, tri-color, generational validator) are
  debug-only.

## Corpus layout and regression policy

`corpus/gc_graph/` holds checked-in seeds (`01_build.bin` … `08_major_young_sweep.bin`).
Two of them are reproducers for bugs found by this target on 2026-12-29:

- `07_minor_addr_reuse.bin` — debug-validator false positive: an address
  freed by the last minor was reused by a fresh allocation while
  `dbg_minor_freed` still held the old entry, so a later major marked the
  (live) new node as "freed by the last minor". Fixed in `src/mem.rs`
  (allocation now clears the address from `dbg_minor_freed`).
- `08_major_young_sweep.bin` — real collection bug: nodes allocated while a
  mark cycle was in flight sit in the young chain; `sweep_unlink` (major)
  walked only the old chain, so white young garbage survived the sweep with
  edges into freed nodes (and the post-major "every live node is old"
  invariant broke). Fixed in `src/mark_sweep.rs`: `sweep_unlink` merges the
  young chain before sweeping.

When a fuzzer run crashes: add the reproducer to `corpus/gc_graph/`, fix the
bug, keep the seed forever.
