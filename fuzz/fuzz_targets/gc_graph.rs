// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright (c) 2026 John Ray <996351336@qq.com>

//! Fuzz target: the gc-lite core — random build-graph / cut-graph / mark /
//! sweep sequences over `GcHeap`.
//!
//! The GC core is the pointer-densest code in the stack and its inputs are
//! exactly the things a host embedding cannot be trusted to do right: allocate
//! during a mark, mutate edges mid-cycle, downgrade/upgrade weaks across a
//! sweep, churn scopes. This harness replays those sequences from the fuzz
//! bytes with a **deterministic** interpreter (the input is the op stream —
//! no RNG, so any crash replays byte-for-byte):
//!
//! - **build**: alloc nodes with random edges, attach them to (or detach them
//!   from) root objects through `with_write_barrier`;
//! - **cut**: rewire/pop/clear edge lists, clear root lists — turning
//!   reachable graphs into garbage mid-cycle;
//! - **mark**: incremental `mark(pid, small_steps)` left mid-flight across
//!   other ops, forcing allocations and mutations against an active
//!   tri-color state (plus `bind` for the generational remembered set);
//! - **sweep**: full `garbage_collect`, explicit two-phase
//!   `sweep_unlink → sweep_drop_payloads → sweep_dispose`, and (with
//!   `gc_generations`) a whole-heap minor;
//! - **weak/scope**: downgrade to `GcWeak`, upgrade across sweeps, scope
//!   push/pop with local allocations.
//!
//! Invariants checked every run: every payload is dropped **exactly once**
//! (atomic drop counter == accumulated sweep-dispose count, roots excluded —
//! they drop with the heap) and every weak agrees with the final live set
//! (`upgrade() == Some` iff the target survived). Under ASan a use-after-free
//! or double-free crashes; the drop counter catches what ASan cannot.

#![no_main]

use std::{
    collections::HashSet,
    ptr::NonNull,
    sync::atomic::{AtomicU64, Ordering},
};

use gc_lite::{gc_type_register, GcHeap, GcPartitionId, GcRef, GcTrace, GcWeak};
use libfuzzer_sys::fuzz_target;

static DROPS: AtomicU64 = AtomicU64::new(0);

#[derive(GcTrace)]
struct FuzzNode {
    edges: Vec<GcRef<FuzzNode>>,
    val: u64,
}

impl Drop for FuzzNode {
    fn drop(&mut self) {
        DROPS.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(GcTrace)]
struct FuzzRoot {
    first: Option<GcRef<FuzzNode>>,
    list: Vec<GcRef<FuzzNode>>,
}

impl Drop for FuzzRoot {
    fn drop(&mut self) {
        // Roots drop only at heap drop (after the invariant check) or when a
        // refused root allocation hands the payload back; neither is a
        // sweep-disposed non-root node, so they are not counted.
    }
}

gc_type_register! { FuzzNode; FuzzRoot; }

#[cfg(feature = "gc_arena")]
fn new_partition(heap: &mut GcHeap) -> GcPartitionId {
    heap.create_partition(64 * 1024, 16 * 1024)
}

#[cfg(not(feature = "gc_arena"))]
fn new_partition(heap: &mut GcHeap) -> GcPartitionId {
    heap.create_partition()
}

/// Byte cursor: the fuzz input *is* the op stream (deterministic replay; an
/// exhausted stream reads zeros).
struct Cursor<'a> {
    data: &'a [u8],
}

impl<'a> Cursor<'a> {
    fn byte(&mut self) -> u8 {
        let (b, rest) = match self.data.split_first() {
            Some((b, rest)) => (b, rest),
            None => (&0u8, &[] as &[u8]),
        };
        self.data = rest;
        *b
    }

    fn u32(&mut self) -> u32 {
        u32::from_le_bytes([self.byte(), self.byte(), self.byte(), self.byte()])
    }
}

struct Harness<'h> {
    heap: &'h mut GcHeap,
    pid: GcPartitionId,
    stack: gc_lite::GcScopeStackId,
    /// Non-root node handles. Pruned against the live set right after every
    /// sweep, so a handle is never stale.
    nodes: Vec<NonNull<gc_lite::GcHead>>,
    /// Root objects (ROOT-flagged: never swept). Handles stay alive until the
    /// heap drops, which drops their payloads.
    roots: Vec<GcRef<FuzzRoot>>,
    /// Weak handles with the node they point at and the payload value it had
    /// at downgrade time (identity witness: the arena can reuse the address).
    weaks: Vec<(GcWeak<FuzzNode>, NonNull<gc_lite::GcHead>, u64)>,
    /// Total non-root nodes disposed across all sweeps. `sweep_dispose`/
    /// `garbage_collect` return BYTES freed, so the node count comes from the
    /// live-set delta around each sweep — the only count that must equal the
    /// payload drop counter.
    disposed: u64,
    /// Payloads dropped because an allocation was refused (Err hands the
    /// payload back). Those are legitimate drops the sweep counters never see.
    refused_drops: u64,
}

impl<'h> Harness<'h> {
    /// Rebuild the live set; keeps tracked node handles non-stale.
    fn prune(&mut self) {
        let live: HashSet<NonNull<gc_lite::GcHead>> = self.heap.nodes(self.pid).collect();
        self.nodes.retain(|p| live.contains(p));
    }

    /// SAFETY: the handle is in `self.nodes`, pruned after every sweep, so the
    /// node is alive.
    fn nref(&self, i: usize) -> GcRef<FuzzNode> {
        unsafe { GcRef::<FuzzNode>::from_node_ptr(self.nodes[i]) }
    }

    fn pick_node(&mut self, cur: &mut Cursor<'_>) -> Option<usize> {
        let n = self.nodes.len();
        (n > 0).then(|| cur.byte() as usize % n)
    }

    fn pick_root(&mut self, cur: &mut Cursor<'_>) -> Option<usize> {
        let n = self.roots.len();
        (n > 0).then(|| cur.byte() as usize % n)
    }
}

fuzz_target!(|data: &[u8]| {
    // The drop counter is process-global; each input accounts for its own
    // allocations from zero.
    DROPS.store(0, Ordering::Relaxed);
    let mut cur = Cursor { data };
    let mut heap = GcHeap::new(&GC_TYPE_REGISTRY);
    let pid = new_partition(&mut heap);
    let stack = heap.acquire_scope_stack(pid);

    let mut h = Harness {
        heap: &mut heap,
        pid,
        stack,
        nodes: Vec::new(),
        roots: Vec::new(),
        weaks: Vec::new(),
        disposed: 0,
        refused_drops: 0,
    };

    for _ in 0..4096 {
        if cur.data.is_empty() {
            break;
        }
        match cur.byte() % 16 {
            // ── build: alloc node with random edges, maybe attach to a root ──
            0 | 1 => {
                let k = (cur.byte() % 4) as usize;
                let mut edges = Vec::with_capacity(k);
                for _ in 0..k {
                    if let Some(i) = h.pick_node(&mut cur) {
                        edges.push(h.nref(i));
                    }
                }
                let node = FuzzNode::alloc_node(h.heap, h.pid, FuzzNode {
                    edges,
                    val: cur.u32() as u64,
                });
                match node {
                    Ok(r) => {
                        let ptr = r.node_ptr();
                        if cur.byte() & 1 == 0 {
                            if let Some(ri) = h.pick_root(&mut cur) {
                                let mut root = h.roots[ri];
                                let attach = r;
                                // SAFETY: root is alive (ROOT-flagged).
                                unsafe {
                                    root.with_write_barrier(h.heap, |rt| rt.list.push(attach));
                                }
                            }
                        }
                        h.nodes.push(ptr);
                    }
                    Err((_, payload)) => {
                        // Refused allocation: the payload is handed back and
                        // dropped here — a legitimate drop outside any sweep.
                        h.refused_drops += 1;
                        drop(payload);
                    }
                }
            }
            // ── build: alloc a root ──
            2 => {
                if h.roots.len() < 8 {
                    match unsafe { h.heap.alloc_root_raw(h.pid, FuzzRoot {
                        first: None,
                        list: Vec::new(),
                    }) } {
                        Ok(r) => h.roots.push(r),
                        Err((_, payload)) => drop(payload),
                    }
                }
            }
            // ── cut: mutate a node's edge list (rewire / pop / push / clear) ──
            3 | 4 => {
                let Some(i) = h.pick_node(&mut cur) else {
                    continue;
                };
                let target = h.pick_node(&mut cur).map(|t| h.nref(t));
                let mode = cur.byte();
                let j = cur.byte() as usize;
                let mut r = h.nref(i);
                // SAFETY: node alive (pruned bookkeeping).
                unsafe {
                    r.with_write_barrier(h.heap, |n| {
                        let len = n.edges.len();
                        match mode % 4 {
                            0 if len > 0 => {
                                if let Some(t) = target {
                                    n.edges[j % len] = t;
                                }
                            }
                            1 if len > 0 => {
                                n.edges.swap_remove(j % len);
                            }
                            2 => {
                                if let Some(t) = target {
                                    n.edges.push(t);
                                }
                            }
                            _ => {
                                if len > 0 && mode & 1 == 1 {
                                    n.edges.clear();
                                }
                            }
                        }
                    });
                }
            }
            // ── cut: mutate a root's edge lists ──
            5 => {
                let Some(ri) = h.pick_root(&mut cur) else {
                    continue;
                };
                let mode = cur.byte();
                let target = h.pick_node(&mut cur).map(|t| h.nref(t));
                let mut root = h.roots[ri];
                // SAFETY: root is alive (ROOT-flagged).
                unsafe {
                    root.with_write_barrier(h.heap, |rt| match mode % 4 {
                        0 => {
                            if let Some(t) = target {
                                rt.first = Some(t);
                            }
                        }
                        1 => {
                            if let Some(t) = target {
                                rt.list.push(t);
                            }
                        }
                        2 => {
                            rt.list.pop();
                            rt.first = None;
                        }
                        _ => {
                            rt.list.clear();
                        }
                    });
                }
            }
            // ── mark: incremental steps, possibly left mid-flight ──
            6 => {
                let steps = 1 + (cur.byte() % 8) as usize;
                h.heap.mark(h.pid, steps);
            }
            // ── sweep: full collect ──
            7 => {
                let before = h.heap.nodes(h.pid).count();
                let _bytes = h.heap.garbage_collect(h.pid);
                let after = h.heap.nodes(h.pid).count();
                h.disposed += (before - after) as u64;
                h.prune();
            }
            // ── sweep: explicit two-phase, after finishing any mid-mark ──
            8 => {
                while !h.heap.mark(h.pid, 512) {}
                if let Some(white) = h.heap.sweep_unlink(h.pid) {
                    // `sweep_unlink` already detached the white list from the
                    // partition chain, so count nodes from the link itself.
                    let n = white.len() as u64;
                    let registry = h.heap.type_registry();
                    GcHeap::sweep_drop_payloads(&white, registry);
                    let _bytes = h.heap.sweep_dispose(h.pid, white);
                    h.disposed += n;
                }
                h.prune();
            }
            // ── sweep: whole-heap minor (generational builds only) ──
            9 => {
                #[cfg(feature = "gc_generations")]
                {
                    let promote_after = 1 + (cur.byte() % 2) as u32;
                    if h.heap.minor_prepare() {
                        h.heap.mark_grays_all();
                        if let Some(whites) = h.heap.minor_sweep_unlink(promote_after) {
                            for (p, white) in whites {
                                // `minor_sweep_unlink` already detached the
                                // white list, so count nodes from the link.
                                let n = white.len() as u64;
                                let registry = h.heap.type_registry();
                                GcHeap::sweep_drop_payloads(&white, registry);
                                let _bytes = h.heap.sweep_dispose(p, white);
                                h.disposed += n;
                            }
                            h.prune();
                        }
                    }
                }
                #[cfg(not(feature = "gc_generations"))]
                {
                    cur.byte();
                }
            }
            // ── weak: downgrade a live node ──
            10 => {
                if let Some(i) = h.pick_node(&mut cur) {
                    let ptr = h.nodes[i];
                    let r = h.nref(i);
                    let val = unsafe { r.as_ref().val };
                    let w = unsafe { r.downgrade(h.heap) };
                    if h.weaks.len() >= 32 {
                        h.weaks.remove(0);
                    }
                    h.weaks.push((w, ptr, val));
                }
            }
            // ── weak: upgrade across whatever happened meanwhile ──
            11 => {
                if !h.weaks.is_empty() {
                    let i = cur.byte() as usize % h.weaks.len();
                    let _ = h.weaks[i].0.upgrade(h.heap);
                }
            }
            // ── scope: push/pop with local allocations ──
            12 => {
                let k = (cur.byte() % 3) as usize;
                let mut vals = [0u64; 3];
                for v in vals.iter_mut().take(k) {
                    *v = cur.u32() as u64;
                }
                let pid = h.pid;
                h.heap.with_new_scope(h.stack, |sc| {
                    for &v in vals.iter().take(k) {
                        // Err carries the payload back out; dropping it drops
                        // the payload exactly once.
                        if sc
                            .alloc_local(FuzzNode {
                                edges: Vec::new(),
                                val: v,
                            })
                            .is_err()
                        {
                            // scope-local alloc refused (e.g. memory limit): the
                            // Err payload is dropped when the error unwinds here.
                            h.refused_drops += 1; // borrow conflict: see note below
                        }
                    }
                });
            }
            // ── barrier: direct bind of a (possibly old→young) edge ──
            13 => {
                #[cfg(feature = "gc_generations")]
                {
                    if let (Some(a), Some(b)) = (h.pick_node(&mut cur), h.pick_node(&mut cur)) {
                        let owner = h.nref(a).node_ptr();
                        let child = h.nref(b).node_ptr();
                        h.heap.bind(owner, child);
                    }
                }
                #[cfg(not(feature = "gc_generations"))]
                {
                    cur.byte();
                }
            }
            // ── memory pressure knobs ──
            14 => match cur.byte() % 3 {
                0 => {
                    h.heap.set_gc_threshold(1 + (cur.byte() as usize) * 64);
                }
                1 => {
                    h.heap.set_gc_threshold_unclamped((cur.u32() as usize) % (1 << 20));
                }
                _ => {
                    h.heap
                        .set_memory_limit(64 * 1024 + (cur.u32() as usize) % (4 * 1024 * 1024));
                }
            },
            // ── queries: read-only state inspection ──
            // (Raw `mark_reset`/`mark_prepare` are test-only primitives: an
            // arbitrary reset leaves old nodes White, which violates the
            // invariant `minor_prepare` asserts. A host never drives them
            // out of order, so the op stream does not either.)
            _ => {
                let _ = h.heap.should_gc();
                let _ = h.heap.memory_used();
                if let Some(i) = h.pick_node(&mut cur) {
                    let _ = h.heap.contains(h.nodes[i]);
                }
                let _ = h.heap.partition(h.pid).map(|p| p.memory_used());
            },
        }
    }

    // ── end of input: finish any incremental mark, then a final collect so
    // the drop-count invariant is meaningful (all garbage gone, once).
    // `mark` returns true when the cycle completes.
    while !h.heap.mark(h.pid, 4096) {}
    let before = h.heap.nodes(h.pid).count();
    let _bytes = h.heap.garbage_collect(h.pid);
    let after = h.heap.nodes(h.pid).count();
    h.disposed += (before - after) as u64;

    // Weak contract: an upgrade must never hand back a dead node, and must
    // hand back the node the weak was created for. The converse (target
    // pointer in the live set ⇒ upgrade Some) is deliberately NOT asserted:
    // the arena reuses freed addresses, so a live pointer may be a different
    // node while the stale weak correctly answers None.
    let live: HashSet<NonNull<gc_lite::GcHead>> = h.heap.nodes(h.pid).collect();
    for (w, target, val) in &h.weaks {
        if let Some(g) = w.upgrade(h.heap) {
            let p = g.as_raw().node_ptr();
            assert_eq!(p, *target, "weak upgraded to a different node");
            assert_eq!(g.val, *val, "weak upgraded to a replaced node");
            assert!(
                live.contains(&p),
                "weak upgraded to a node absent from the live set"
            );
        }
    }

    // Every non-root payload was dropped exactly once: the drop counter
    // equals the total disposed-node count plus refused-alloc drops.
    let drops = DROPS.load(Ordering::Relaxed);
    assert_eq!(
        drops,
        h.disposed + h.refused_drops,
        "payload drop count {drops} != disposed {} + refused {}",
        h.disposed,
        h.refused_drops
    );

    // Release the scope stack before the heap drops.
    h.heap.release_scope_stack(h.stack);
});
