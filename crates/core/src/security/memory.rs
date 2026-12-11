use std::sync::atomic::{AtomicBool, Ordering};
use tracing::debug;
use zeroize::Zeroize;

static MEMORY_LOCKED: AtomicBool = AtomicBool::new(false);
static DUMPABLE_DISABLED: AtomicBool = AtomicBool::new(false);

/// Revokes non-root ptrace attachment and blocks `/proc/<pid>/mem` inspection
/// by other applications running under the same user UID.
pub fn apply_process_memory_shield() {
    #[cfg(target_os = "linux")]
    {
        if !DUMPABLE_DISABLED.swap(true, Ordering::SeqCst) {
            unsafe {
                let res = libc::prctl(libc::PR_SET_DUMPABLE, 0);
                if res == 0 {
                    debug!("Process memory shield active: PR_SET_DUMPABLE=0 applied");
                } else {
                    debug!(
                        "Failed to apply PR_SET_DUMPABLE=0: errno={}",
                        std::io::Error::last_os_error()
                    );
                }
            }
        }
    }
}

/// Avoids `mlockall(MCL_CURRENT | MCL_FUTURE)` because locking future heap/stack/SQLite
/// allocations against finite `RLIMIT_MEMLOCK` (e.g., on CachyOS/zram systems) causes
/// delayed `ENOMEM` aborts under `panic = "abort"`. Sensitive keys use `Zeroize` +
/// `MADV_DONTDUMP` instead.
pub fn lock_process_memory() {
    #[cfg(target_os = "linux")]
    {
        if !MEMORY_LOCKED.swap(true, Ordering::SeqCst) {
            debug!("Process-wide mlockall disabled; per-buffer MADV_DONTDUMP and Zeroize active");
        }
    }
}

/// Marks a memory buffer with `MADV_DONTDUMP` to exclude it from process crash dumps
/// and `/proc/<pid>/coredump_filter` without pinning stack pages via `mlock`.
pub fn protect_sensitive_buffer(slice: &[u8]) {
    #[cfg(target_os = "linux")]
    {
        if !slice.is_empty() {
            unsafe {
                let ptr = slice.as_ptr() as *mut libc::c_void;
                let len = slice.len();
                let _ = libc::madvise(ptr, len, libc::MADV_DONTDUMP);
            }
        }
    }
}

/// Securely zeroizes memory and advises kernel not to dump
pub fn wipe_and_protect(buffer: &mut [u8]) {
    protect_sensitive_buffer(buffer);
    buffer.zeroize();
}
