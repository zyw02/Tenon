//! A veto on speculative growth, never a promise about a plugin's memory.
//! Adding at most one more active window requires room for another observed
//! process working set. Use the tightest visible cgroup and host headroom.
//! If the platform cannot provide the signals, keep the CPU-based window.
#[cfg(target_os = "linux")]
mod linux {
    use std::{fs, path::Path};

    fn field(text: &str, key: &str) -> Option<u64> {
        let line = text.lines().find_map(|line| line.strip_prefix(key))?;
        let mut values = line.split_ascii_whitespace();
        let value = values.next()?.parse::<u64>().ok()?;
        (values.next()? == "kB").then(|| value.checked_mul(1024))?
    }

    fn remaining(path: &Path) -> Option<u64> {
        let mut left = u64::MAX;
        for name in ["memory.high", "memory.max"] {
            let text = match fs::read_to_string(path.join(name)) {
                Ok(s) => s,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                _ => return None,
            };
            if text.trim() != "max" {
                let limit: u64 = text.trim().parse().ok()?;
                let used = fs::read_to_string(path.join("memory.current")).ok()?;
                left = left.min(limit.saturating_sub(used.trim().parse().ok()?));
            }
        }
        Some(left)
    }

    pub(super) fn headroom() -> Option<(u64, u64)> {
        let resident = field(&fs::read_to_string("/proc/self/status").ok()?, "VmRSS:")?;
        let mut free = field(&fs::read_to_string("/proc/meminfo").ok()?, "MemAvailable:")?;
        let hierarchy = fs::read_to_string("/proc/self/cgroup").ok()?;
        let name = hierarchy
            .lines()
            .find_map(|line| line.strip_prefix("0::/"))?;
        // A cgroup namespace may expose only the delegated root. Do not
        // traverse above it or assume unseen parent resources are free.
        let root = Path::new("/sys/fs/cgroup");
        let path = Path::new(name);
        if !path
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
        {
            return None;
        }
        let mut group = root.join(path);
        if !group.is_dir() {
            return None;
        }
        loop {
            free = free.min(remaining(&group)?);
            if group == root {
                break;
            }
            if !group.pop() {
                return None;
            }
        }
        Some((free, resident))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn cgroup_uses_the_tighter_ceiling_and_saturates_under_pressure() {
            let root =
                std::env::temp_dir().join(format!("service-window-test-{}", std::process::id()));
            fs::create_dir(&root).unwrap();
            let sample = |name, value| fs::write(root.join(name), value).unwrap();
            sample("memory.current", "100");
            sample("memory.high", "max");
            sample("memory.max", "150");
            assert_eq!(remaining(&root), Some(50));
            sample("memory.high", "125");
            assert_eq!(remaining(&root), Some(25));
            sample("memory.current", "200");
            assert_eq!(remaining(&root), Some(0));
            sample("memory.current", "invalid");
            assert_eq!(remaining(&root), None);
            fs::remove_dir_all(root).unwrap();
        }

        #[test]
        fn memory_bound_uses_bytes_and_checks_unknown_or_overflowing_samples() {
            assert_eq!(field("VmRSS:\t17 kB\n", "VmRSS:"), Some(17408));
            assert_eq!(field("VmRSS: 123 B", "VmRSS:"), None);
            assert_eq!(field("VmRSS: 18446744073709551615 kB", "VmRSS:"), None);
        }
    }
}

pub(super) fn growth_room() -> u64 {
    #[cfg(target_os = "linux")]
    {
        let Some((free, rss)) = linux::headroom() else {
            return 0;
        };
        if crate::rules::growth_room(free, rss) {
            free / rss
        } else {
            0
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}
