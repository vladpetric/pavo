//! When to evict from the RAM tier, and how much (DESIGN.md §6.4).

/// The host's memory, from /proc/meminfo.
#[derive(Clone, Copy, Debug)]
pub struct MemInfo {
    pub total: u64,
    pub available: u64,
}

impl MemInfo {
    pub fn read() -> Option<MemInfo> {
        Self::parse(&std::fs::read_to_string("/proc/meminfo").ok()?)
    }

    fn parse(text: &str) -> Option<MemInfo> {
        let field = |name: &str| {
            text.lines()
                .find_map(|l| l.strip_prefix(name)?.strip_prefix(':'))
                .and_then(|v| v.trim().strip_suffix("kB")?.trim().parse::<u64>().ok())
                .map(|kb| kb << 10)
        };
        Some(MemInfo { total: field("MemTotal")?, available: field("MemAvailable")? })
    }
}

/// What to evict: (bytes, minimum idle seconds of a file taken).
///
/// - Over the budget: down to 90% of it, files idle 2 s or more.
/// - The host below 5% available: until 10% is, likewise; below 2.5%,
///   any file not open.
pub fn target(resident: u64, budget: u64, mem: Option<MemInfo>) -> (u64, u32) {
    let mut want = 0;
    let mut idle = 2;
    if resident > budget {
        want = resident - budget / 10 * 9;
    }
    if let Some(m) = mem {
        if m.available < m.total / 20 {
            want = want.max(m.total / 10 - m.available);
        }
        if m.available < m.total / 40 {
            idle = 0;
        }
    }
    (want.min(resident), idle)
}

/// The default budget: half the host's memory.
pub fn default_budget(mem: Option<MemInfo>) -> u64 {
    mem.map_or(4 << 30, |m| m.total / 2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_meminfo() {
        let m = MemInfo::parse("MemTotal:       16000000 kB\nMemFree:  1 kB\nMemAvailable:    8000000 kB\n").unwrap();
        assert_eq!((m.total, m.available), (16000000 << 10, 8000000 << 10));
        assert!(MemInfo::parse("MemTotal: 5 kB\n").is_none());
    }

    #[test]
    fn targets() {
        const G: u64 = 1 << 30;
        let roomy = Some(MemInfo { total: 64 * G, available: 40 * G });
        assert_eq!(target(G, 2 * G, roomy), (0, 2));
        // 10 GiB resident, 8 GiB budget: down to 7.2 GiB.
        assert_eq!(target(10 * G, 8 * G, roomy).0, 10 * G - 8 * G / 10 * 9);
        // The host short of memory, though under budget.
        let tight = Some(MemInfo { total: 64 * G, available: 2 * G });
        assert_eq!(target(20 * G, 32 * G, tight), (64 * G / 10 - 2 * G, 2));
        let dire = Some(MemInfo { total: 64 * G, available: G });
        assert_eq!(target(20 * G, 32 * G, dire).1, 0);
        // Never more than there is.
        assert_eq!(target(G / 2, 32 * G, dire).0, G / 2);
        assert_eq!(target(0, 0, None), (0, 2));
    }
}
