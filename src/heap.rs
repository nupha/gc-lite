// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright (c) 2025-2026 John Ray <996351336@qq.com>

use std::{
    cell::{Cell, RefCell},
    ptr::NonNull,
};

use crate::{
    gctype::GcTypeRegistry,
    node::{GcHead, GcNodeFlag},
    partition::{GcPartition, GcPartitionId},
    scope::{GcScopeStackId, ScopeStack},
};

/// Minimum GC threshold: at least one GcHead plus the smallest possible
/// aligned payload (1 byte, aligned to GcHead's alignment).
const MIN_GC_THRESHOLD: usize = {
    const fn align_up(value: usize, align: usize) -> usize {
        let mask = align - 1;
        (value + mask) & !mask
    }
    let head_size = std::mem::size_of::<GcHead>();
    let min_payload = 1;
    let payload_align = std::mem::align_of::<GcHead>();
    head_size + align_up(min_payload, payload_align)
};

pub struct GcHeap {
    /// Registered GC data type info
    pub(super) node_dtypes: &'static GcTypeRegistry,

    /// Partition storage (indexed by `GcPartitionId`)
    pub(super) partitions: Vec<GcPartition>,
    /// Global memory usage limit for the entire heap, 0 for unlimited
    pub(super) memory_limit: usize,
    /// Global automatic GC threshold for the entire heap, 0 for disabled
    pub(super) gc_threshold: usize,
    /// Total memory used across all partitions
    pub(super) total_memory_used: usize,
    /// Weak reference list, each slot stores (version, GcHeader).
    /// The node pointer is wrapped in `Cell` to allow clearing through `&self`
    /// during `finalize_partition` — preventing use-after-free when a Drop
    /// callback upgrades a weak ref to a node whose payload was already dropped.
    pub(super) weak_slots: Vec<(u8, Cell<Option<NonNull<GcHead>>>)>,
    /// Last version used at each slot index. Outlives trimmed slots so a
    /// reused index never restarts at version 1 (which would let a stale
    /// `GcWeak` alias the new occupant).
    pub(super) weak_versions: Vec<u8>,
    /// Indices of slots whose node was cleared and may be handed out again.
    /// Kept as a stack so `downgrade` is O(1) instead of scanning `weak_slots`.
    pub(super) weak_free: RefCell<Vec<u32>>,
    /// Reusable scratch buffer for GC tracing. Holds only transient node
    /// pointers between trace calls (never GC edges/roots).
    pub(super) trace_buf: Vec<NonNull<GcHead>>,
    /// Reusable cross-partition gray-push buffer (`mark_grays`).
    pub(super) trace_cross_buf: Vec<(u16, NonNull<GcHead>)>,

    /// gc scope stack list
    pub(crate) scope_stacks: Vec<ScopeStack>, // DON'T use SmallVec here

    /// Remembered set (`gc_generations`): old nodes that may reference young
    /// nodes. Each source carries the `REMEMBERED` bit, so this list is deduped
    /// by construction. Cleared (capacity kept) at every minor/major end.
    #[cfg(feature = "gc_generations")]
    pub(super) remembered: Vec<NonNull<GcHead>>,

    /// User provided opaque raw pointer
    opaque: *mut u8,

    #[cfg(debug_assertions)]
    pub(crate) dbg_living_nodes: std::collections::HashSet<NonNull<GcHead>>,
    /// Nodes freed by the last minor collection (`gc_generations` debug
    /// validator): pointer → dtype. Cleared when the next minor starts; any
    /// root or traced child that still points at one of these addresses is a
    /// missing write barrier.
    #[cfg(all(debug_assertions, feature = "gc_generations"))]
    pub(crate) dbg_minor_freed: std::collections::HashMap<NonNull<GcHead>, u8>,
}

impl GcHeap {
    /// Debug helper: clear the last minor's freed-node set after the host has
    /// run its verification mark (before any allocation can recycle those
    /// addresses).
    #[cfg(all(debug_assertions, feature = "gc_generations"))]
    #[inline]
    pub fn dbg_clear_minor_freed(&mut self) {
        self.dbg_minor_freed.clear();
    }

    /// Debug helper: whether the node was freed by the last minor collection
    /// (`gc_generations` validator). Used by the host's own trace hooks.
    #[cfg(all(debug_assertions, feature = "gc_generations"))]
    #[inline]
    pub fn dbg_is_minor_freed(&self, node: NonNull<GcHead>) -> bool {
        self.dbg_minor_freed.contains_key(&node)
    }

    /// Debug helper: whether the node is currently tracked as a living (never
    /// freed) node. Exposed so embedders can diagnose use-after-free.
    #[cfg(debug_assertions)]
    pub fn is_dbg_living_node(&self, n: std::ptr::NonNull<GcHead>) -> bool {
        self.dbg_living_nodes.contains(&n)
    }
}

impl Drop for GcHeap {
    fn drop(&mut self) {
        // heap world is gone, dealloc all nodes live in it, regardless their status.
        log::trace!("[heap::drop]");

        // Clear all scope caches first to remove LOCAL flags from nodes.
        // This must happen BEFORE disposing partitions so that nodes are not
        // protected by scope and can be reclaimed. GcScopeState::clear() only
        // touches node flags and does not access any GcHeap fields, so it is
        // safe to call during GcHeap::drop.
        for stack in &mut self.scope_stacks {
            for s in stack.list.drain(..) {
                s.clear();
            }
        }

        // Take all nodes from all partitions to avoid self-borrow conflicts
        let all_nodes: Vec<_> = self
            .partitions
            .iter_mut()
            .map(|par| std::mem::take(&mut par.nodes))
            .collect();
        #[cfg(feature = "gc_generations")]
        let all_young: Vec<_> = self
            .partitions
            .iter_mut()
            .map(|par| std::mem::take(&mut par.young))
            .collect();

        for nodes in all_nodes {
            self.dispose_all_nodes(nodes, Self::DUMMY_DISPOSE_CALLBACK);
        }
        #[cfg(feature = "gc_generations")]
        for nodes in all_young {
            self.dispose_all_nodes(nodes, Self::DUMMY_DISPOSE_CALLBACK);
        }

        #[cfg(debug_assertions)]
        debug_assert!(
            self.dbg_living_nodes.is_empty(),
            "[O.o][heap drop] leaked nodes {:?}",
            self.dbg_living_nodes
        );
    }
}

impl GcHeap {
    pub const DUMMY_DISPOSE_CALLBACK: fn(&GcHeap, &GcHead) = |_, _| {};

    /// Create a new garbage collection heap with an explicit GC type registry.
    ///
    /// The heap starts with no partitions. Use [`create_partition`](GcHeap::create_partition)
    /// to add partitions as needed.
    pub fn new(registry: &'static GcTypeRegistry) -> Self {
        Self {
            partitions: Vec::with_capacity(1),
            memory_limit: 0,
            gc_threshold: 0,
            total_memory_used: 0,
            weak_slots: Vec::with_capacity(8),
            weak_versions: Vec::new(),
            weak_free: RefCell::new(Vec::new()),
            opaque: std::ptr::null_mut(),
            node_dtypes: registry,
            trace_buf: Vec::new(),
            trace_cross_buf: Vec::new(),
            scope_stacks: vec![ScopeStack::new(None)],
            #[cfg(feature = "gc_generations")]
            remembered: Vec::new(),

            #[cfg(debug_assertions)]
            dbg_living_nodes: std::collections::HashSet::with_capacity(128),
            #[cfg(all(debug_assertions, feature = "gc_generations"))]
            dbg_minor_freed: std::collections::HashMap::new(),
        }
    }

    #[inline(always)]
    pub const fn opaque(&self) -> *mut u8 {
        self.opaque
    }

    #[inline(always)]
    pub const fn set_opaque(&mut self, opaque: *mut u8) {
        self.opaque = opaque;
    }

    #[inline(always)]
    pub fn memory_limit(&self) -> usize {
        self.memory_limit
    }

    pub fn set_memory_limit(&mut self, limit: usize) -> usize {
        if limit == 0 {
            self.memory_limit = 0;
        } else {
            let used = self.total_memory_used;
            let applied = std::cmp::max(used, limit);
            self.memory_limit = applied;

            if self.gc_threshold > 0 && self.gc_threshold >= applied {
                let adjusted = std::cmp::max(applied - (applied >> 2), MIN_GC_THRESHOLD);
                self.gc_threshold = adjusted;
            }
        }

        self.memory_limit
    }

    #[inline(always)]
    pub fn gc_threshold(&self) -> usize {
        self.gc_threshold
    }

    pub fn set_gc_threshold(&mut self, threshold: usize) -> usize {
        if threshold > 0 && self.memory_limit > 0 {
            let capped = self.memory_limit.saturating_mul(8).saturating_div(10);
            self.gc_threshold = std::cmp::min(threshold, capped);
        } else {
            self.gc_threshold = threshold;
        }

        self.gc_threshold
    }

    /// Install an already limit-aware GC threshold without the generic
    /// 80%-of-limit clamp. Hosts that compute a reserve/min-growth policy use
    /// this so live + min_growth is not crushed into a GC storm.
    pub fn set_gc_threshold_unclamped(&mut self, threshold: usize) -> usize {
        self.gc_threshold = threshold;
        self.gc_threshold
    }

    /// Check if garbage collection is needed
    #[inline(always)]
    pub fn should_gc(&self) -> bool {
        // If GC threshold > 0 and memory usage reaches threshold, trigger GC
        // gc_threshold = 0 means automatic GC is disabled
        self.gc_threshold > 0 && self.total_memory_used >= self.gc_threshold
    }

    /// Attach a node to partition's nodes chain.
    ///
    /// This method does NOT update memory accounting — the caller is responsible
    /// for calling `update_mem_use` separately (typically done in `alloc_node_mem`).
    pub(crate) fn attach_node(&mut self, partition_id: GcPartitionId, mut node: NonNull<GcHead>) {
        let n = unsafe { node.as_mut() };
        debug_assert!(n.next.is_none());
        debug_assert_eq!(
            n.partition_id(),
            partition_id,
            "attach_node: node partition_id doesn't match"
        );

        // Generational builds attach every fresh node (root/local included) to
        // the young chain; feature-off keeps the original single-chain path.
        #[cfg(feature = "gc_generations")]
        {
            n.set_young(true);
            let par = &mut self.partitions[partition_id.0 as usize];
            let mem_before = par.memory_used;
            par.young.prepend(node);
            debug_assert_eq!(
                par.memory_used, mem_before,
                "attach_node must not change memory accounting"
            );
        }

        #[cfg(not(feature = "gc_generations"))]
        {
            let par = &mut self.partitions[partition_id.0 as usize];
            let mem_before = par.memory_used;
            par.nodes.prepend(node);
            debug_assert_eq!(
                par.memory_used, mem_before,
                "attach_node must not change memory accounting"
            );
        }
    }

    pub fn set_root_node(&mut self, mut node: NonNull<GcHead>) {
        let n = unsafe { node.as_mut() };
        if !n.is_root() {
            n.insert_flag(GcNodeFlag::ROOT);
            let pid = n.partition_id();
            let par = &mut self.partitions[pid.0 as usize];
            if par.roots_synced {
                par.roots.push(node);
            }
            if par.is_marking() {
                par.add_gray_node(node);
            }
        }
    }

    /// Check if `node` was allocated in this heap
    pub fn contains(&self, node: NonNull<GcHead>) -> bool {
        let pid = unsafe { node.as_ref().partition_id() };
        let Some(par) = self.partitions.get(pid.0 as usize) else {
            return false;
        };
        let in_nodes = par.nodes.iter().any(|p| p == node);
        #[cfg(feature = "gc_generations")]
        {
            in_nodes || par.young.iter().any(|p| p == node)
        }
        #[cfg(not(feature = "gc_generations"))]
        {
            in_nodes
        }
    }

    /// Protect node from being gc collected.
    ///
    /// 1. if node is local or root, it's protected, returns true
    /// 1. otherwise if has current scope, add node to current scope and returns true
    /// 1. can't protect, returns false
    pub fn protect_node(&mut self, scope_stack_id: GcScopeStackId, node: NonNull<GcHead>) -> bool {
        self.current_scope(scope_stack_id)
            .is_some_and(|s| s.add_non_local(node))
    }

    /// Protect nodes from being gc collected, for each node do following steps:
    ///
    /// 1. if node is local or root, do nothing
    /// 1. if has current scope, add node to current scope
    /// 1. can't protect, returns false
    pub fn protect_nodes_iter(
        &mut self,
        scope_stack_id: GcScopeStackId,
        nodes: impl Iterator<Item = NonNull<GcHead>>,
    ) {
        if let Some(s) = self.current_scope(scope_stack_id) {
            for n in nodes {
                s.add_non_local(n);
            }
        }
    }

    /// Protect nodes from being gc collected, for each node do following steps:
    ///
    /// 1. if node is local or root, do nothing
    /// 1. if has current scope, add node to current scope
    /// 1. can't protect, returns false
    pub fn protect_nodes(&mut self, scope_stack_id: GcScopeStackId, nodes: &[NonNull<GcHead>]) {
        self.protect_nodes_iter(scope_stack_id, nodes.iter().copied());
    }

    /// Subtract memory from a partition in one batch (sweep path).
    pub(crate) fn release_mem_use(&mut self, id: GcPartitionId, amount: usize) -> usize {
        if amount == 0 {
            return self.partitions[id.0 as usize].memory_used;
        }
        let par = &mut self.partitions[id.0 as usize];
        debug_assert!(
            par.memory_used >= amount,
            "release_mem_use: partition memory underflow ({} < {})",
            par.memory_used,
            amount,
        );
        debug_assert!(
            self.total_memory_used >= amount,
            "release_mem_use: global memory underflow ({} < {})",
            self.total_memory_used,
            amount,
        );
        par.memory_used -= amount;
        self.total_memory_used -= amount;
        par.memory_used
    }

    /// Update memory usage with rollup to parent partitions
    pub(crate) fn update_mem_use(&mut self, id: GcPartitionId, delta: i32) -> usize {
        let par = &mut self.partitions[id.0 as usize];
        if delta >= 0 {
            let d = delta as usize;
            par.memory_used += d;
            self.total_memory_used += d;
            par.memory_used
        } else {
            let d = (-delta) as usize;
            debug_assert!(
                par.memory_used >= d,
                "update_mem_use: partition memory underflow ({} < {})",
                par.memory_used,
                d,
            );
            debug_assert!(
                self.total_memory_used >= d,
                "update_mem_use: global memory underflow ({} < {})",
                self.total_memory_used,
                d,
            );
            par.memory_used -= d;
            self.total_memory_used -= d;
            par.memory_used
        }
    }

    #[inline(always)]
    pub const fn memory_used(&self) -> usize {
        self.total_memory_used
    }

    /// Access the static type registry for this heap.
    ///
    /// The returned reference is `'static` (the registry lives for the
    /// program's lifetime) and can be held across `&mut self` borrows.
    /// Callers use it to invoke `drop_fn` on node payloads *outside* of
    /// any `&mut GcHeap` scope, avoiding aliasing UB.
    #[inline(always)]
    pub const fn type_registry(&self) -> &'static GcTypeRegistry {
        self.node_dtypes
    }
}

#[cfg(test)]
mod heap_tests {
    use crate::{GcRef, GcTraceCtx, node::GcNode, trace::GcTrace};

    use super::*;

    // `create_partition` takes no parameters when `gc_arena` is disabled.
    #[cfg(feature = "gc_arena")]
    fn new_partition(heap: &mut GcHeap) -> GcPartitionId {
        heap.create_partition(64 * 1024, 16 * 1024)
    }

    #[cfg(not(feature = "gc_arena"))]
    fn new_partition(heap: &mut GcHeap) -> GcPartitionId {
        heap.create_partition()
    }

    /// Two-phase sweep helper: unlink → drop payloads → dispose.
    fn two_phase_sweep(heap: &mut GcHeap, pid: GcPartitionId) -> usize {
        if let Some(white) = heap.sweep_unlink(pid) {
            let registry = heap.type_registry();
            GcHeap::sweep_drop_payloads(&white, registry);
            heap.sweep_dispose(pid, white)
        } else {
            0
        }
    }

    #[derive(Debug)]
    struct Node {
        next: Option<GcRef<Node>>,
        #[expect(dead_code)]
        value: i32,
    }

    impl GcTrace for Node {
        fn trace(&self, tr: &mut GcTraceCtx) {
            if let Some(next) = self.next {
                tr.add(next);
            }
        }
    }

    crate::gc_type_register! {
        Node, drop_pass = 0;
    }

    #[test]
    fn test_heap_with_context_alloc_and_cleanup() {
        let mut heap = GcHeap::new(&GC_TYPE_REGISTRY);
        let partition_id = new_partition(&mut heap);
        let stack_id = heap.acquire_scope_stack(partition_id);

        let _head = heap.with_new_scope(stack_id, |ctx| {
            let node = ctx
                .alloc_local(Node {
                    next: None,
                    value: 1,
                })
                .unwrap();
            ctx.clear();
            node.gc_head_ptr()
        });

        while !heap.mark(partition_id, 64) {}
        let removed_after = two_phase_sweep(&mut heap, partition_id);
        assert!(removed_after > 0);
    }

    #[test]
    fn test_memory_used_symmetry_alloc_dispose() {
        let mut heap = GcHeap::new(&GC_TYPE_REGISTRY);
        let id = new_partition(&mut heap);

        let mem_before = heap.memory_used();
        let par_mem_before = heap.partition(id).unwrap().memory_used();

        let _node = unsafe {
            heap.alloc_raw(
                id,
                Node {
                    next: None,
                    value: 42,
                },
            )
        }
        .unwrap();
        let gross_size = heap.memory_used() - mem_before;

        assert!(gross_size > 0);
        assert_eq!(
            heap.partition(id).unwrap().memory_used() - par_mem_before,
            gross_size
        );

        // Use two-phase partition removal to cleanly dispose all nodes and reclaim memory
        let link = heap.finalize_partition(id).unwrap();
        let freed = heap.dealloc_partition(id, link);
        assert_eq!(freed, gross_size);

        let mem_after = heap.memory_used();
        assert_eq!(
            mem_after, mem_before,
            "global memory should return to original after partition removal"
        );
    }

    #[test]
    fn test_memory_used_symmetry_sweep() {
        let mut heap = GcHeap::new(&GC_TYPE_REGISTRY);
        let id = new_partition(&mut heap);

        // Allocate 3 non-root nodes and 1 root node
        let mem_before = heap.memory_used();
        let par_mem_before = heap.partition(id).unwrap().memory_used();

        for i in 0..3 {
            unsafe {
                heap.alloc_raw(
                    id,
                    Node {
                        next: None,
                        value: i,
                    },
                )
            }
            .unwrap();
        }
        let _root = unsafe {
            heap.alloc_root_raw(
                id,
                Node {
                    next: None,
                    value: 99,
                },
            )
        }
        .unwrap();

        let mem_after_alloc = heap.memory_used();
        let par_mem_after_alloc = heap.partition(id).unwrap().memory_used();
        assert!(mem_after_alloc > mem_before);
        assert!(par_mem_after_alloc > par_mem_before);

        // GC should collect the 3 non-root nodes
        let freed = heap.garbage_collect(id);
        assert!(freed > 0);

        let mem_after_gc = heap.memory_used();
        let par_mem_after_gc = heap.partition(id).unwrap().memory_used();

        // Only the root node should remain
        let root_size = mem_after_alloc - mem_before - freed;
        assert_eq!(mem_after_gc, mem_before + root_size);
        assert_eq!(par_mem_after_gc, par_mem_before + root_size);

        // Remove the partition to clean up remaining root node
        let link = heap.finalize_partition(id).unwrap();
        let freed_rem = heap.dealloc_partition(id, link);
        assert_eq!(freed_rem, root_size);
        assert_eq!(heap.memory_used(), mem_before);
    }

    #[test]
    fn test_memory_used_update_mem_use_edge_cases() {
        let mut heap = GcHeap::new(&GC_TYPE_REGISTRY);
        let id = new_partition(&mut heap);

        // Normal add
        assert_eq!(heap.update_mem_use(id, 50), 50);
        assert_eq!(heap.partition(id).unwrap().memory_used(), 50);
        assert_eq!(heap.memory_used(), 50);

        // Normal subtract
        assert_eq!(heap.update_mem_use(id, -30), 20);
        assert_eq!(heap.partition(id).unwrap().memory_used(), 20);
        assert_eq!(heap.memory_used(), 20);

        // Subtract to zero
        assert_eq!(heap.update_mem_use(id, -20), 0);
        assert_eq!(heap.partition(id).unwrap().memory_used(), 0);
        assert_eq!(heap.memory_used(), 0);
    }
}
