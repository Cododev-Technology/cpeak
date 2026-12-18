// mimalloc as the program's memory allocator (the `mimalloc` feature). The mimalloc crate's
// allocator asks mimalloc for an aligned block every time, which goes through a few more
// functions and checks than a plain malloc. Almost everything Rust allocates needs no more
// alignment than a word, and every block mimalloc hands out has that (its smallest size class
// is a word), so those go to mi_malloc() and mi_realloc() directly, and only the rest to the
// aligned functions.

use std::alloc::{GlobalAlloc, Layout};
use std::ffi::c_void;

use libmimalloc_sys as ffi;

// The alignment of every block mimalloc hands out
const MIN_ALIGN: usize = std::mem::size_of::<usize>();

pub(crate) struct Mimalloc;

// SAFETY: these are mimalloc's own functions, called with what GlobalAlloc gets. A block that
// mi_malloc() gave can be freed and resized by mimalloc like any other.
unsafe impl GlobalAlloc for Mimalloc {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if layout.align() <= MIN_ALIGN {
            ffi::mi_malloc(layout.size()) as *mut u8
        } else {
            ffi::mi_malloc_aligned(layout.size(), layout.align()) as *mut u8
        }
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if layout.align() <= MIN_ALIGN {
            ffi::mi_zalloc(layout.size()) as *mut u8
        } else {
            ffi::mi_zalloc_aligned(layout.size(), layout.align()) as *mut u8
        }
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, _layout: Layout) {
        ffi::mi_free(ptr as *mut c_void);
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if layout.align() <= MIN_ALIGN {
            ffi::mi_realloc(ptr as *mut c_void, new_size) as *mut u8
        } else {
            ffi::mi_realloc_aligned(ptr as *mut c_void, new_size, layout.align()) as *mut u8
        }
    }
}
