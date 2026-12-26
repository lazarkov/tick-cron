//! Allocator tuning for the long-running agent.
#![allow(unsafe_code)]

/// Caps glibc's malloc at one arena. By default glibc gives threads their own arenas (up to
/// 8 per core), and memory freed in them is rarely returned, so a daemon that briefly runs a
/// few jobs at once keeps their peak forever. tick's threads allocate little, so one shared
/// arena costs nothing measurable. A no-op elsewhere (musl, macOS).
pub fn limit_malloc_arenas() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: mallopt only changes allocator parameters; it is called at startup, and glibc
    // makes it thread-safe in any case.
    unsafe {
        nix::libc::mallopt(nix::libc::M_ARENA_MAX, 1);
    }
}

/// Gives memory back to the OS while the agent idles: freed heap pages (glibc keeps them
/// otherwise) and, on Linux, the agent's resident code pages. Code is read-only and backed by
/// the binary, so dropping it from the process costs nothing: the kernel maps it again, from
/// the page cache, the next time it runs. Only mappings without a single private (written)
/// page are touched. A no-op elsewhere.
pub fn release_free_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: malloc_trim only releases free pages; it is thread-safe.
    unsafe {
        nix::libc::malloc_trim(0);
    }
    #[cfg(target_os = "linux")]
    if let Ok(smaps) = std::fs::read_to_string("/proc/self/smaps") {
        for (start, len) in clean_file_mappings(&smaps) {
            // SAFETY: the range is a whole read-only, file-backed mapping with no anonymous
            // (copy-on-write) pages, so MADV_DONTNEED only unmaps page-cache pages, which the
            // kernel maps again from the file on the next access; no content can be lost.
            unsafe {
                nix::libc::madvise(
                    start as *mut nix::libc::c_void,
                    len,
                    nix::libc::MADV_DONTNEED,
                );
            }
        }
    }
}

/// The read-only, file-backed mappings of `/proc/<pid>/smaps` text that hold no anonymous
/// pages, as (start, length).
pub fn clean_file_mappings(smaps: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut cur: Option<(usize, usize)> = None;
    let mut anon_zero = false;
    let flush = |cur: &mut Option<(usize, usize)>, anon_zero: bool, out: &mut Vec<_>| {
        if let Some(m) = cur.take()
            && anon_zero
        {
            out.push(m);
        }
    };
    for line in smaps.lines() {
        let mut f = line.split_whitespace();
        let first = f.next().unwrap_or("");
        if let Some((a, b)) = first.split_once('-')
            && let (Ok(a), Ok(b)) = (usize::from_str_radix(a, 16), usize::from_str_radix(b, 16))
        {
            flush(&mut cur, anon_zero, &mut out);
            anon_zero = false;
            let perms = f.next().unwrap_or("");
            let path = f.nth(3).unwrap_or("");
            // r-xp or r--p: readable, never writable, private; backed by a file on disk.
            let read_only = perms.len() == 4
                && perms.starts_with('r')
                && &perms[1..2] == "-"
                && perms.ends_with('p');
            if read_only && path.starts_with('/') && b > a {
                cur = Some((a, b - a));
            }
            continue;
        }
        if first == "Anonymous:" && cur.is_some() {
            anon_zero = f.next() == Some("0");
        }
    }
    flush(&mut cur, anon_zero, &mut out);
    out
}
