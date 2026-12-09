//! Test-only heap accounting: the peak number of bytes the current thread
//! holds while a closure runs. The guest gets 64 MiB of linear memory
//! (`HostLimits::max_memory_bytes`); a call that needs a large share of it
//! traps out of memory in `cabi_realloc` (live, 2026-11-29).
//!
//! The number is live heap bytes on the 64-bit test host. It overstates the
//! guest's (pointers are half the size in wasm32, and the test's fakes live
//! in the same heap), but it leaves out dlmalloc's fragmentation and that
//! linear memory never shrinks over an instance's life, so it is not a
//! bound on `memory.grow`. The tests' margins (a run within 1/4 of the
//! guest's memory, a render within 1/8) are there to cover that.
//!
//! Counted per thread, so tests running in parallel do not see each other.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    static NOW: Cell<usize> = const { Cell::new(0) };
    static PEAK: Cell<usize> = const { Cell::new(0) };
}

struct Counting;

fn add(n: usize) {
    // `try_with`: an allocation made while the thread's locals are torn down
    // is simply not counted.
    let _ = NOW.try_with(|now| {
        let v = now.get().saturating_add(n);
        now.set(v);
        let _ = PEAK.try_with(|p| p.set(p.get().max(v)));
    });
}

fn sub(n: usize) {
    let _ = NOW.try_with(|now| now.set(now.get().saturating_sub(n)));
}

// SAFETY: every method forwards to `System` with the caller's arguments
// unchanged, so `System`'s guarantees hold; the counters only read sizes.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        add(layout.size());
        // SAFETY: the caller upholds `GlobalAlloc::alloc`'s contract.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        sub(layout.size());
        // SAFETY: `ptr` came from `System` with this layout.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: the caller upholds `GlobalAlloc::realloc`'s contract.
        let moved = unsafe { System.realloc(ptr, layout, new_size) };
        // On failure the old block stays as it was: nothing to count.
        if !moved.is_null() {
            add(new_size);
            sub(layout.size());
        }
        moved
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// Runs `f` and returns its result with the most bytes this thread held at
/// once while it ran, above what it held when `f` started.
pub fn peak_during<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let base = NOW.with(Cell::get);
    PEAK.with(|p| p.set(base));
    let out = f();
    let peak = PEAK.with(Cell::get);
    (out, peak.saturating_sub(base))
}

/// The guest's linear memory limit, `HostLimits::max_memory_bytes`.
pub const GUEST_MEMORY: usize = 64 * 1024 * 1024;
