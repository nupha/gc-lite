// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2025 John Ray <996351336@qq.com>

use std::{cell::Cell, marker::PhantomData};

use crate::{Gc, GcNode, GcNodeLink, GcRef, heap::GcHeap};

/// bit 8-31: slot index in weak_list (24-bit)
/// bit 0-7:  version (8-bit)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(transparent)]
pub struct GcWeakRawId(u32);

impl GcWeakRawId {
    pub(crate) const NULL: Self = Self(0);

    pub const fn index(&self) -> u32 {
        self.0 >> 8
    }

    pub const fn version(&self) -> u8 {
        (self.0 & 0xff) as u8
    }

    pub const fn is_null(&self) -> bool {
        self.version() == 0
    }
}

/// Weak reference
#[derive(PartialEq)]
#[repr(transparent)]
pub struct GcWeak<T: GcNode> {
    /// bit 8-31: slot index in weak_list (24-bit); bit 0-7:  version (8-bit)
    pub(crate) weak_id: GcWeakRawId,
    pub(crate) _marker: PhantomData<T>,
}

impl<T: GcNode> Clone for GcWeak<T> {
    #[inline(always)]
    fn clone(&self) -> Self {
        *self
    }
}

impl<T: GcNode> Copy for GcWeak<T> {}

impl<T: GcNode> Default for GcWeak<T> {
    /// Creates a null/empty weak reference. `upgrade()` will always return `None`.
    fn default() -> Self {
        Self {
            weak_id: GcWeakRawId::NULL,
            _marker: PhantomData,
        }
    }
}

impl<T: GcNode> std::fmt::Debug for GcWeak<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "GcWeak({}#{})", self.index(), self.version())
    }
}

impl<T: GcNode> GcWeak<T> {
    pub(crate) fn new(index: u32, version: u8) -> Self {
        debug_assert!(version > 0, "GcWeak version must be non-zero");
        Self {
            weak_id: GcWeakRawId((index << 8) | (version as u32)),
            _marker: PhantomData,
        }
    }

    pub(crate) fn from_id(weak_id: GcWeakRawId) -> Self {
        Self {
            weak_id,
            _marker: PhantomData,
        }
    }

    /// get weakref index
    #[inline(always)]
    pub fn index(&self) -> u32 {
        self.weak_id.index()
    }

    #[inline(always)]
    pub fn version(&self) -> u8 {
        self.weak_id.version()
    }

    /// Upgrade weak reference to strong reference
    #[inline(always)]
    pub fn upgrade<'a>(&self, heap: &'a GcHeap) -> Option<Gc<'a, T>> {
        heap.upgrade(self)
    }
}

impl GcHeap {
    /// Create weak reference.
    pub fn downgrade<T: GcNode>(&mut self, gc_ref: &GcRef<T>) -> GcWeak<T> {
        let node = unsafe {
            let mut h = gc_ref.head_ptr;
            h.as_mut()
        };

        if !node.weak_id.is_null() {
            // Weakref already exists, reuse it
            #[cfg(debug_assertions)]
            {
                debug_assert!((node.weak_id.index() as usize) < self.weak_slots.len());
                let slot = &self.weak_slots[node.weak_id.index() as usize];
                let ver = slot.0;
                let ptr = slot.1.get();
                debug_assert!(ver == node.weak_id.version() && ptr == Some(gc_ref.head_ptr));
            }
            GcWeak::from_id(node.weak_id)
        } else {
            if self.weak_slots.len() >= (1usize << 24) - 1 {
                panic!("too many weakrefs");
            }

            // Get a free slot: the free list makes this O(1).
            let i = match self.weak_free.get_mut().pop() {
                Some(i) => i as usize,
                None => {
                    let mut i = self.weak_slots.len();
                    // An index whose version reached the ceiling is retired
                    // forever. Keep it as an empty placeholder so later
                    // indices stay addressable, and move past it.
                    while self.weak_versions.get(i).copied() == Some(u8::MAX) {
                        self.weak_slots.push((u8::MAX, Cell::new(None)));
                        i += 1;
                    }
                    if i == self.weak_slots.len() {
                        self.weak_slots.push((0, Cell::new(None)));
                    }
                    if i >= self.weak_versions.len() {
                        self.weak_versions.push(0);
                    }
                    i
                }
            };

            unsafe {
                // Continue this index's version history. `weak_versions`
                // outlives trimmed slots: restarting at 1 after a trim would
                // let a stale GcWeak alias the new occupant.
                let curr_ver = self.weak_versions[i];
                debug_assert!(curr_ver < u8::MAX, "retired weak slot was reused");
                let version = curr_ver + 1;
                self.weak_versions[i] = version;

                let weak = GcWeak::new(i as _, version);
                let slot = self.weak_slots.get_unchecked_mut(i);
                slot.0 = version;
                slot.1.set(Some(gc_ref.head_ptr));
                node.weak_id = weak.weak_id;

                weak
            }
        }
    }

    /// Upgrade weak reference
    pub fn upgrade<'a, T: GcNode>(&'a self, weak_ref: &GcWeak<T>) -> Option<Gc<'a, T>> {
        if !weak_ref.weak_id.is_null() {
            self.weak_slots
                .get(weak_ref.index() as usize)
                .and_then(|(version, node)| {
                    if *version == weak_ref.version() {
                        node.get()
                    } else {
                        None
                    }
                })
                .map(|ptr| {
                    // SAFETY: The upgrade result is valid for 'a because
                    // GC requires &mut GcHeap and we hold &'a GcHeap.
                    unsafe {
                        Gc::from_raw(GcRef {
                            head_ptr: ptr,
                            _marker: PhantomData,
                        })
                    }
                })
        } else {
            None
        }
    }

    /// Clear the slot `weak_id` points at — but only while the slot still
    /// belongs to that id.
    ///
    /// Version-checked because a slot can be cleared early (before the owner's
    /// payload is dropped) and then reused by [`downgrade`], which bumps the
    /// version: a blind clear would drop the new occupant's pointer and make
    /// its weak ref die silently.
    pub(crate) fn clear_weak_slot(&self, weak_id: GcWeakRawId) {
        if weak_id.is_null() {
            return;
        }
        let idx = weak_id.index() as usize;
        // A slot can already be trimmed away: its trailing empty entry was
        // dropped while a dying node still carried the old id.
        let Some(slot) = self.weak_slots.get(idx) else {
            return;
        };
        // The version check keeps a reused slot's new occupant safe. The
        // `is_some` check makes repeated clears of the same node idempotent:
        // sweep_unlink, dispose and finalize may all see the same dying node,
        // and the free list must receive each index exactly once.
        if slot.0 == weak_id.version() && slot.1.get().is_some() {
            slot.1.set(None);
            // Retire a slot at the version ceiling: reusing it would wrap the
            // version and resurrect stale weak ids (ABA).
            if slot.0 < u8::MAX {
                self.weak_free.borrow_mut().push(idx as u32);
            }
        }
    }

    /// Drop trailing empty weak slots after a sweep.
    ///
    /// `weak_slots` only grows with the high-water mark of live weak refs;
    /// without trimming, a one-off burst keeps the memory forever. Stale
    /// `GcWeak` ids that point past the end upgrade to `None` through the
    /// bounds check, and `weak_versions` keeps their generation so a later
    /// slot at the same index cannot alias them.
    pub(crate) fn trim_weak_slots(&mut self) {
        let mut len = self.weak_slots.len();
        while len > 0 {
            let (version, node) = &self.weak_slots[len - 1];
            // Retired placeholders stay: removing one would make the next
            // growth recreate it (and reset nothing, but churn for nothing).
            if node.get().is_some() || *version == u8::MAX {
                break;
            }
            len -= 1;
        }
        if len != self.weak_slots.len() {
            self.weak_slots.truncate(len);
            self.weak_free.get_mut().retain(|&i| (i as usize) < len);
        }
    }

    /// Pre-clear the weak slots of every node in `white`, before any of their
    /// payloads are dropped.
    ///
    /// A payload drop/finalize in one white node may `upgrade` a weak ref to
    /// another white node of the same list; without this, that upgrade hands
    /// back a node whose payload (or whole memory) is already gone. Same
    /// rationale as `finalize_partition_prepare`, which does this for the
    /// partition-teardown path.
    pub fn clear_weak_slots(&self, white: &GcNodeLink) {
        for node in white.iter() {
            let weak_id = unsafe { node.as_ref() }.weak_id;
            self.clear_weak_slot(weak_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{GcTrace, GcTraceCtx, gc_type_register};

    use super::*;

    #[derive(Debug, Default, PartialEq, Eq)]
    struct TestData1;

    impl GcTrace for TestData1 {
        fn trace(&self, _: &mut GcTraceCtx) {}
    }

    #[derive(Debug, Default, PartialEq, Eq)]
    struct TestData2;

    impl GcTrace for TestData2 {
        fn trace(&self, _: &mut GcTraceCtx) {}
    }

    gc_type_register! {
        TestData1;
        TestData2;
    }

    /// Test WeakRef's Clone and Copy traits
    #[test]
    fn test_weak_ref_clone_and_copy() {
        let weak1 = GcWeak::<TestData1>::new(10, 1);

        // Test Clone
        let weak2 = weak1;
        assert_eq!(weak1.index(), weak2.index());

        // Test Copy
        let weak3 = weak1;
        let weak4 = weak1; // Can be copied multiple times
        assert_eq!(weak3.index(), weak4.index());
    }

    /// Test WeakRef's equality
    #[test]
    fn test_weak_ref_equality() {
        let weak1 = GcWeak::<TestData1>::new(5, 1);
        let weak2 = GcWeak::<TestData1>::new(5, 1);
        let weak3 = GcWeak::<TestData1>::new(10, 1);

        // WeakRef with same slot should be equal
        assert_eq!(weak1, weak2);

        // WeakRef with different slots should not be equal
        assert_ne!(weak1, weak3);
    }

    /// Test WeakRef's upgrade method (interface test)
    #[test]
    fn test_weak_ref_upgrade_interface() {
        let heap = GcHeap::new(&GC_TYPE_REGISTRY);
        let weak_ref = GcWeak::<TestData1>::new(0, 1);

        // Test upgrade interface
        let result = weak_ref.upgrade(&heap);

        // Since there's no corresponding object, upgrade should return None
        debug_assert!(result.is_none());
    }

    /// Test WeakRef's type safety
    #[test]
    fn test_weak_ref_type_safety() {
        // Create WeakRef of different types
        let weak_i32 = GcWeak::<TestData1>::new(1, 1);
        let weak_string = GcWeak::<TestData2>::new(1, 1);

        // Different type WeakRef with same slot should be equal (because only slot is compared)
        debug_assert_eq!(weak_i32.index(), weak_string.index());
        // But they are different types
        debug_assert_eq!(
            std::any::TypeId::of::<GcWeak<TestData1>>(),
            std::any::TypeId::of::<GcWeak<TestData1>>()
        );
        debug_assert_ne!(
            std::any::TypeId::of::<GcWeak<TestData1>>(),
            std::any::TypeId::of::<GcWeak<TestData2>>()
        );
    }

    /// Test WeakRef's edge cases
    #[test]
    fn test_weak_ref_edge_cases() {
        // Test maximum slot value (24-bit index field)
        let weak_max = GcWeak::<TestData1>::new(0xFFFFFF, 1);

        debug_assert_eq!(weak_max.index(), 0xFFFFFF);

        // Test minimum slot value
        let weak_min = GcWeak::<TestData1>::new(0, 1);
        debug_assert_eq!(weak_min.index(), 0);

        // Test WeakRef comparison with same slot but different types
        let weak_i32 = GcWeak::<TestData1>::new(5, 1);
        let weak_string = GcWeak::<TestData2>::new(5, 1);

        // Although types are different, slots are the same, should be equal
        debug_assert_eq!(weak_i32.index(), weak_string.index());
    }

    /// Test WeakRef's serialization compatibility
    #[test]
    fn test_weak_ref_serialization_compatibility() {
        // Test WeakRef can be safely serialized and deserialized
        // This mainly tests structural layout stability

        let _weak_ref = GcWeak::<TestData1>::new(42, 1);

        // Ensure struct size is fixed
        assert_eq!(
            std::mem::size_of::<GcWeak<TestData1>>(),
            std::mem::size_of::<u32>()
        );

        // Ensure alignment is reasonable
        assert_eq!(
            std::mem::align_of::<GcWeak<TestData1>>(),
            std::mem::align_of::<u32>()
        );
    }

    #[cfg(feature = "gc_arena")]
    fn new_partition(heap: &mut GcHeap) -> crate::GcPartitionId {
        heap.create_partition(64 * 1024, 16 * 1024)
    }

    #[cfg(not(feature = "gc_arena"))]
    fn new_partition(heap: &mut GcHeap) -> crate::GcPartitionId {
        heap.create_partition()
    }

    fn alloc(heap: &mut GcHeap, pid: crate::GcPartitionId) -> GcRef<TestData1> {
        unsafe { heap.alloc_raw(pid, TestData1).unwrap() }
    }

    /// A cleared slot goes on the free list and is handed out again in O(1);
    /// repeated clears of the same id must not push it twice.
    #[test]
    fn cleared_weak_slots_are_reused_through_the_free_list() {
        let mut heap = GcHeap::new(&GC_TYPE_REGISTRY);
        let pid = new_partition(&mut heap);

        let a = alloc(&mut heap, pid);
        let b = alloc(&mut heap, pid);
        let wa = heap.downgrade(&a);
        let wb = heap.downgrade(&b);
        assert_eq!((wa.index(), wb.index()), (0, 1));

        heap.clear_weak_slot(wa.weak_id);
        heap.clear_weak_slot(wa.weak_id);
        assert_eq!(heap.weak_free.borrow().as_slice(), &[0]);

        let c = alloc(&mut heap, pid);
        let wc = heap.downgrade(&c);
        assert_eq!(wc.index(), 0, "freed slot was not reused");
        assert_ne!(wc.version(), wa.version(), "reuse must bump the version");
        assert!(heap.weak_free.borrow().is_empty());
    }

    /// A stale weak must never alias a later occupant of its slot, even after
    /// the 8-bit version space would have wrapped.
    #[test]
    fn a_stale_weak_never_aliases_a_reused_slot() {
        let mut heap = GcHeap::new(&GC_TYPE_REGISTRY);
        let pid = new_partition(&mut heap);

        let target = alloc(&mut heap, pid);
        let stale = heap.downgrade(&target);
        assert_eq!(stale.index(), 0);
        assert!(stale.upgrade(&heap).is_some());

        heap.garbage_collect(pid);
        assert!(stale.upgrade(&heap).is_none());

        // More reuses than one full u8 version cycle.
        for reuse in 0..300 {
            let n = alloc(&mut heap, pid);
            let _w = heap.downgrade(&n);
            assert!(
                stale.upgrade(&heap).is_none(),
                "stale weak upgraded after {reuse} reuses (ABA)"
            );
            heap.garbage_collect(pid);
        }
        assert_eq!(
            heap.weak_versions[0],
            u8::MAX,
            "the version ceiling must retire the slot, not wrap it"
        );
    }

    /// Trailing empty slots shrink after a sweep; the version history stays.
    #[test]
    fn trailing_empty_weak_slots_are_trimmed_after_a_sweep() {
        let mut heap = GcHeap::new(&GC_TYPE_REGISTRY);
        let pid = new_partition(&mut heap);

        let nodes: Vec<_> = (0..8).map(|_| alloc(&mut heap, pid)).collect();
        for n in &nodes {
            heap.downgrade(n);
        }
        assert_eq!(heap.weak_slots.len(), 8);

        heap.garbage_collect(pid);
        assert_eq!(heap.weak_slots.len(), 0, "trailing empty slots were kept");
        assert!(heap.weak_free.borrow().is_empty());
        assert_eq!(
            heap.weak_versions.len(),
            8,
            "version history must survive a trim"
        );
    }

    /// Trimming keeps the prefix owned by live nodes.
    #[test]
    fn trimming_keeps_slots_of_live_nodes() {
        let mut heap = GcHeap::new(&GC_TYPE_REGISTRY);
        let pid = new_partition(&mut heap);

        let root = unsafe { heap.alloc_root_raw(pid, TestData1).unwrap() };
        let kept = heap.downgrade(&root);
        let garbage: Vec<_> = (0..4).map(|_| alloc(&mut heap, pid)).collect();
        for n in &garbage {
            heap.downgrade(n);
        }
        assert_eq!(heap.weak_slots.len(), 5);

        heap.garbage_collect(pid);
        assert_eq!(heap.weak_slots.len(), 1);
        assert!(heap.weak_free.borrow().is_empty());
        assert!(kept.upgrade(&heap).is_some());
    }
}
