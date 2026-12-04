//! Resident burden of the control framework itself (SPEC §1/§2/§7, R011).
//!
//! The kernel stays small and its resident cost stays observable: one
//! function reads the operating system's own accounting for this process, so
//! a caller can measure what a supervisor and its installed plugins actually
//! cost instead of asserting that the framework is light.

/// The resident set size of this process in bytes, from the operating
/// system's own accounting.
///
/// `None` where the platform does not expose it; a caller must treat that as
/// "not measured here", never as zero.
pub fn resident_bytes() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status.lines().find_map(|line| {
        let rest = line.strip_prefix("VmRSS:")?;
        let kilobytes: u64 = rest.split_whitespace().next()?.parse().ok()?;
        Some(kilobytes * 1024)
    })
}
