//! Gives memory back to the system after work that needed much of it.
use crate::db::db;

pub fn give_back() {
    let _ = db().lock().execute_batch("PRAGMA shrink_memory;");
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        extern "C" {
            fn malloc_trim(pad: usize) -> i32;
        }
        // SAFETY: a function of the C library without preconditions
        unsafe { malloc_trim(0) };
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Memory::{HeapOptimizeResources, HeapSetInformation};
        use windows_sys::Win32::System::SystemServices::{HEAP_OPTIMIZE_RESOURCES_CURRENT_VERSION, HEAP_OPTIMIZE_RESOURCES_INFORMATION};
        let options = HEAP_OPTIMIZE_RESOURCES_INFORMATION { Version: HEAP_OPTIMIZE_RESOURCES_CURRENT_VERSION, Flags: 0 };
        // SAFETY: without a heap all heaps of the process are meant, and the size fits to `options`
        unsafe { HeapSetInformation(std::ptr::null_mut(), HeapOptimizeResources, (&raw const options).cast(), size_of_val(&options)) };
    }
}
