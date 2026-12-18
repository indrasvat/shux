//! Keep fontdue's outline allocations in a private system malloc zone on macOS.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::ffi::{c_uint, c_void};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, Ordering};

unsafe extern "C" {
    fn malloc_create_zone(start_size: usize, flags: c_uint) -> *mut c_void;
    fn malloc_destroy_zone(zone: *mut c_void);
    fn malloc_zone_malloc(zone: *mut c_void, size: usize) -> *mut c_void;
    fn malloc_zone_memalign(zone: *mut c_void, alignment: usize, size: usize) -> *mut c_void;
    fn malloc_zone_calloc(zone: *mut c_void, count: usize, size: usize) -> *mut c_void;
    fn malloc_zone_realloc(zone: *mut c_void, ptr: *mut c_void, size: usize) -> *mut c_void;
    fn malloc_zone_from_ptr(ptr: *mut c_void) -> *mut c_void;
}

thread_local! { static CURRENT: Cell<*mut c_void> = const { Cell::new(ptr::null_mut()) }; }
static ENABLED: AtomicBool = AtomicBool::new(false);
const MALLOC_ALIGNMENT: usize = 16;

#[inline]
fn current_zone() -> *mut c_void {
    if ENABLED.load(Ordering::Relaxed) {
        CURRENT.try_with(Cell::get).unwrap_or(ptr::null_mut())
    } else {
        ptr::null_mut()
    }
}

pub(crate) struct FontZone(NonNull<c_void>);

// SAFETY: system malloc zones support concurrent allocation and deallocation.
// The rasterizer owns the zone and shares it only while it is alive.
unsafe impl Send for FontZone {}
// SAFETY: entering a zone changes a thread-local allocation destination only.
unsafe impl Sync for FontZone {}

impl FontZone {
    pub(crate) fn new() -> Result<Option<Self>, crate::RasterError> {
        if !ENABLED.load(Ordering::Relaxed) {
            return Ok(None);
        }
        // SAFETY: zero selects the system's default zone size and flags.
        NonNull::new(unsafe { malloc_create_zone(0, 0) })
            .map(|zone| Some(Self(zone)))
            .ok_or(crate::RasterError::FontZone)
    }

    pub(crate) fn parse(
        &self,
        bytes: &[u8],
        settings: fontdue::FontSettings,
    ) -> Result<fontdue::Font, &'static str> {
        struct Reset(*mut c_void);
        impl Drop for Reset {
            fn drop(&mut self) {
                CURRENT.set(self.0);
            }
        }
        let _reset = Reset(CURRENT.replace(self.0.as_ptr()));
        // Share only Font or a static error across the zone boundary. A panic
        // payload (which can itself allocate in the zone) is destroyed here.
        match std::panic::catch_unwind(|| fontdue::Font::from_bytes(bytes, settings)) {
            Ok(result) => result,
            Err(_) => Err("font parser panicked"),
        }
    }
}

impl Drop for FontZone {
    fn drop(&mut self) {
        // SAFETY: no font can be used after the chain owning this zone drops.
        unsafe { malloc_destroy_zone(self.0.as_ptr()) };
    }
}

/// The application uses System with a scoped override while parsing snapshot fonts.
pub struct SnapshotAllocator;

impl SnapshotAllocator {
    /// Enable scoped font zones after the executable has installed this allocator.
    ///
    /// # Safety
    /// The process must use `SnapshotAllocator` as its global allocator.
    pub unsafe fn enable_font_zones() {
        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            // Backtrace and hook caches can outlive any font zone.
            let _ = CURRENT.try_with(|zone| zone.set(ptr::null_mut()));
            hook(info);
        }));
        ENABLED.store(true, Ordering::Relaxed);
    }
}

// SAFETY: both branches honor Layout, and macOS's system free/realloc use the
// zone owning each pointer. FontZone owns allocations made through its override.
unsafe impl GlobalAlloc for SnapshotAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let zone = current_zone();
        if zone.is_null() {
            // SAFETY: forwarded from the caller of GlobalAlloc::alloc.
            unsafe { System.alloc(layout) }
        } else if layout.align() <= MALLOC_ALIGNMENT {
            // SAFETY: the scope holds the zone live; Darwin malloc provides
            // at least 16-byte alignment.
            unsafe { malloc_zone_malloc(zone, layout.size()).cast() }
        } else {
            // SAFETY: the scope holds the zone live; alignment is a power of two
            // and memalign requires at least pointer alignment.
            unsafe {
                malloc_zone_memalign(zone, layout.align().max(size_of::<usize>()), layout.size())
                    .cast()
            }
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: macOS free routes the live pointer to the zone that owns it.
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let zone = current_zone();
        if zone.is_null() {
            // SAFETY: forwarded from the caller.
            return unsafe { System.alloc_zeroed(layout) };
        }
        if layout.align() <= MALLOC_ALIGNMENT {
            // SAFETY: malloc-zone allocations have pointer alignment or greater.
            return unsafe { malloc_zone_calloc(zone, 1, layout.size()).cast() };
        }
        // SAFETY: alloc honors the requested alignment and size.
        let allocated = unsafe { self.alloc(layout) };
        if !allocated.is_null() {
            // SAFETY: alloc returned a buffer of layout.size() bytes.
            unsafe { allocated.write_bytes(0, layout.size()) };
        }
        allocated
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let zone = current_zone();
        // SAFETY: the caller's pointer names a live allocation.
        if zone.is_null() || unsafe { malloc_zone_from_ptr(ptr.cast()) } != zone {
            // SAFETY: forwarded from the caller.
            return unsafe { System.realloc(ptr, layout, size) };
        }
        if layout.align() <= MALLOC_ALIGNMENT {
            // SAFETY: the allocation belongs to this zone. The nonzero size
            // requires only pointer alignment.
            return unsafe { malloc_zone_realloc(zone, ptr.cast(), size).cast() };
        }
        // SAFETY: GlobalAlloc::realloc promises this new layout is valid.
        let next = unsafe { Layout::from_size_align_unchecked(size, layout.align()) };
        // SAFETY: use the same live zone and preserve the original alignment.
        let allocated = unsafe { self.alloc(next) };
        if !allocated.is_null() {
            // SAFETY: both blocks hold their respective layout sizes and cannot overlap.
            unsafe {
                ptr.copy_to_nonoverlapping(allocated, size.min(layout.size()));
                self.dealloc(ptr, layout);
            }
        }
        allocated
    }
}
