//! Allocator tuning for the long-running agent.
#![allow(unsafe_code)]

/// Caps glibc's malloc at one arena. By default glibc gives threads their own arenas (up to
/// 8 per core), and memory freed in them is rarely returned, so a daemon that briefly runs a
/// few jobs at once keeps their peak forever. Tick's threads allocate little, so one shared
/// arena costs nothing measurable. A no-op elsewhere (musl, macOS).
pub fn limit_malloc_arenas() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: mallopt only changes allocator parameters; it is called at startup, and glibc
    // makes it thread-safe in any case.
    unsafe {
        nix::libc::mallopt(nix::libc::M_ARENA_MAX, 1);
    }
}

/// Returns freed heap memory to the OS (glibc keeps it otherwise). A no-op elsewhere.
pub fn release_free_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: malloc_trim only releases free pages; it is thread-safe.
    unsafe {
        nix::libc::malloc_trim(0);
    }
}
