//! Process and container memory, read only when metrics are exported.

use std::fs;
use std::path::Path;

pub const CGROUP_ROOT: &str = "/sys/fs/cgroup";
const PROCESS_STATUS: &str = "/proc/self/status";

pub fn resident_bytes() -> Option<u64> {
    parse_rss(&fs::read_to_string(PROCESS_STATUS).ok()?)
}

/// Bytes glibc malloc has handed out and holds from the system, as `heap_used` and `heap_total`.
/// Walks every arena's free chunks under its lock, so callers must not run it often.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn heap_memory() -> Vec<(&'static str, u64)> {
    // SAFETY: mallinfo2 takes no arguments, locks the arenas itself and returns plain integers.
    let info = unsafe { libc::mallinfo2() };
    vec![
        ("heap_used", (info.uordblks + info.hblkhd) as u64),
        ("heap_total", (info.arena + info.hblkhd) as u64),
    ]
}

/// Other allocators expose no equivalent, so the kinds are absent.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn heap_memory() -> Vec<(&'static str, u64)> {
    Vec::new()
}

fn parse_rss(status: &str) -> Option<u64> {
    let value = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?;
    let kibibytes: u64 = value.trim().strip_suffix("kB")?.trim().parse().ok()?;
    Some(kibibytes * 1024)
}

/// A non-negative integer; `max`, blanks and garbage are `None`.
fn parse_bytes(text: &str) -> Option<u64> {
    let text = text.trim();
    text.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| text.parse().ok())?
}

/// Reads the cgroup v2 memory files under `root`. A missing, unreadable or malformed file
/// (cgroup v1, macOS, an unlimited container) leaves its kind out.
pub fn cgroup_memory(root: &Path) -> Vec<(&'static str, u64)> {
    let read = |file: &str| fs::read_to_string(root.join(file)).ok();
    let mut values = Vec::with_capacity(7);
    let mut push = |kind, value: Option<u64>| values.extend(value.map(|bytes| (kind, bytes)));

    push(
        "current",
        read("memory.current").as_deref().and_then(parse_bytes),
    );
    let stat = read("memory.stat").unwrap_or_default();
    for kind in ["anon", "file", "shmem"] {
        push(
            kind,
            stat.lines()
                .filter_map(|line| parse_stat(line, kind))
                .next_back(),
        );
    }
    push(
        "swap",
        read("memory.swap.current").as_deref().and_then(parse_bytes),
    );
    push("peak", read("memory.peak").as_deref().and_then(parse_bytes));
    push("limit", read("memory.max").as_deref().and_then(parse_bytes));
    values
}

fn parse_stat(line: &str, kind: &str) -> Option<u64> {
    let mut words = line.split_whitespace();
    match (words.next()?, words.next()?, words.next()) {
        (key, value, None) if key == kind => parse_bytes(value),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cgroup(files: &[(&str, &str)]) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        for (name, content) in files {
            fs::write(root.path().join(name), content).unwrap();
        }
        root
    }

    #[test]
    fn reads_every_cgroup_kind() {
        let root = cgroup(&[
            ("memory.current", "200000000\n"),
            (
                "memory.stat",
                "anon 150000000\nfile 40000000\nkernel 1000000\nshmem 4096\nfile_mapped 2000000\n",
            ),
            ("memory.swap.current", "0\n"),
            ("memory.peak", "260000000\n"),
            ("memory.max", "536870912\n"),
        ]);
        assert_eq!(
            cgroup_memory(root.path()),
            [
                ("current", 200_000_000),
                ("anon", 150_000_000),
                ("file", 40_000_000),
                ("shmem", 4096),
                ("swap", 0),
                ("peak", 260_000_000),
                ("limit", 536_870_912),
            ]
        );
    }

    #[test]
    fn leaves_out_unlimited_missing_and_malformed_values() {
        let root = cgroup(&[("memory.current", "123\n"), ("memory.max", "max\n")]);
        assert_eq!(cgroup_memory(root.path()), [("current", 123)]);
        assert!(cgroup_memory(&root.path().join("missing")).is_empty());

        let root = cgroup(&[
            ("memory.current", "garbage\n"),
            ("memory.peak", "\n"),
            (
                "memory.stat",
                "anon\nfile -5\nshmem 12 extra\nanon 1e9\nfile 777\n\u{0}\u{1}",
            ),
        ]);
        assert_eq!(cgroup_memory(root.path()), [("file", 777)]);
    }

    #[test]
    fn parses_resident_size() {
        assert_eq!(
            parse_rss("VmPeak:\t  9 kB\nVmRSS:\t   2048 kB\nThreads: 4\n"),
            Some(2_097_152)
        );
        assert_eq!(parse_rss("VmRSS:\t garbage\n"), None);
        assert_eq!(parse_rss(""), None);
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn reports_this_process() {
        assert!(resident_bytes().unwrap() > 0);
        let block = std::hint::black_box(vec![1u8; 32 << 20]);
        let heap = heap_memory();
        let [("heap_used", used), ("heap_total", total)] = heap[..] else {
            panic!("unexpected kinds: {heap:?}")
        };
        assert!(used >= block.len() as u64 && total >= used, "{heap:?}");
    }
}
