use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

pub(super) struct AllocationCounter;

static ENABLED: AtomicBool = AtomicBool::new(false);
static BYTES: AtomicU64 = AtomicU64::new(0);

fn count(pointer: *mut u8, size: usize) -> *mut u8 {
    if !pointer.is_null() && ENABLED.load(Relaxed) {
        BYTES.fetch_add(size as u64, Relaxed);
    }
    pointer
}

// SAFETY: System alone owns and aligns the allocation. The counter never
// reads or changes its memory and the atomic operations do not allocate.
unsafe impl GlobalAlloc for AllocationCounter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: Forward the caller's valid layout unchanged to System.
        count(unsafe { System.alloc(layout) }, layout.size())
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: Forward the caller's valid layout unchanged to System.
        count(unsafe { System.alloc_zeroed(layout) }, layout.size())
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        // SAFETY: System allocated the block; forward its original layout and new size.
        count(unsafe { System.realloc(pointer, layout, size) }, size)
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // SAFETY: System allocated the block with the given layout.
        unsafe { System.dealloc(pointer, layout) }
    }
}

/// Measures requested bytes, counting the full new size of successful reallocs.
/// Run this binary alone, with at most one measured call in flight.
pub(super) struct AllocationWindow;

impl AllocationWindow {
    pub(super) fn begin() -> Self {
        BYTES.store(0, Relaxed);
        ENABLED.store(true, Relaxed);
        Self
    }

    pub(super) fn finish(self) -> u64 {
        drop(self);
        BYTES.load(Relaxed)
    }
}

impl Drop for AllocationWindow {
    fn drop(&mut self) {
        ENABLED.store(false, Relaxed);
    }
}

#[test]
fn counts_requested_bytes_including_realloc_and_freed_blocks() {
    let window = AllocationWindow::begin();
    let counter = AllocationCounter;
    let original = Layout::from_size_align(32, 8).unwrap();
    let resized = Layout::from_size_align(64, 8).unwrap();
    let zeroed = Layout::from_size_align(16, 8).unwrap();
    // SAFETY: All layouts are nonempty and aligned. Each successful allocation
    // is released once using its current layout.
    unsafe {
        let pointer = counter.alloc(original);
        assert!(!pointer.is_null());
        let pointer = counter.realloc(pointer, original, resized.size());
        assert!(!pointer.is_null());
        let other = counter.alloc_zeroed(zeroed);
        assert!(!other.is_null());
        counter.dealloc(pointer, resized);
        counter.dealloc(other, zeroed);
    }
    assert_eq!(window.finish(), 32 + 64 + 16);
}
