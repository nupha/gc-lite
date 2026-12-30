// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright (c) 2025-2026 John Ray <996351336@qq.com>

use std::ptr::NonNull;

#[cfg(feature = "gc_arena")]
use crate::node::GcNodeFlag;
use crate::{
    GcHeap,
    gctype::GcTypeRegistry,
    node::{GcHead, GcNode, GcRef, GcTriColor},
    node_link::GcNodeLink,
    partition::GcPartitionId,
    trace::{GcDirectMark, GcTraceCtx},
};

impl GcHeap {
    pub fn add_gray_node(&mut self, node: NonNull<GcHead>) {
        #[cfg(all(debug_assertions, feature = "gc_generations"))]
        debug_assert!(
            !self.dbg_minor_freed.contains_key(&node),
            "a live root still points at a node freed by the last minor: {:?} (dtype {:?})",
            node,
            self.dbg_minor_freed.get(&node)
        );

        if unsafe { node.as_ref().color() } != GcTriColor::Black {
            let pid = unsafe { node.as_ref().partition_id() };
            self.partitions[pid.0 as usize].add_gray_node(node);
        }
    }

    /// Add a **root** node to the gray list even if it is already Black.
    ///
    /// A minor must descend root containers (contexts, shape registry entries,
    /// jobs, user state) so their young children are found: an old container is
    /// Black during a minor, and [`add_gray_node`](Self::add_gray_node) would
    /// skip it entirely. Old children of the container are still skipped when
    /// its children are traced.
    #[cfg(feature = "gc_generations")]
    pub fn add_gray_node_force(&mut self, mut node: NonNull<GcHead>) {
        #[cfg(all(debug_assertions, feature = "gc_generations"))]
        debug_assert!(
            !self.dbg_minor_freed.contains_key(&node),
            "a live root still points at a node freed by the last minor: {:?} (dtype {:?})",
            node,
            self.dbg_minor_freed.get(&node)
        );

        unsafe {
            node.as_mut().set_color(GcTriColor::Gray);
        }
        let pid = unsafe { node.as_ref().partition_id() };
        self.partitions[pid.0 as usize].add_gray_node(node);
    }

    /// Check whether the partition that `node` belongs to is currently marking.
    #[inline]
    pub(crate) unsafe fn is_node_partition_marking<T: GcNode>(&self, node: GcRef<T>) -> bool {
        let pid = unsafe { node.head_ptr.as_ref().partition_id() };
        self.partitions[pid.0 as usize].is_marking()
    }

    pub fn mark_reset(&mut self, partition_id: GcPartitionId) {
        let par = &mut self.partitions[partition_id.0 as usize];
        par.set_marking(false);

        // Drain gray list and clear flags so stale GRAY_LISTED bits
        // don't affect the next marking cycle.
        for mut n in par.gray_list.drain(..) {
            unsafe {
                n.as_mut().set_gray_listed(false);
            }
        }

        // `gc_generations`: young nodes are always White between a minor's
        // sweep and the next minor/major (minor_prepare colors them), so only
        // the old chain needs resetting here.
        for n in par.nodes_mut() {
            n.set_color(GcTriColor::White);
        }
    }

    pub fn mark_prepare(&mut self, partition_id: GcPartitionId) {
        if (partition_id.0 as usize) >= self.partitions.len() {
            return;
        }

        // If the target partition is already marking, no-op (its gray_list
        // is being processed by mark_grays).
        if self.partitions[partition_id.0 as usize].is_marking() {
            return;
        }

        // A full (major) cycle sees a single old generation: merge the young
        // chain first so the unchanged full-collection body below covers it.
        #[cfg(feature = "gc_generations")]
        self.merge_young();

        // Set ALL partitions to marking mode so that cross-partition
        // references can be pushed into any partition's gray_list.
        for par in &mut self.partitions {
            par.set_marking(true);
        }

        #[cfg(feature = "gc_generations")]
        {
            // Seed roots from ALL partitions.
            for i in 0..self.partitions.len() {
                let has_pending_grays = !self.partitions[i].gray_list.is_empty();
                let par = &mut self.partitions[i];

                for mut n in par.nodes.iter() {
                    let node = unsafe { n.as_mut() };
                    if node.is_root_or_local() {
                        node.set_color(GcTriColor::Gray);
                        if !has_pending_grays {
                            node.set_gray_listed(true);
                            par.gray_list.push(n);
                        }
                    } else if !has_pending_grays {
                        node.set_color(GcTriColor::White);
                    }
                }

                if has_pending_grays {
                    // Pending gray nodes already exist; only add root/LOCAL
                    // nodes that are not already in the gray list.
                    for mut n in par.nodes.iter() {
                        let node = unsafe { n.as_mut() };
                        if node.is_root_or_local() {
                            node.set_color(GcTriColor::Gray);
                            if !node.is_gray_listed() {
                                node.set_gray_listed(true);
                                par.gray_list.push(n);
                            }
                        }
                    }
                }
            }
        }

        #[cfg(not(feature = "gc_generations"))]
        {
            // Non-generational sweep_unlink resets survivors to White and fresh
            // nodes start White, so we only need to seed roots/LOCALs. Roots are
            // tracked per partition (with a one-time scan for raw test-flag use),
            // and every LOCAL node lives in some active scope cache.
            let partitions = &mut self.partitions;
            for par in partitions.iter_mut() {
                if !par.roots_synced {
                    par.roots.clear();
                    let mut cur = par.nodes.head();
                    while let Some(n) = cur {
                        let hd = unsafe { n.as_ref() };
                        cur = hd.next;
                        if hd.is_root() {
                            par.roots.push(n);
                        }
                    }
                    // Old node-chain order is newest-first; keep that seeding
                    // order with roots stored oldest-first as they are appended.
                    par.roots.reverse();
                    par.roots_synced = true;
                }
                for idx in (0..par.roots.len()).rev() {
                    let mut n = par.roots[idx];
                    let node = unsafe { n.as_mut() };
                    node.set_color(GcTriColor::Gray);
                    if !node.is_gray_listed() {
                        node.set_gray_listed(true);
                        par.gray_list.push(n);
                    }
                }
            }

            let partitions = &mut self.partitions;
            let scope_stacks = &self.scope_stacks;
            for stack in scope_stacks {
                for state in &stack.list {
                    for &n in state.cached_nodes() {
                        let mut n = n;
                        let hd = unsafe { n.as_ref() };
                        if !hd.is_root_or_local() {
                            continue;
                        }
                        let pid = hd.partition_id();
                        if let Some(par) = partitions.get_mut(pid.0 as usize)
                            && par.is_marking()
                        {
                            let node = unsafe { n.as_mut() };
                            node.set_color(GcTriColor::Gray);
                            if !node.is_gray_listed() {
                                node.set_gray_listed(true);
                                par.gray_list.push(n);
                            }
                        }
                    }
                }
            }
        }
    }

    pub fn mark_grays(&mut self, partition_id: GcPartitionId, max_steps: usize) -> bool {
        if max_steps == 0 {
            return false;
        }

        // Pre-acquire the opaque pointer and type registry so we don't need &self
        // while holding a mutable borrow on the partition.
        let opaque = self.opaque();
        let node_dtypes: *const crate::gctype::GcTypeRegistry = self.node_dtypes;
        let pid_idx = partition_id.0 as usize;

        if !self.partitions[pid_idx].gray_list.is_empty() {
            let mut cross_buffer = std::mem::take(&mut self.trace_cross_buf);
            cross_buffer.clear();
            let gray_ptr: *mut Vec<NonNull<GcHead>> = &mut self.partitions[pid_idx].gray_list;
            let cross_ptr: *mut Vec<(u16, NonNull<GcHead>)> = &mut cross_buffer;
            let mut gcx = GcTraceCtx {
                traced_nodes: Vec::new(),
                opaque,
                direct_mark: Some(GcDirectMark {
                    gray_list: gray_ptr,
                    cross_buffer: cross_ptr,
                    partition_id,
                }),
                _mark: std::marker::PhantomData,
                #[cfg(all(debug_assertions, feature = "gc_generations"))]
                dbg_freed: Some(std::ptr::from_ref(&self.dbg_minor_freed)),
                #[cfg(all(debug_assertions, feature = "gc_generations"))]
                dbg_owner: None,
            };
            let mut cnt = 0;

            while let Some(mut node_ptr) = self.partitions[pid_idx].gray_list.pop() {
                #[cfg(all(debug_assertions, feature = "gc_generations"))]
                {
                    gcx.dbg_owner = Some(node_ptr);
                }
                let node = unsafe { node_ptr.as_mut() };
                // Clear gray_listed flag when popping (O(1) instead of O(n) contains)
                node.set_gray_listed(false);

                if node.color() == GcTriColor::Gray {
                    if cnt >= max_steps {
                        self.partitions[pid_idx].gray_list.push(node_ptr);
                        cross_buffer.clear();
                        self.trace_cross_buf = std::mem::take(&mut cross_buffer);
                        return false;
                    }

                    unsafe {
                        let dtype = node_ptr.as_ref().dtype() as usize;
                        let info = &(*node_dtypes).type_info_list[dtype];
                        (info.trace_fn)(node_ptr, &mut gcx);
                    }

                    if !cross_buffer.is_empty() {
                        for (cpid, node) in cross_buffer.drain(..) {
                            self.partitions[cpid as usize].gray_list.push(node);
                        }
                    }

                    // Mark current node as black.
                    node.set_color(GcTriColor::Black);

                    cnt += 1;
                }
            }

            cross_buffer.clear();
            self.trace_cross_buf = std::mem::take(&mut cross_buffer);
        }

        true
    }

    /// Drain every partition's gray list to a fixed point (`gc_generations`).
    ///
    /// A minor marks the whole young generation, so children pushed into another
    /// partition's gray list must be processed too. Loops because draining one
    /// partition can push new grays into partitions already visited.
    #[cfg(feature = "gc_generations")]
    pub fn mark_grays_all(&mut self) {
        let count = self.partitions.len();
        loop {
            let mut pending = false;
            for i in 0..count {
                if self.partitions[i].gray_list.is_empty() {
                    continue;
                }
                pending = true;
                self.mark_grays(GcPartitionId(i as u16), usize::MAX);
            }
            if !pending {
                return;
            }
        }
    }

    pub fn mark(&mut self, partition_id: GcPartitionId, max_steps: usize) -> bool {
        self.mark_prepare(partition_id);
        if max_steps > 0 {
            self.mark_grays(partition_id, max_steps)
        } else {
            false
        }
    }

    /// Merge every partition's young chain into its old chain and clear the
    /// remembered set.
    ///
    /// `mark_prepare` calls this before a full cycle, so a major is simply
    /// "merge + the existing full collection". It is also safe to call
    /// explicitly before a major; an empty young chain makes it a no-op.
    #[cfg(feature = "gc_generations")]
    pub fn merge_young(&mut self) {
        for par in &mut self.partitions {
            let young = std::mem::take(&mut par.young).into_inner();
            let Some(head) = young else {
                continue;
            };

            // Promote the whole young chain while walking, then splice it in
            // front of the old one (keeps the newest-first order).
            let mut tail = head;
            loop {
                unsafe {
                    tail.as_mut().promote_to_old();
                    match tail.as_ref().next {
                        Some(next) => tail = next,
                        None => break,
                    }
                }
            }
            unsafe {
                tail.as_mut().next = par.nodes.head();
            }
            par.nodes = GcNodeLink::new(Some(head));
        }
        // No old→young edge can remain once the young chain is gone.
        self.clear_remembered();
    }

    /// Clear the remembered set (capacity capped) and the `REMEMBERED` bit on
    /// every source.
    ///
    /// Callers guarantee the sources are still alive: a minor never sweeps old
    /// nodes, and a major clears the set before its sweep.
    #[cfg(feature = "gc_generations")]
    fn clear_remembered(&mut self) {
        for mut src in self.remembered.drain(..) {
            unsafe {
                src.as_mut().set_remembered(false);
            }
        }
        // The remembered set is invisible to `memory_limit`. Cap the buffer a
        // spike leaves behind so it cannot pin memory between collections.
        if self.remembered.capacity() > 256 {
            self.remembered.shrink_to(256);
        }
    }

    /// Drop remembered sources that would dangle once `partition_id` is freed:
    /// sources living in it and sources (in other partitions) with a child in
    /// it. Must run before the partition's nodes are deallocated so child
    /// partition ids are still readable; sources inside the partition are not
    /// traced because their payloads were already dropped by the finalize pass.
    ///
    /// Detaching all live references to a partition before freeing it is the
    /// host's job: this is a best-effort cleanup of the GC's own bookkeeping.
    /// Dropping an incoming source also loses its other (dangling-free) edges.
    #[cfg(feature = "gc_generations")]
    pub(super) fn purge_remembered_for_partition(&mut self, partition_id: GcPartitionId) {
        let sources = std::mem::take(&mut self.remembered);
        let mut kept = Vec::with_capacity(sources.len());
        let mut gcx = GcTraceCtx {
            traced_nodes: Vec::with_capacity(8),
            opaque: self.opaque(),
            direct_mark: None,
            _mark: std::marker::PhantomData,
            #[cfg(all(debug_assertions, feature = "gc_generations"))]
            dbg_freed: None,
            #[cfg(all(debug_assertions, feature = "gc_generations"))]
            dbg_owner: None,
        };
        for mut src in sources {
            let dead = unsafe { src.as_ref().partition_id() } == partition_id;
            let dangling = dead || {
                gcx.traced_nodes.clear();
                self.trace_node(src, &mut gcx);
                gcx.traced_nodes
                    .iter()
                    .any(|child| unsafe { child.as_ref().partition_id() == partition_id })
            };
            if dangling {
                unsafe { src.as_mut().set_remembered(false) };
            } else {
                kept.push(src);
            }
        }
        self.remembered = kept;
    }

    /// Prepare a minor collection of the **whole heap** (`gc_generations`).
    ///
    /// Every partition's young chain is colored (ROOT/LOCAL/age>0 → Gray, the
    /// rest → White) and the remembered old→young edges are traced, so a minor
    /// never depends on a node living in a specific partition. The old chains
    /// are **not** recolored: the generational invariant is "every old node is
    /// Black", so old children reached from a remembered source are skipped by
    /// `add_gray_node`.
    ///
    /// Returns `false` when a partition is still mid-mark (a partial major must
    /// finish first: its old chain is not Black yet).
    ///
    /// Afterwards the caller traces its runtime roots, drains every partition's
    /// gray list with [`mark_grays_all`](Self::mark_grays_all), and finishes
    /// with [`minor_sweep_unlink`](Self::minor_sweep_unlink).
    #[cfg(feature = "gc_generations")]
    pub fn minor_prepare(&mut self) -> bool {
        if self.partitions.iter().any(|par| par.is_marking()) {
            return false;
        }
        for par in &mut self.partitions {
            par.set_marking(true);
        }

        // The previous minor's freed set has been verified; start a new round.
        #[cfg(all(debug_assertions, feature = "gc_generations"))]
        self.dbg_minor_freed.clear();

        for par in &mut self.partitions {
            // Safety invariant for "old nodes never enter the gray list".
            #[cfg(debug_assertions)]
            for n in par.nodes.iter() {
                debug_assert_eq!(
                    unsafe { n.as_ref().color() },
                    GcTriColor::Black,
                    "minor_prepare: old node is not black: {:?}",
                    unsafe { n.as_ref() }
                );
            }

            // Color the young chain and seed its roots. Age-1 survivors are roots
            // for this cycle: the remembered set only has to cover old→age-0
            // edges, so it can still be cleared at the end of the minor.
            for mut n in par.young.iter() {
                unsafe {
                    let node = n.as_mut();
                    if node.is_root_or_local() || node.age() > 0 {
                        node.set_color(GcTriColor::Gray);
                        if !node.is_gray_listed() {
                            node.set_gray_listed(true);
                            par.gray_list.push(n);
                        }
                    } else {
                        node.set_color(GcTriColor::White);
                    }
                }
            }
        }

        // Re-trace remembered old→young edges. Sources are old (Black), so
        // they are traced directly instead of entering the gray list.
        let sources = std::mem::take(&mut self.remembered);
        let mut gcx = GcTraceCtx {
            traced_nodes: std::mem::take(&mut self.trace_buf),
            opaque: self.opaque(),
            direct_mark: None,
            _mark: std::marker::PhantomData,
            #[cfg(all(debug_assertions, feature = "gc_generations"))]
            dbg_freed: Some(std::ptr::from_ref(&self.dbg_minor_freed)),
            #[cfg(all(debug_assertions, feature = "gc_generations"))]
            dbg_owner: None,
        };
        gcx.traced_nodes.clear();
        for src in sources.iter().copied() {
            gcx.traced_nodes.clear();
            #[cfg(all(debug_assertions, feature = "gc_generations"))]
            {
                gcx.dbg_owner = Some(src);
            }
            self.trace_node(src, &mut gcx);
            while let Some(child) = gcx.traced_nodes.pop() {
                unsafe {
                    if child.as_ref().color() != GcTriColor::Black {
                        let pid = child.as_ref().partition_id();
                        if self.partitions[pid.0 as usize].is_marking() {
                            self.partitions[pid.0 as usize].add_gray_node(child);
                        }
                    }
                }
            }
        }
        gcx.traced_nodes.clear();
        self.trace_buf = std::mem::take(&mut gcx.traced_nodes);
        // Keep the Vec (and its capacity) until the minor finishes.
        self.remembered = sources;
        true
    }

    /// Finish a completed minor cycle for the whole heap by splitting each
    /// partition's young chain: white non-root nodes are returned (per
    /// partition) for the usual drop/dispose pass. Survivors stay young until
    /// they have survived `promote_after` minors, then are promoted to that
    /// partition's old chain.
    ///
    /// Promotion is **transitive down young edges**: when a node `o` becomes
    /// old, every young node it references becomes old too, recursively. Those
    /// edges were created while `o` was young, so no write barrier recorded
    /// them; leaving the children young would put an unremembered old→young
    /// edge into the heap, which minor GC cannot see. The children were traced
    /// by this minor's mark, so they are survivors (White children are never
    /// promoted).
    ///
    /// Returns `None` when some partition's minor mark cycle is not complete.
    /// On success every young chain contains only age>0 survivors and the
    /// remembered set is cleared (aged survivors are rooted by the next minor;
    /// old→age-0 edges are recorded by `bind`).
    ///
    /// No allocation may happen between `minor_prepare` and this call: a node
    /// allocated mid-minor would still be White and be swept as garbage.
    #[cfg(feature = "gc_generations")]
    pub fn minor_sweep_unlink(
        &mut self,
        promote_after: u32,
    ) -> Option<Vec<(GcPartitionId, GcNodeLink)>> {
        if self
            .partitions
            .iter()
            .any(|par| !(par.is_marking() && par.gray_list.is_empty()))
        {
            return None;
        }

        let promote_after = promote_after.max(1);

        // Split every partition's young chain into dead (white) nodes and live
        // survivors. The survivors are collected in a Vec so the promotion
        // closure below can run over the whole heap before the chains are
        // rebuilt (a promoted node's children may live in another partition).
        let mut whites = Vec::new();
        let mut survivors: Vec<Vec<NonNull<GcHead>>> = Vec::with_capacity(self.partitions.len());
        for i in 0..self.partitions.len() {
            let par = &mut self.partitions[i];
            par.set_marking(false);

            let mut current = std::mem::take(&mut par.young).into_inner();
            let mut white_head: Option<NonNull<GcHead>> = None;
            let mut white_tail: Option<NonNull<GcHead>> = None;
            let mut alive = Vec::new();

            while let Some(mut this) = current {
                unsafe {
                    let next = this.as_mut().next;
                    let hd = this.as_mut();
                    hd.next = None;

                    let is_white = hd.color() == GcTriColor::White && !hd.is_root_or_local();
                    if is_white {
                        #[cfg(all(debug_assertions, feature = "gc_generations"))]
                        self.dbg_minor_freed.insert(this, hd.dtype());
                        match white_tail {
                            Some(mut tail) => tail.as_mut().next = Some(this),
                            None => white_head = Some(this),
                        }
                        white_tail = Some(this);
                    } else {
                        alive.push(this);
                    }

                    current = next;
                }
            }

            if white_head.is_some() {
                whites.push((GcPartitionId(i as u16), GcNodeLink::new(white_head)));
            }
            survivors.push(alive);
        }

        // Seed promotion with the survivors that lived long enough, then walk
        // their traced children: any young child of an old node is an
        // unrecorded old→young edge, so it must become old with its parent.
        // White children are not promoted: this minor already decided they are
        // garbage. The `promoted` set keeps cycles and shared children linear.
        let mut promoted = std::collections::HashSet::<NonNull<GcHead>>::new();
        let mut work: Vec<NonNull<GcHead>> = Vec::new();
        for alive in &survivors {
            for &node in alive {
                let survived = unsafe { node.as_ref().age() } + 1;
                if survived >= promote_after && promoted.insert(node) {
                    work.push(node);
                }
            }
        }

        if !work.is_empty() {
            let mut gcx = self.create_trace_ctx(32);
            while let Some(node) = work.pop() {
                gcx.traced_nodes.clear();
                #[cfg(all(debug_assertions, feature = "gc_generations"))]
                {
                    gcx.dbg_owner = Some(node);
                }

                self.trace_node(node, &mut gcx);
                while let Some(child) = gcx.traced_nodes.pop() {
                    unsafe {
                        let child_ref = child.as_ref();
                        // Old children need no propagation; White young ones
                        // were rejected by the mark above.
                        if !child_ref.is_young() || child_ref.color() == GcTriColor::White {
                            continue;
                        }
                    }
                    if promoted.insert(child) {
                        work.push(child);
                    }
                }
            }
        }

        // Rebuild each partition's chains: promoted survivors move onto the
        // old chain; the rest stay young with an incremented survival age.
        for (i, alive) in survivors.into_iter().enumerate() {
            let par = &mut self.partitions[i];
            let mut promote_head: Option<NonNull<GcHead>> = None;
            let mut promote_tail: Option<NonNull<GcHead>> = None;
            let mut stay_head: Option<NonNull<GcHead>> = None;
            let mut stay_tail: Option<NonNull<GcHead>> = None;

            for mut node in alive {
                unsafe {
                    let hd = node.as_mut();
                    hd.next = None;
                    if promoted.contains(&node) {
                        // Promoted (by age or by propagation from a parent):
                        // the generation count restarts in the old generation.
                        hd.promote_to_old();
                        match promote_tail {
                            Some(mut tail) => tail.as_mut().next = Some(node),
                            None => promote_head = Some(node),
                        }
                        promote_tail = Some(node);
                    } else {
                        // Still young: remember how many minors it survived.
                        hd.set_age(hd.age() + 1);
                        match stay_tail {
                            Some(mut tail) => tail.as_mut().next = Some(node),
                            None => stay_head = Some(node),
                        }
                        stay_tail = Some(node);
                    }
                }
            }

            // O(1) promotion: splice the survivors onto the old chain.
            if let (Some(head), Some(mut tail)) = (promote_head, promote_tail) {
                unsafe {
                    tail.as_mut().next = par.nodes.head();
                }
                par.nodes = GcNodeLink::new(Some(head));
            }
            // Age-0 survivors stay in the young chain until the next minor.
            par.young = GcNodeLink::new(stay_head);

            debug_assert!(par.gray_list.is_empty());
            #[cfg(debug_assertions)]
            for n in par.young.iter() {
                debug_assert!(
                    unsafe { n.as_ref().age() } > 0,
                    "every node left in the young chain must carry a survival age"
                );
            }
        }

        // promote-once per age: old→age-0 edges are recorded again by `bind`,
        // and age-1 survivors are rooted by the next `minor_prepare`, so the
        // remembered set can be cleared here.
        self.clear_remembered();

        // Weak slots go before any payload drop/finalize (see `sweep_unlink`).
        for (_, white) in &whites {
            self.clear_weak_slots(white);
        }

        Some(whites)
    }

    /// Phase 1 of two-phase sweep: unlink white (dead) nodes from the
    /// partition's node list WITHOUT calling `drop_fn` or disposing them.
    ///
    /// Returns the linked list of unlinked white nodes, or `None` if the
    /// mark cycle is not complete or the partition doesn't exist.
    ///
    /// Phase 1 of two-phase sweep: extract white, non-root, non-local nodes
    /// from the partition's node chain.
    ///
    /// After a completed mark phase the chain contains only Black (root/
    /// reachable) and White (unreachable) nodes. This method walks the chain,
    /// **unlinks** white non-root nodes into a returned `GcNodeLink`, and
    /// leaves the black/root nodes properly linked in the partition.
    ///
    /// The caller must then drop each returned node's payload (via the type
    /// registry's `drop_fn`) **without** holding `&mut GcHeap`, and finally
    /// call [`sweep_dispose`] to free memory and update accounting.
    ///
    /// Returns `None` if the partition is not in a post-mark state.
    pub fn sweep_unlink(&mut self, partition_id: GcPartitionId) -> Option<GcNodeLink> {
        let pid_idx = partition_id.0 as usize;
        if pid_idx >= self.partitions.len() {
            return None;
        }

        if !(self.partitions[pid_idx].is_marking() && self.partitions[pid_idx].gray_list.is_empty())
        {
            return None;
        }
        self.partitions[pid_idx].set_marking(false);

        // `gc_generations`: nodes allocated while this mark cycle was in
        // flight are still in the young chain. Merge them into the old chain
        // before sweeping — otherwise the major sweep would walk only the old
        // chain, leaving white young garbage alive (with edges into nodes the
        // sweep just freed) and breaking the post-major invariant that every
        // live node is old.
        #[cfg(feature = "gc_generations")]
        self.merge_young();

        let link0 = std::mem::take(&mut self.partitions[pid_idx].nodes).into_inner()?;

        // Walk the chain, split white non-root nodes out, keep the rest in
        // place. Survivor links are only rewritten when a dead run was skipped,
        // avoiding a next-pointer write per surviving node.
        let mut current = Some(link0);
        let mut white_head: Option<NonNull<GcHead>> = None;
        let mut white_tail: Option<NonNull<GcHead>> = None;
        let mut survivor_head: Option<NonNull<GcHead>> = None;
        let mut prev_survivor: Option<NonNull<GcHead>> = None;
        let mut need_survivor_relink = false;

        while let Some(mut this) = current {
            let (next, is_white_non_root, weak_id) = unsafe {
                let hd = this.as_ref();
                (
                    hd.next,
                    hd.color() == GcTriColor::White && !hd.is_root_or_local(),
                    hd.weak_id,
                )
            };

            if is_white_non_root {
                unsafe {
                    match white_tail {
                        Some(mut tail) => tail.as_mut().next = Some(this),
                        None => white_head = Some(this),
                    }
                }
                white_tail = Some(this);
                // Weak slots are cleared here on the same white-list pass, before
                // any payload drop/finalize can upgrade them.
                if !weak_id.is_null() {
                    self.clear_weak_slot(weak_id);
                }
                need_survivor_relink = true;
            } else {
                if prev_survivor.is_none() {
                    survivor_head = Some(this);
                } else if need_survivor_relink {
                    unsafe {
                        prev_survivor.unwrap().as_mut().next = Some(this);
                    }
                }
                need_survivor_relink = false;
                // Fold the next cycle's color reset into this pass. The
                // generational path must leave old nodes Black for minors.
                #[cfg(not(feature = "gc_generations"))]
                unsafe {
                    this.as_mut().set_color(GcTriColor::White);
                }
                prev_survivor = Some(this);
            }

            current = next;
        }

        if let Some(mut tail) = prev_survivor
            && need_survivor_relink
        {
            unsafe {
                tail.as_mut().next = None;
            }
        }
        if let Some(mut tail) = white_tail {
            unsafe {
                tail.as_mut().next = None;
            }
        }

        // Put survivors back — partition node chain is intact.
        self.partitions[pid_idx].nodes = GcNodeLink::new(survivor_head);

        debug_assert!(self.partitions[pid_idx].gray_list.is_empty());

        #[cfg(debug_assertions)]
        for n in crate::node_link::NodeLinkIter::new(white_head) {
            unsafe {
                let hd = n.as_ref();
                debug_assert_eq!(
                    hd.color(),
                    GcTriColor::White,
                    "sweep_unlink: white list contains non-white node: {:?}",
                    hd
                );
                debug_assert!(
                    !hd.is_root_or_local(),
                    "sweep_unlink: white list contains root/local node: {:?}",
                    hd
                );
            }
        }

        Some(GcNodeLink::new(white_head))
    }

    /// Drop payloads of every node in the white list.
    ///
    /// This is the safe part of two-phase sweep: it runs **without**
    /// `&mut GcHeap`, so `Drop` impls that access `RuntimePtr` are safe.
    ///
    /// Every node in the list is guaranteed to be white, non-root, and
    /// non-local (filtered by [`sweep_unlink`]).
    pub fn sweep_drop_payloads(white: &GcNodeLink, registry: &'static GcTypeRegistry) {
        for node in white.iter() {
            let dtype = unsafe { node.as_ref().dtype() } as usize;
            let info = &registry.type_info_list[dtype];
            if let Some(f) = info.drop_fn {
                unsafe {
                    f(info.payload_ptr(node).as_ptr());
                }
            }
        }
    }

    /// Phase 3 of two-phase sweep: dispose a list of white non-root nodes.
    ///
    /// Does **NOT** call `drop_fn` — the caller must have already dropped
    /// each node's payload via [`sweep_drop_payloads`].
    ///
    /// Handles: weak slot clearing, debug poisoning, memory accounting,
    /// arena hole collection, and deallocation. Processes nodes by
    /// `drop_pass` to respect destruction ordering.
    ///
    /// Returns the total bytes freed.
    pub fn sweep_dispose(&mut self, partition_id: GcPartitionId, white: GcNodeLink) -> usize {
        let registry = self.node_dtypes;
        let mut freed_bytes = 0usize;

        #[cfg(feature = "gc_arena")]
        let mut holes: Vec<crate::arena::Hole> = Vec::new();

        // Every node in `white` is already white & non-root — no color/root
        // filter needed. Just iterate by drop_pass for destruction ordering.
        let mut remaining = white;
        for &pass in registry.drop_passes {
            let mut current = remaining.into_inner();
            let mut kept_head: Option<NonNull<GcHead>> = None;
            let mut kept_tail: Option<NonNull<GcHead>> = None;

            while let Some(mut this) = current {
                unsafe {
                    current = this.as_mut().next;

                    let hd = this.as_ref();
                    let dtype = hd.dtype() as usize;
                    let info = &registry.type_info_list[dtype];

                    if info.drop_pass == pass {
                        #[cfg(debug_assertions)]
                        {
                            debug_assert_eq!(
                                hd.color(),
                                GcTriColor::White,
                                "sweep_dispose: non-white node in white list: {:?}",
                                hd
                            );
                            debug_assert!(
                                !hd.is_root_or_local(),
                                "sweep_dispose: root/local node in white list: {:?}",
                                hd
                            );
                        }

                        // sweep_unlink pre-clears weak slots; keep the idempotent
                        // check for direct callers of sweep_dispose.
                        if !hd.weak_id.is_null() {
                            self.clear_weak_slot(hd.weak_id);
                        }

                        let gross_size = info.layout_size;
                        freed_bytes += gross_size;

                        #[cfg(feature = "gc_arena")]
                        let is_arena = hd.contains_flag(GcNodeFlag::ARENA_ALLOC);
                        #[cfg(not(feature = "gc_arena"))]
                        let is_arena = false;

                        #[cfg(debug_assertions)]
                        {
                            (*this.as_ptr()).attrs = 0xDEAD_BEEF;
                            (*this.as_ptr()).next = None;
                            if is_arena {
                                self.dbg_living_nodes.remove(&this.cast());
                            }
                        }

                        if is_arena {
                            #[cfg(feature = "gc_arena")]
                            self.partitions[partition_id.0 as usize]
                                .arena
                                .as_ref()
                                .unwrap()
                                .collect_hole(&mut holes, this.cast::<u8>(), gross_size);
                        } else {
                            let layout = info.layout();
                            self.mem_dealloc(this.cast::<u8>(), layout);
                        }
                    } else {
                        // Wrong pass — keep for next iteration.
                        this.as_mut().next = None;
                        match kept_tail {
                            Some(mut tail) => tail.as_mut().next = Some(this),
                            None => kept_head = Some(this),
                        }
                        kept_tail = Some(this);
                    }
                }
            }

            remaining = GcNodeLink::new(kept_head);
            if remaining.head().is_none() {
                break;
            }
        }

        // Update memory accounting once for the whole white list instead of
        // per node (all white nodes belong to `partition_id`).
        self.release_mem_use(partition_id, freed_bytes);

        #[cfg(feature = "gc_arena")]
        if let Some(ref arena) = self.partitions[partition_id.0 as usize].arena {
            arena.finish_sweep(&mut holes);
        }

        debug_assert!(
            self.partitions[partition_id.0 as usize]
                .gray_list
                .is_empty()
        );

        // Reclaim weak-slot storage above the remaining high-water mark.
        self.trim_weak_slots();

        freed_bytes
    }

    /// Collect garbage on given partition: mark all reachable nodes, then
    /// sweep unmarked (white) nodes.
    ///
    /// ⚠️ **SAFETY CONTRACT** — this method holds `&mut GcHeap` across the
    /// payload-drop phase (unavoidable for any `&mut self` entry point), so
    /// it is only sound if no registered type's `drop_fn` re-enters the
    /// heap/runtime (i.e. no `Drop` impl derefs `RuntimePtr`). Payloads
    /// holding plain values (`Box<i32>`, `Vec<T>` without heap callbacks)
    /// are fine.
    ///
    /// Runtimes whose GC-node `Drop` impls access `RuntimePtr` (e.g.
    /// `StringImpl::drop` → atom removal) MUST use the three-step API
    /// instead — [`sweep_unlink`] + [`sweep_drop_payloads`] +
    /// [`sweep_dispose`] — so the drop phase runs with no `&mut GcHeap`
    /// alive on the stack (invisible to the borrow checker, visible to LTO).
    #[inline]
    pub fn garbage_collect(&mut self, partition_id: GcPartitionId) -> usize {
        if self.partition(partition_id).is_none() {
            return 0;
        }

        while !self.mark(partition_id, 64) {}

        if let Some(white) = self.sweep_unlink(partition_id) {
            Self::sweep_drop_payloads(&white, self.node_dtypes);
            self.sweep_dispose(partition_id, white)
        } else {
            0
        }
    }

    /// Dispose all nodes along chain
    pub(crate) fn dispose_all_nodes(
        &mut self,
        mut link: GcNodeLink,
        on_dispose: impl Fn(&GcHeap, &GcHead),
    ) -> usize {
        let call_on_dispose = !std::ptr::addr_eq(&on_dispose, &Self::DUMMY_DISPOSE_CALLBACK);
        let mut freed_bytes = 0;

        let pass_slice = self.node_dtypes.drop_passes;
        for &pass in pass_slice {
            log::trace!("[dipose_all] pass {pass}, count={}", link.len());

            let self_ptr: *mut GcHeap = self;

            link.filter_remove_with(
                |node| {
                    #[cfg(debug_assertions)]
                    unsafe {
                        node.debug_assert_node_valid(&*self_ptr);
                    }

                    let dtype = node.dtype() as usize;
                    let info = unsafe { &(*self_ptr).node_dtypes.type_info_list[dtype] };
                    info.drop_pass == pass
                },
                |node_ptr| unsafe {
                    if call_on_dispose {
                        on_dispose(&*self_ptr, node_ptr.as_ref());
                    }

                    freed_bytes += (&mut *self_ptr).dispose(node_ptr);
                },
            );

            if link.head().is_none() {
                break;
            }
        }

        debug_assert!(
            link.head().is_none(),
            "dispose_all_nodes: link still has nodes after disposal",
        );
        log::trace!("[dipose_all] done, freed {} bytes", freed_bytes);

        freed_bytes
    }
}

#[cfg(test)]
mod sweep_test {
    use super::*;
    use crate::{GcNode, GcRef};

    use crate::trace::{GcTrace, GcTraceCtx};

    /// Shorthand for creating a partition with default arena config.
    /// (`create_partition` takes no parameters when `gc_arena` is disabled.)
    #[cfg(feature = "gc_arena")]
    fn create_default_partition(heap: &mut crate::GcHeap) -> GcPartitionId {
        heap.create_partition(64 * 1024, 16 * 1024)
    }

    #[cfg(not(feature = "gc_arena"))]
    fn create_default_partition(heap: &mut crate::GcHeap) -> GcPartitionId {
        heap.create_partition()
    }

    #[derive(Debug)]
    struct MyI32(i32);

    impl GcTrace for MyI32 {
        fn trace(&self, _: &mut GcTraceCtx) {}
    }

    crate::gc_type_register! {
        MyI32, drop_pass = 0;
    }

    /// Helper function to count nodes in a partition
    fn count_nodes_in_partition(heap: &GcHeap, partition_id: GcPartitionId) -> usize {
        heap.nodes(partition_id).count()
    }

    /// Helper function to get all node pointers in a partition
    fn get_all_nodes_in_partition(
        heap: &GcHeap,
        partition_id: GcPartitionId,
    ) -> Vec<NonNull<GcHead>> {
        heap.nodes(partition_id).collect()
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

    // ── sweep_unlink / sweep_dispose tests ──────────────────────────────

    #[test]
    fn test_sweep_unlink_returns_none_when_not_marking() {
        let mut heap = GcHeap::new(&GC_TYPE_REGISTRY);
        let pid = create_default_partition(&mut heap);

        // No marking cycle started → sweep_unlink returns None.
        assert!(heap.sweep_unlink(pid).is_none());
    }

    #[test]
    fn test_sweep_unlink_returns_none_for_nonexistent_partition() {
        let mut heap = GcHeap::new(&GC_TYPE_REGISTRY);
        assert!(heap.sweep_unlink(GcPartitionId(9999)).is_none());
    }

    #[test]
    fn test_two_phase_sweep_basic() {
        let mut heap = GcHeap::new(&GC_TYPE_REGISTRY);
        let pid = create_default_partition(&mut heap);

        let objects: Vec<GcRef<MyI32>> = (0..5)
            .map(|i| unsafe { heap.alloc_raw(pid, MyI32(i)) }.unwrap())
            .collect();

        // Mark odd-indexed as root (survives GC)
        for (i, obj) in objects.iter().enumerate() {
            if i % 2 == 1 {
                unsafe {
                    let head = obj.head_ptr.as_ptr();
                    let attrs = (*head).attrs | crate::node::GcNodeFlag::ROOT.bits() as u32;
                    std::ptr::write(&mut (*head).attrs, attrs);
                }
            }
        }

        assert_eq!(count_nodes_in_partition(&heap, pid), 5);

        while !heap.mark(pid, 64) {}
        let freed = two_phase_sweep(&mut heap, pid);

        assert!(freed > 0);
        assert_eq!(
            count_nodes_in_partition(&heap, pid),
            2,
            "Only root nodes remain"
        );

        let remaining = get_all_nodes_in_partition(&heap, pid);
        let info = &GC_TYPE_REGISTRY.type_info_list[MyI32::GC_TYPE_ID as usize];
        for node in remaining {
            unsafe {
                let value = *(info.payload_ptr(node).as_ptr() as *const i32);
                assert_eq!(value % 2, 1, "Remaining nodes should have odd values");
            }
        }
    }

    #[test]
    fn test_two_phase_sweep_chain_head_removal() {
        let mut heap = GcHeap::new(&GC_TYPE_REGISTRY);
        let pid = create_default_partition(&mut heap);

        let _objects: Vec<GcRef<MyI32>> = (0..5)
            .map(|i| unsafe { heap.alloc_raw(pid, MyI32(i)) }.unwrap())
            .collect();

        let _ = unsafe { heap.alloc_root_raw(pid, MyI32(3)) }.unwrap();
        let _ = unsafe { heap.alloc_root_raw(pid, MyI32(4)) }.unwrap();

        while !heap.mark(pid, 64) {}
        let freed = two_phase_sweep(&mut heap, pid);

        assert!(freed > 0);
        assert_eq!(count_nodes_in_partition(&heap, pid), 2);

        let head = heap.partitions[pid.0 as usize].nodes.head();
        assert!(head.is_some());

        unsafe {
            let info = &GC_TYPE_REGISTRY.type_info_list[MyI32::GC_TYPE_ID as usize];
            let value = (*(info.payload_ptr(head.unwrap()).as_ptr() as *const MyI32)).0;
            assert_eq!(value, 4, "Chain head should be value 4");
        }

        let nodes = get_all_nodes_in_partition(&heap, pid);
        assert_eq!(nodes.len(), 2);

        unsafe {
            let info = &GC_TYPE_REGISTRY.type_info_list[MyI32::GC_TYPE_ID as usize];
            assert_eq!(
                (*(info.payload_ptr(nodes[0]).as_ptr() as *const MyI32)).0,
                4
            );
            assert_eq!(
                (*(info.payload_ptr(nodes[1]).as_ptr() as *const MyI32)).0,
                3
            );
        }
    }

    #[test]
    fn test_two_phase_sweep_all_removed() {
        let mut heap = GcHeap::new(&GC_TYPE_REGISTRY);
        let pid = create_default_partition(&mut heap);

        let _objects: Vec<GcRef<MyI32>> = (0..3)
            .map(|i| unsafe { heap.alloc_raw(pid, MyI32(i)) }.unwrap())
            .collect();

        while !heap.mark(pid, 64) {}
        let freed = two_phase_sweep(&mut heap, pid);

        assert!(freed > 0);
        assert_eq!(count_nodes_in_partition(&heap, pid), 0);
        assert!(heap.partitions[pid.0 as usize].nodes.head().is_none());
    }

    /// The weak slot of a white node must be gone as soon as it is unlinked —
    /// payload drops/finalizes in the same pass may still `upgrade` it, and by
    /// then the payload (or the whole node) may already be released.
    #[test]
    fn test_weak_slot_cleared_at_sweep_unlink() {
        let mut heap = GcHeap::new(&GC_TYPE_REGISTRY);
        let pid = create_default_partition(&mut heap);

        let node = unsafe { heap.alloc_raw(pid, MyI32(7)) }.unwrap();
        let weak = heap.downgrade(&node);
        assert!(weak.upgrade(&heap).is_some(), "alive before the mark");

        while !heap.mark(pid, 64) {}
        let white = heap.sweep_unlink(pid).expect("post-mark sweep");

        assert!(
            weak.upgrade(&heap).is_none(),
            "white node's weak slot must be cleared before any payload drop"
        );

        let registry = heap.type_registry();
        GcHeap::sweep_drop_payloads(&white, registry);
        heap.sweep_dispose(pid, white);
        assert!(weak.upgrade(&heap).is_none());
    }

    /// Between unlink and dispose the cleared slot can be reused by a new
    /// `downgrade` (which bumps its version); the late clear must not drop the
    /// new occupant's pointer.
    #[test]
    fn test_dispose_does_not_clobber_a_reused_weak_slot() {
        let mut heap = GcHeap::new(&GC_TYPE_REGISTRY);
        let pid = create_default_partition(&mut heap);

        let dying = unsafe { heap.alloc_raw(pid, MyI32(1)) }.unwrap();
        let dying_weak = heap.downgrade(&dying);

        while !heap.mark(pid, 64) {}
        let white = heap.sweep_unlink(pid).expect("post-mark sweep");
        assert!(dying_weak.upgrade(&heap).is_none());

        // Reuse the slot the unlink just freed (same index, next version).
        let survivor = unsafe { heap.alloc_raw(pid, MyI32(2)) }.unwrap();
        let survivor_weak = heap.downgrade(&survivor);
        assert!(survivor_weak.upgrade(&heap).is_some());

        let registry = heap.type_registry();
        GcHeap::sweep_drop_payloads(&white, registry);
        heap.sweep_dispose(pid, white);

        assert!(
            survivor_weak.upgrade(&heap).is_some(),
            "disposing the dead node must not clear a slot reused by a live one"
        );
        assert!(dying_weak.upgrade(&heap).is_none());
    }

    #[test]
    fn test_two_phase_sweep_middle_node_removal() {
        let mut heap = GcHeap::new(&GC_TYPE_REGISTRY);
        let pid = create_default_partition(&mut heap);

        let _objects: Vec<GcRef<MyI32>> = (0..5)
            .map(|i| {
                if i != 2 {
                    unsafe { heap.alloc_root_raw(pid, MyI32(i)) }.unwrap()
                } else {
                    unsafe { heap.alloc_raw(pid, MyI32(i)) }.unwrap()
                }
            })
            .collect();

        while !heap.mark(pid, 64) {}
        let freed = two_phase_sweep(&mut heap, pid);

        assert!(freed > 0);
        assert_eq!(count_nodes_in_partition(&heap, pid), 4);

        let nodes = get_all_nodes_in_partition(&heap, pid);
        let expected_values = [4, 3, 1, 0];
        let info = &GC_TYPE_REGISTRY.type_info_list[MyI32::GC_TYPE_ID as usize];
        for (i, node) in nodes.iter().enumerate() {
            unsafe {
                let value = (*(info.payload_ptr(*node).as_ptr() as *const MyI32)).0;
                assert_eq!(value, expected_values[i]);
            }
        }
    }

    #[test]
    fn test_two_phase_sweep_root_removal() {
        let mut heap = GcHeap::new(&GC_TYPE_REGISTRY);
        let pid = create_default_partition(&mut heap);

        let root_obj = unsafe { heap.alloc_raw(pid, MyI32(0)) }.unwrap();
        let _objects: Vec<GcRef<MyI32>> = (1..3)
            .map(|i| unsafe { heap.alloc_raw(pid, MyI32(i)) }.unwrap())
            .collect();
        let _ = unsafe { heap.alloc_root_raw(pid, MyI32(1)) }.unwrap();
        let _ = unsafe { heap.alloc_root_raw(pid, MyI32(1)) }.unwrap();

        while !heap.mark(pid, 64) {}
        let freed = two_phase_sweep(&mut heap, pid);

        assert!(freed > 0);
        assert_eq!(count_nodes_in_partition(&heap, pid), 2);

        let remaining = get_all_nodes_in_partition(&heap, pid);
        assert!(!remaining.contains(&root_obj.head_ptr));
    }

    #[test]
    fn test_two_phase_sweep_empty_partition() {
        let mut heap = GcHeap::new(&GC_TYPE_REGISTRY);
        let pid = create_default_partition(&mut heap);

        while !heap.mark(pid, 64) {}
        let freed = two_phase_sweep(&mut heap, pid);
        assert_eq!(freed, 0);
    }

    #[test]
    fn test_two_phase_sweep_nonexistent_partition() {
        let mut heap = GcHeap::new(&GC_TYPE_REGISTRY);
        let freed = two_phase_sweep(&mut heap, GcPartitionId(9999));
        assert_eq!(freed, 0);
    }
}

#[cfg(all(test, feature = "gc_generations"))]
mod generations_tests {
    use super::*;
    use crate::{
        GcRef,
        trace::{GcTrace, GcTraceCtx},
    };

    // `create_partition` takes no parameters when `gc_arena` is disabled.
    #[cfg(feature = "gc_arena")]
    fn new_partition(heap: &mut GcHeap) -> GcPartitionId {
        heap.create_partition(64 * 1024, 16 * 1024)
    }

    #[cfg(not(feature = "gc_arena"))]
    fn new_partition(heap: &mut GcHeap) -> GcPartitionId {
        heap.create_partition()
    }

    #[derive(Debug)]
    struct GenNode {
        child: Option<GcRef<GenNode>>,
    }

    impl GcTrace for GenNode {
        fn trace(&self, ctx: &mut GcTraceCtx) {
            if let Some(child) = self.child {
                ctx.add(child);
            }
        }
    }

    crate::gc_type_register! {
        GenNode, drop_pass = 0;
    }

    fn new_heap() -> (GcHeap, GcPartitionId) {
        let mut heap = GcHeap::new(&GC_TYPE_REGISTRY);
        let pid = new_partition(&mut heap);
        (heap, pid)
    }

    fn alloc(
        heap: &mut GcHeap,
        pid: GcPartitionId,
        child: Option<GcRef<GenNode>>,
    ) -> GcRef<GenNode> {
        GenNode::alloc_node(heap, pid, GenNode { child }).unwrap()
    }

    /// Prepare and finish a whole-heap minor, returning the freed bytes.
    fn finish_minor(heap: &mut GcHeap, promote_after: u32) -> usize {
        assert!(heap.minor_prepare(), "another partition is mid-mark");
        heap.mark_grays_all();
        let whites = heap
            .minor_sweep_unlink(promote_after)
            .expect("minor mark cycle is not complete");
        let mut freed = 0;
        for (pid, white) in whites {
            let registry = heap.type_registry();
            GcHeap::sweep_drop_payloads(&white, registry);
            freed += heap.sweep_dispose(pid, white);
        }
        freed
    }

    #[test]
    fn fresh_nodes_are_young_including_roots() {
        let (mut heap, pid) = new_heap();
        let plain = alloc(&mut heap, pid, None);
        let root = unsafe { heap.alloc_root_raw(pid, GenNode { child: None }) }.unwrap();

        assert!(unsafe { plain.node_info().is_young() });
        assert!(unsafe { root.node_info().is_young() });
        assert!(heap.partitions[0].nodes.head().is_none());
        assert_eq!(heap.partitions[0].young.len(), 2);
        // The public iterator sees both chains.
        assert_eq!(heap.nodes(pid).count(), 2);
        assert!(heap.contains(plain.node_ptr()));
    }

    #[test]
    fn bind_remembers_only_old_to_young_and_dedupes() {
        let (mut heap, pid) = new_heap();
        let mut old_root = unsafe { heap.alloc_root_raw(pid, GenNode { child: None }) }.unwrap();
        let old_root2 = unsafe { heap.alloc_root_raw(pid, GenNode { child: None }) }.unwrap();
        heap.garbage_collect(pid);

        assert!(!unsafe { old_root.node_info().is_young() });
        assert_eq!(unsafe { old_root.node_info().color() }, GcTriColor::Black);

        let y1 = alloc(&mut heap, pid, None);
        let y2 = alloc(&mut heap, pid, None);

        // old -> young: recorded once per source
        heap.bind(old_root.node_ptr(), y1.node_ptr());
        heap.bind(old_root.node_ptr(), y2.node_ptr());
        assert_eq!(heap.remembered.len(), 1);
        assert!(unsafe { old_root.node_info().is_remembered() });
        // the real payload edge the remembered trace will follow
        unsafe { old_root.as_mut() }.child = Some(y1);

        // young -> young and old -> old are not remembered
        heap.bind(y1.node_ptr(), y2.node_ptr());
        heap.bind(old_root.node_ptr(), old_root2.node_ptr());
        assert_eq!(heap.remembered.len(), 1);

        finish_minor(&mut heap, 2);

        // The remembered young child survived; it stays young for one more
        // cycle (X=2) and the set is clear.
        assert!(heap.remembered.is_empty());
        assert!(!unsafe { old_root.node_info().is_remembered() });
        assert!(unsafe { y1.node_info().is_young() });
        assert!(unsafe { y1.node_info().age() } == 1);
        assert!(heap.nodes(pid).any(|n| n == y1.node_ptr()));
        // y2 was only held by a metadata-only bind: no payload edge, collected.
        assert!(!heap.nodes(pid).any(|n| n == y2.node_ptr()));

        // Second minor: age-1 survivor is promoted.
        finish_minor(&mut heap, 2);
        assert!(!unsafe { y1.node_info().is_young() });
        assert!(unsafe { y1.node_info().age() } == 0);
        assert!(heap.nodes(pid).any(|n| n == y1.node_ptr()));
    }

    #[test]
    fn minor_defers_promotion_to_the_second_cycle() {
        let (mut heap, pid) = new_heap();
        let _garbage = alloc(&mut heap, pid, None);
        let child = alloc(&mut heap, pid, None);
        let root = unsafe { heap.alloc_root_raw(pid, GenNode { child: Some(child) }) }.unwrap();

        let freed = finish_minor(&mut heap, 2);

        assert!(freed > 0);
        // Survivors stay young with age=1 after the first minor.
        assert_eq!(heap.partitions[0].young.len(), 2);
        assert!(unsafe { root.node_info().is_young() });
        assert!(unsafe { root.node_info().age() } == 1);
        assert!(unsafe { child.node_info().age() } == 1);
        assert_eq!(heap.nodes(pid).count(), 2);

        finish_minor(&mut heap, 2);
        assert!(heap.partitions[0].young.head().is_none());
        assert!(!unsafe { root.node_info().is_young() });
        assert!(!unsafe { child.node_info().is_young() });
        assert_eq!(heap.partitions[0].nodes.len(), 2);
    }

    #[test]
    fn promotion_waits_for_the_requested_number_of_minors() {
        let (mut heap, pid) = new_heap();
        let root = unsafe { heap.alloc_root_raw(pid, GenNode { child: None }) }.unwrap();

        // X = 4: survive three minors (ages 1..3) and promote on the fourth.
        for expected_age in 1..4 {
            finish_minor(&mut heap, 4);
            assert!(unsafe { root.node_info().is_young() });
            assert_eq!(unsafe { root.node_info().age() }, expected_age);
        }
        finish_minor(&mut heap, 4);
        assert!(!unsafe { root.node_info().is_young() });
        assert_eq!(unsafe { root.node_info().age() }, 0);
        assert!(heap.partitions[0].young.head().is_none());

        // X = 1 is the original promote-once behaviour.
        let (mut heap, pid) = new_heap();
        let mail = unsafe { heap.alloc_root_raw(pid, GenNode { child: None }) }.unwrap();
        finish_minor(&mut heap, 1);
        assert!(!unsafe { mail.node_info().is_young() });
    }

    #[test]
    fn promotion_propagates_to_pre_existing_young_children() {
        let (mut heap, pid) = new_heap();

        // `parent` is old and reaches `o` through a recorded old→young edge.
        let mut parent = unsafe { heap.alloc_root_raw(pid, GenNode { child: None }) }.unwrap();
        heap.garbage_collect(pid);
        assert!(!unsafe { parent.node_info().is_young() });

        let mut o = alloc(&mut heap, pid, None);
        heap.bind(parent.node_ptr(), o.node_ptr());
        unsafe { parent.as_mut() }.child = Some(o);

        // First minor: `o` survives and stays young with age 1.
        finish_minor(&mut heap, 2);
        assert!(unsafe { o.node_info().is_young() });
        assert_eq!(unsafe { o.node_info().age() }, 1);

        // Children written while `o` was still young: these young→young edges
        // are never recorded by a write barrier. The next minor promotes `o`,
        // so `b` and its child `c` must be promoted with it (recursively).
        let c = alloc(&mut heap, pid, None);
        let b = alloc(&mut heap, pid, Some(c));
        unsafe { o.as_mut() }.child = Some(b);

        let freed = finish_minor(&mut heap, 2);
        assert_eq!(freed, 0, "the whole surviving chain is reachable");
        assert!(!unsafe { o.node_info().is_young() }, "o is promoted");
        assert!(
            !unsafe { b.node_info().is_young() },
            "a pre-existing young child must be promoted with its parent"
        );
        assert!(
            !unsafe { c.node_info().is_young() },
            "promotion must recurse through the child's own children"
        );

        // Nothing is left in the young chain, and a later minor must not free
        // the promoted subgraph (no unrecorded old→young edge survives).
        assert!(heap.partitions[0].young.head().is_none());
        let freed = finish_minor(&mut heap, 2);
        assert_eq!(freed, 0);
        assert!(heap.nodes(pid).any(|n| n == b.node_ptr()));
        assert!(heap.nodes(pid).any(|n| n == c.node_ptr()));
    }

    #[test]
    fn promotion_propagates_across_partitions() {
        let mut heap = GcHeap::new(&GC_TYPE_REGISTRY);
        let p0 = new_partition(&mut heap);
        let p1 = new_partition(&mut heap);
        let p2 = new_partition(&mut heap);

        let mut parent = unsafe { heap.alloc_root_raw(p0, GenNode { child: None }) }.unwrap();
        collect_all(&mut heap);

        // old (p0) -> o (p1) via a barrier; o survives one minor and ages.
        let mut o = alloc(&mut heap, p1, None);
        heap.bind(parent.node_ptr(), o.node_ptr());
        unsafe { parent.as_mut() }.child = Some(o);
        finish_minor(&mut heap, 2);
        assert!(unsafe { o.node_info().is_young() });

        // o -> b (p0) -> c (p2): promotion must follow young edges into every
        // partition, not just the one whose chain is being processed.
        let c = alloc(&mut heap, p2, None);
        let b = alloc(&mut heap, p0, Some(c));
        unsafe { o.as_mut() }.child = Some(b);

        let freed = finish_minor(&mut heap, 2);
        assert_eq!(freed, 0);
        assert!(!unsafe { o.node_info().is_young() });
        assert!(!unsafe { b.node_info().is_young() });
        assert!(!unsafe { c.node_info().is_young() });
        assert!(heap.partitions[0].young.head().is_none());
        assert!(heap.partitions[1].young.head().is_none());
        assert!(heap.partitions[2].young.head().is_none());
    }

    #[test]
    fn promotion_propagation_terminates_on_a_cycle() {
        let (mut heap, pid) = new_heap();

        let mut parent = unsafe { heap.alloc_root_raw(pid, GenNode { child: None }) }.unwrap();
        heap.garbage_collect(pid);

        let mut o = alloc(&mut heap, pid, None);
        heap.bind(parent.node_ptr(), o.node_ptr());
        unsafe { parent.as_mut() }.child = Some(o);
        finish_minor(&mut heap, 2); // o survives at age 1

        // o -> a -> o: the promotion closure must visit each node once.
        let a = alloc(&mut heap, pid, Some(o));
        unsafe { o.as_mut() }.child = Some(a);

        let freed = finish_minor(&mut heap, 2);
        assert_eq!(freed, 0);
        assert!(!unsafe { o.node_info().is_young() });
        assert!(!unsafe { a.node_info().is_young() });
        assert!(heap.partitions[0].young.head().is_none());
    }

    #[test]
    fn promotion_propagation_leaves_other_young_survivors_alone() {
        let (mut heap, pid) = new_heap();

        let mut parent = unsafe { heap.alloc_root_raw(pid, GenNode { child: None }) }.unwrap();
        heap.garbage_collect(pid);

        let mut o = alloc(&mut heap, pid, None);
        heap.bind(parent.node_ptr(), o.node_ptr());
        unsafe { parent.as_mut() }.child = Some(o);
        finish_minor(&mut heap, 2); // o survives at age 1
        assert_eq!(unsafe { o.node_info().age() }, 1);

        // An age-0 survivor that is unrelated to the promoted subgraph.
        let stay = unsafe { heap.alloc_root_raw(pid, GenNode { child: None }) }.unwrap();
        // An age-0 child that must follow its promoted parent.
        let child = alloc(&mut heap, pid, None);
        unsafe { o.as_mut() }.child = Some(child);

        finish_minor(&mut heap, 2);
        assert!(!unsafe { o.node_info().is_young() });
        assert!(!unsafe { child.node_info().is_young() });
        assert_eq!(
            unsafe { child.node_info().age() },
            0,
            "a propagated child starts a fresh old generation"
        );
        // The unrelated survivor stays young with an incremented age.
        assert!(unsafe { stay.node_info().is_young() });
        assert_eq!(unsafe { stay.node_info().age() }, 1);
        assert_eq!(heap.partitions[0].young.len(), 1);
        assert!(heap.nodes(pid).any(|n| n == stay.node_ptr()));
    }

    #[test]
    fn promotion_propagation_waits_for_the_configured_generation_count() {
        let (mut heap, pid) = new_heap();
        let mut o = unsafe { heap.alloc_root_raw(pid, GenNode { child: None }) }.unwrap();

        for expected_age in 1..4 {
            finish_minor(&mut heap, 4);
            assert!(unsafe { o.node_info().is_young() });
            assert_eq!(unsafe { o.node_info().age() }, expected_age);
        }

        let c = alloc(&mut heap, pid, None);
        let b = alloc(&mut heap, pid, Some(c));
        unsafe { o.as_mut() }.child = Some(b);

        // Only the fourth minor promotes o; b and c must follow it.
        finish_minor(&mut heap, 4);
        assert!(!unsafe { o.node_info().is_young() });
        assert!(!unsafe { b.node_info().is_young() });
        assert!(!unsafe { c.node_info().is_young() });
        assert!(heap.partitions[0].young.head().is_none());
    }

    #[test]
    fn promotion_propagation_stops_at_old_children() {
        let (mut heap, pid) = new_heap();

        // `old_child` is old before the rest of the subgraph exists.
        let old_child = unsafe { heap.alloc_root_raw(pid, GenNode { child: None }) }.unwrap();
        heap.garbage_collect(pid);
        assert!(!unsafe { old_child.node_info().is_young() });

        let mut o = unsafe { heap.alloc_root_raw(pid, GenNode { child: None }) }.unwrap();
        finish_minor(&mut heap, 2); // o survives at age 1
        assert_eq!(unsafe { o.node_info().age() }, 1);

        let y = alloc(&mut heap, pid, Some(old_child));
        unsafe { o.as_mut() }.child = Some(y);
        finish_minor(&mut heap, 2);

        assert!(!unsafe { o.node_info().is_young() });
        assert!(!unsafe { y.node_info().is_young() });
        // Already-old children are left untouched (not re-linked or duplicated).
        assert!(!unsafe { old_child.node_info().is_young() });
        assert_eq!(unsafe { old_child.node_info().age() }, 0);
        assert_eq!(
            heap.nodes(pid)
                .filter(|n| *n == old_child.node_ptr())
                .count(),
            1
        );
    }

    #[test]
    fn a_full_major_merges_young_first() {
        let (mut heap, pid) = new_heap();
        let _garbage = alloc(&mut heap, pid, None);
        let root = unsafe { heap.alloc_root_raw(pid, GenNode { child: None }) }.unwrap();

        let freed = heap.garbage_collect(pid);

        assert!(freed > 0);
        assert!(heap.partitions[0].young.head().is_none());
        assert!(!unsafe { root.node_info().is_young() });
        assert_eq!(heap.nodes(pid).count(), 1);
    }

    #[test]
    fn teardown_includes_unpromoted_young_nodes() {
        let (mut heap, pid) = new_heap();
        let child = alloc(&mut heap, pid, None);
        let _root = unsafe { heap.alloc_root_raw(pid, GenNode { child: Some(child) }) }.unwrap();
        let used = heap.memory_used();
        assert!(used > 0);

        let link = heap.finalize_partition_prepare(pid).unwrap();
        assert_eq!(link.len(), 2, "teardown must cover the young chain");
        let registry = heap.type_registry();
        GcHeap::sweep_drop_payloads(&link, registry);
        let freed = heap.dealloc_partition(pid, link);

        assert_eq!(freed, used);
        assert_eq!(heap.memory_used(), 0);
    }

    /// Finish every partition's in-progress mark cycle so a whole-heap minor
    /// can start from the "old nodes are Black" invariant.
    fn collect_all(heap: &mut GcHeap) {
        for pid in heap.partition_ids() {
            heap.garbage_collect(pid);
        }
    }

    #[test]
    fn minor_across_partitions_keeps_a_remembered_edge() {
        let mut heap = GcHeap::new(&GC_TYPE_REGISTRY);
        let p0 = new_partition(&mut heap);
        let p1 = new_partition(&mut heap);

        let mut old_root = unsafe { heap.alloc_root_raw(p0, GenNode { child: None }) }.unwrap();
        collect_all(&mut heap);
        assert!(!unsafe { old_root.node_info().is_young() });

        // old in p0 -> young in p1: only the remembered set covers this edge.
        let young = alloc(&mut heap, p1, None);
        heap.bind(old_root.node_ptr(), young.node_ptr());
        unsafe { old_root.as_mut() }.child = Some(young);

        let freed = finish_minor(&mut heap, 2);
        assert_eq!(freed, 0, "the young child is reachable from the old source");
        assert!(heap.nodes(p1).any(|n| n == young.node_ptr()));
        assert!(heap.remembered.is_empty());

        // The second minor promotes it onto p1's old chain.
        finish_minor(&mut heap, 2);
        assert!(!unsafe { young.node_info().is_young() });
        assert!(
            heap.partitions[1]
                .nodes
                .iter()
                .any(|n| n == young.node_ptr())
        );
    }

    #[test]
    fn minor_across_partitions_keeps_a_young_to_young_edge() {
        let mut heap = GcHeap::new(&GC_TYPE_REGISTRY);
        let p0 = new_partition(&mut heap);
        let p1 = new_partition(&mut heap);

        let garbage = alloc(&mut heap, p0, None);
        let inner = alloc(&mut heap, p0, None);
        // A young root in p1 holds a young node in p0. Young→young edges are
        // not remembered, so only walking every partition's young chain finds it.
        let _outer = unsafe { heap.alloc_root_raw(p1, GenNode { child: Some(inner) }) }.unwrap();

        let freed = finish_minor(&mut heap, 2);
        assert!(freed > 0);
        assert!(!heap.nodes(p0).any(|n| n == garbage.node_ptr()));
        assert!(heap.nodes(p0).any(|n| n == inner.node_ptr()));
    }

    #[test]
    fn dealloc_partition_purges_only_dangling_remembered_sources() {
        let mut heap = GcHeap::new(&GC_TYPE_REGISTRY);
        let p0 = new_partition(&mut heap);
        let p1 = new_partition(&mut heap);

        let mut old0 = unsafe { heap.alloc_root_raw(p0, GenNode { child: None }) }.unwrap();
        let mut old1 = unsafe { heap.alloc_root_raw(p1, GenNode { child: None }) }.unwrap();
        let mut old2 = unsafe { heap.alloc_root_raw(p0, GenNode { child: None }) }.unwrap();
        collect_all(&mut heap);

        // old0 (p0) -> y1 (p1) and old1 (p1) -> y0 (p0): two sources, one of
        // them outside the partition that is about to be torn down. old2 (p0)
        // -> y2 (p0) is unrelated and must stay remembered.
        let y1 = alloc(&mut heap, p1, None);
        heap.bind(old0.node_ptr(), y1.node_ptr());
        unsafe { old0.as_mut() }.child = Some(y1);
        let y0 = alloc(&mut heap, p0, None);
        heap.bind(old1.node_ptr(), y0.node_ptr());
        unsafe { old1.as_mut() }.child = Some(y0);
        let y2 = alloc(&mut heap, p0, None);
        heap.bind(old2.node_ptr(), y2.node_ptr());
        unsafe { old2.as_mut() }.child = Some(y2);
        assert_eq!(heap.remembered.len(), 3);

        let link = heap.finalize_partition(p1).unwrap();
        heap.dealloc_partition(p1, link);

        // old1 would dangle; old0's child y1 was freed with p1. old2 survives.
        assert_eq!(heap.remembered.len(), 1);
        assert!(!unsafe { old0.node_info().is_remembered() });
        assert!(unsafe { old2.node_info().is_remembered() });

        // The surviving partition still minors; y2 is kept by old2, y0 lost its
        // only (removed) source and is collected.
        let freed = finish_minor(&mut heap, 2);
        assert!(freed > 0, "y0 lost its only (removed) source");
        assert!(heap.nodes(p0).any(|n| n == y2.node_ptr()));
        assert!(!heap.nodes(p0).any(|n| n == y0.node_ptr()));
    }

    #[test]
    fn minor_prepare_refuses_a_partition_mid_mark() {
        let (mut heap, pid) = new_heap();
        let _other = new_partition(&mut heap);
        let _n = alloc(&mut heap, pid, None);

        // A partial major leaves every partition marking.
        while !heap.mark(pid, 64) {}
        assert!(!heap.minor_prepare());

        // Once every partition's cycle is finished, a minor is accepted again.
        collect_all(&mut heap);
        assert!(heap.minor_prepare());
    }

    #[test]
    fn minor_follows_an_old_to_young_to_young_chain_across_partitions() {
        let mut heap = GcHeap::new(&GC_TYPE_REGISTRY);
        let p0 = new_partition(&mut heap);
        let p1 = new_partition(&mut heap);

        let mut old = unsafe { heap.alloc_root_raw(p0, GenNode { child: None }) }.unwrap();
        collect_all(&mut heap);

        // old (p0) -> mid (p1) -> deep (p0), with mid->deep a young→young edge
        // that only the cross-partition gray fixed point can follow.
        let deep = alloc(&mut heap, p0, None);
        let mid = alloc(&mut heap, p1, Some(deep));
        heap.bind(old.node_ptr(), mid.node_ptr());
        unsafe { old.as_mut() }.child = Some(mid);

        let freed = finish_minor(&mut heap, 2);
        assert_eq!(freed, 0, "the whole chain is reachable");
        assert!(heap.nodes(p1).any(|n| n == mid.node_ptr()));
        assert!(heap.nodes(p0).any(|n| n == deep.node_ptr()));
    }

    #[test]
    fn minor_across_three_partitions_terminates_on_a_cycle() {
        let mut heap = GcHeap::new(&GC_TYPE_REGISTRY);
        let p0 = new_partition(&mut heap);
        let p1 = new_partition(&mut heap);
        let p2 = new_partition(&mut heap);

        // p0 root -> y1 (p1) <-> y2 (p2), plus garbage in every partition. The
        // backwards edge into p1 makes the fixed-point loop revisit an earlier
        // partition; one minor must return a white list for each partition.
        let garbage0 = alloc(&mut heap, p0, None);
        let mut y1 = alloc(&mut heap, p1, None);
        let y2 = alloc(&mut heap, p2, Some(y1));
        let garbage1 = alloc(&mut heap, p1, None);
        unsafe { y1.as_mut() }.child = Some(y2);
        let garbage = alloc(&mut heap, p2, None);
        let _root = unsafe { heap.alloc_root_raw(p0, GenNode { child: Some(y1) }) }.unwrap();

        let freed = finish_minor(&mut heap, 2);
        assert!(freed > 0);
        assert!(!heap.nodes(p0).any(|n| n == garbage0.node_ptr()));
        assert!(!heap.nodes(p1).any(|n| n == garbage1.node_ptr()));
        assert!(heap.nodes(p1).any(|n| n == y1.node_ptr()));
        assert!(heap.nodes(p2).any(|n| n == y2.node_ptr()));
        assert!(!heap.nodes(p2).any(|n| n == garbage.node_ptr()));
    }

    #[test]
    fn finishing_a_minor_caps_the_remembered_buffer() {
        let mut heap = GcHeap::new(&GC_TYPE_REGISTRY);
        let p0 = new_partition(&mut heap);
        let p1 = new_partition(&mut heap);

        let mut olds = Vec::new();
        for _ in 0..300 {
            olds.push(unsafe { heap.alloc_root_raw(p0, GenNode { child: None }) }.unwrap());
        }
        collect_all(&mut heap);
        for old in &olds {
            let young = alloc(&mut heap, p1, None);
            heap.bind(old.node_ptr(), young.node_ptr());
        }
        assert!(heap.remembered.capacity() > 256);

        finish_minor(&mut heap, 2);
        assert!(heap.remembered.is_empty());
        assert!(
            heap.remembered.capacity() <= 256,
            "remembered buffer must not pin a spike: capacity {}",
            heap.remembered.capacity()
        );
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "freed by the last minor")]
    fn validator_catches_a_missing_barrier_across_partitions() {
        let mut heap = GcHeap::new(&GC_TYPE_REGISTRY);
        let p0 = new_partition(&mut heap);
        let p1 = new_partition(&mut heap);

        let mut old_root = unsafe { heap.alloc_root_raw(p1, GenNode { child: None }) }.unwrap();
        collect_all(&mut heap);

        let young = alloc(&mut heap, p0, None);
        // Deliberate missing barrier across partitions.
        unsafe { old_root.as_mut() }.child = Some(young);

        finish_minor(&mut heap, 2); // the young child is unreachable => freed

        // The host's verification mark (all partitions) catches the stale edge.
        heap.mark(p0, 0);
        heap.mark_grays_all();
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "freed by the last minor")]
    fn validator_panics_when_an_old_object_keeps_a_young_child_without_a_barrier() {
        let (mut heap, pid) = new_heap();
        let mut old_root = unsafe { heap.alloc_root_raw(pid, GenNode { child: None }) }.unwrap();
        heap.garbage_collect(pid); // old_root is now old and Black

        let young = alloc(&mut heap, pid, None);
        // Deliberate missing barrier: the payload edge exists, but no `bind`.
        unsafe { old_root.as_mut() }.child = Some(young);

        finish_minor(&mut heap, 2); // the young child is unreachable => freed

        // The host's verification mark runs right after the minor, before any
        // allocation can recycle the address.
        while !heap.mark(pid, 64) {}
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "freed by the last minor")]
    fn validator_walks_unreachable_old_nodes() {
        let (mut heap, pid) = new_heap();
        let mut holder = alloc(&mut heap, pid, None);
        let mut root = unsafe {
            heap.alloc_root_raw(
                pid,
                GenNode {
                    child: Some(holder),
                },
            )
        }
        .unwrap();
        collect_all(&mut heap);
        assert!(!unsafe { holder.node_info().is_young() });

        // Drop the only root edge: `holder` is old but no longer reachable.
        unsafe { root.as_mut() }.child = None;

        let young = alloc(&mut heap, pid, None);
        // Deliberate missing barrier.
        unsafe { holder.as_mut() }.child = Some(young);

        finish_minor(&mut heap, 2); // young is unreachable => freed

        // The root-only mark cannot see `holder`; the old-chain walk must.
        heap.dbg_assert_no_stale_old_edges();
    }

    #[test]
    fn validator_accepts_a_bound_old_to_young_edge() {
        let (mut heap, pid) = new_heap();
        let mut holder = alloc(&mut heap, pid, None);
        let mut root = unsafe {
            heap.alloc_root_raw(
                pid,
                GenNode {
                    child: Some(holder),
                },
            )
        }
        .unwrap();
        collect_all(&mut heap);
        unsafe { root.as_mut() }.child = None;

        let young = alloc(&mut heap, pid, None);
        heap.bind(holder.node_ptr(), young.node_ptr());
        unsafe { holder.as_mut() }.child = Some(young);

        // Keep the freed set non-empty so the walk actually runs.
        let _garbage = alloc(&mut heap, pid, None);

        finish_minor(&mut heap, 2);
        // The remembered edge kept `young` alive; the validator stays quiet.
        heap.dbg_assert_no_stale_old_edges();
        assert!(heap.nodes(pid).any(|n| n == young.node_ptr()));
    }

    #[test]
    fn dropping_a_heap_with_young_nodes_does_not_leak() {
        let (mut heap, pid) = new_heap();
        let child = alloc(&mut heap, pid, None);
        let _root = unsafe { heap.alloc_root_raw(pid, GenNode { child: Some(child) }) }.unwrap();
        // The debug `leaked nodes` assertion in GcHeap::drop is the check.
        drop(heap);
    }
}
