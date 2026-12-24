//! This file has its own test process so procfs counts never include another
//! test. Compilers exit before the baseline. All 32 builds share one SONAME.
mod support;
use aios_kernel::{CallError, ComponentSelection, KernelBuilder, Target};
use plugin_dylib_host::{Host, Tool};
use std::{collections::BTreeSet, fs, time::Instant};
use support::*;

const IDS: [&str; 32] = [
    "p00", "p01", "p02", "p03", "p04", "p05", "p06", "p07", "p08", "p09", "p10", "p11", "p12",
    "p13", "p14", "p15", "p16", "p17", "p18", "p19", "p20", "p21", "p22", "p23", "p24", "p25",
    "p26", "p27", "p28", "p29", "p30", "p31",
];

fn count(directory: &str) -> usize {
    fs::read_dir(directory).unwrap().count()
}
fn children() -> usize {
    fs::read_dir("/proc/self/task")
        .unwrap()
        .flatten()
        .filter_map(|e| fs::read_to_string(e.path().join("children")).ok())
        .map(|s| s.split_whitespace().count())
        .sum()
}
fn images() -> BTreeSet<u64> {
    fs::read_to_string("/proc/self/maps")
        .unwrap()
        .lines()
        .filter(|s| s.contains("/memfd:aios-rust-"))
        .map(|s| s.split_whitespace().nth(4).unwrap().parse().unwrap())
        .collect()
}
fn check_images(h: &Host, n: usize) {
    let r = h.report();
    let expected: BTreeSet<_> = r.live.iter().map(|m| m.inode.unwrap()).collect();
    assert_eq!(expected.len(), n, "{r:?}");
    assert_eq!(r.live.len(), n);
    assert!(r.live.iter().all(|m| m.quarantine.is_none()));
    assert_eq!(images(), expected);
}
fn sample(phase: &str, h: &Host) {
    let rollup = fs::read_to_string("/proc/self/smaps_rollup").unwrap();
    let kib = |key: &str| -> u64 {
        rollup
            .lines()
            .find(|l| l.starts_with(key))
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap()
    };
    let c = children();
    assert_eq!(c, 0);
    println!(
        "sample={phase} pid={} children={c} libraries={} threads={} fds={} rss_kib={} pss_kib={} anon_kib={} file_kib={} shmem_kib={} image_bytes={}",
        std::process::id(),
        images().len(),
        count("/proc/self/task"),
        count("/proc/self/fd"),
        kib("Rss:"),
        kib("Pss:"),
        kib("Pss_Anon:"),
        kib("Pss_File:"),
        kib("Pss_Shmem:"),
        h.report().bytes
    );
}

#[test]
fn many_plugins_one_process_and_single_plugin_replacement() {
    #[cfg(feature = "shared-runtime")]
    let shared_lanes: usize = std::env::var("AIOS_DYLIB_LANES")
        .ok()
        .map(|s| s.parse().unwrap())
        .unwrap_or(0);
    #[cfg(not(feature = "shared-runtime"))]
    let shared_lanes: usize = 0;
    let owner_count = if shared_lanes == 0 {
        IDS.len()
    } else {
        shared_lanes.min(IDS.len())
    };
    let lab = Lab::new();
    let files: Vec<_> = IDS.iter().map(|id| lab.build("echo.rs", id)).collect();
    let swaps: usize = std::env::var("AIOS_DYLIB_SWAPS")
        .ok()
        .map(|s| s.parse().unwrap())
        .unwrap_or(32);
    assert!(swaps >= 32);
    let h = Host::new(BUDGET, 2, WAIT).unwrap();
    #[cfg(feature = "shared-runtime")]
    let h = if let Some(lanes) = std::num::NonZeroUsize::new(shared_lanes) {
        h.with_shared_runtime(lanes)
    } else {
        h
    };
    let mut b = KernelBuilder::new();
    for id in IDS {
        h.register(&mut b, id, true).unwrap();
    }
    let k = b.build();
    let built: Vec<_> = files
        .iter()
        .map(|p| {
            let image = artifact(p, "");
            #[cfg(feature = "shared-runtime")]
            if shared_lanes != 0 {
                // SAFETY: echo.rs has no TLS, jobs or blocking calls.
                return unsafe { image.allow_shared() };
            }
            image
        })
        .collect();
    let targets: Vec<_> = (0..IDS.len())
        .map(|v| {
            Target::new(
                &IDS.iter()
                    .enumerate()
                    .map(|(i, &id)| {
                        ComponentSelection::configured_value(
                            id,
                            built[if i == 0 { v } else { i }].clone(),
                        )
                    })
                    .collect::<Vec<_>>(),
            )
        })
        .collect();
    let base_threads = count("/proc/self/task");
    let base_fds = count("/proc/self/fd");
    // Pre-touch timing arrays so measurement storage does not grow per update.
    let mut switching = vec![1_u64; swaps];
    let mut total = vec![1_u64; swaps];
    sample("empty", &h);
    k.set_target(SCOPE, targets[0].clone()).unwrap();
    for id in IDS {
        assert_eq!(call(&k, id, "ping"), format!("{id}:ping"));
    }
    let peers: BTreeSet<_> = h
        .report()
        .live
        .iter()
        .filter(|m| m.name != IDS[0])
        .map(|m| m.serial)
        .collect();
    assert_eq!(peers.len(), 31);
    check_images(&h, 32);
    sample("active", &h);
    for i in 0..swaps {
        let new = (i + 1) % IDS.len();
        let old = k.service_named::<Tool>(SCOPE, IDS[0]).unwrap();
        let start = Instant::now();
        old.call(|tool, _| {
            let switch = Instant::now();
            k.set_target(SCOPE, targets[new].clone()).unwrap();
            switching[i] = switch.elapsed().as_micros() as u64;
            if i == 0 {
                check_images(&h, 33);
                sample("overlap", &h);
            }
            assert_eq!(call(&k, IDS[0], "new"), format!("{}:new", IDS[new]));
            assert_eq!(
                tool.call(request("old")).unwrap().text,
                format!("{}:old", IDS[i % IDS.len()])
            );
        })
        .unwrap();
        assert!(matches!(old.call(|_, _| ()), Err(CallError::Retired)));
        collect(&k);
        total[i] = start.elapsed().as_micros() as u64;
        let r = h.report();
        assert_eq!(r.unmapped, (i + 1) as u64);
        assert_eq!(
            r.live
                .iter()
                .filter(|m| m.name != IDS[0])
                .map(|m| m.serial)
                .collect::<BTreeSet<_>>(),
            peers
        );
        check_images(&h, 32);
        if i + 1 == swaps / 2 {
            sample("middle", &h);
        }
    }
    wait(|| count("/proc/self/task") == base_threads + owner_count);
    sample("last", &h);
    unload(&k, &h);
    wait(|| count("/proc/self/task") == base_threads && count("/proc/self/fd") == base_fds);
    sample("detached", &h);
    check_images(&h, 0);
    assert_eq!(h.report().unmapped, (swaps + 32) as u64);
    if std::env::var_os("AIOS_DYLIB_MEMORY_PROBE").is_some() {
        // Diagnostic only, never part of unload. Test whether each later cycle
        // adds permanent mappings or grows the anonymous resident set.
        for cycle in 1..=12 {
            k.set_target(SCOPE, targets[cycle % targets.len()].clone())
                .unwrap();
            for id in IDS {
                let _ = call(&k, id, "again");
            }
            unload(&k, &h);
            wait(|| count("/proc/self/task") == base_threads && count("/proc/self/fd") == base_fds);
            check_images(&h, 0);
            if matches!(cycle, 1 | 6 | 12) {
                sample(&format!("idle-{cycle}"), &h);
            }
        }
        // SAFETY: documented libc allocator operation on this process only.
        let trimmed = unsafe { libc::malloc_trim(0) };
        println!("malloc_trim={trimmed}");
        sample("trimmed", &h);
    }
    switching.sort_unstable();
    total.sort_unstable();
    let quantile = |times: &[u64], q: usize| times[(times.len() * q).div_ceil(100) - 1];
    println!(
        "swaps={swaps} builds=32 peers_unchanged=31 max_live=33 unmapped={} publish_p50_us={} publish_p95_us={} cycle_p50_us={} cycle_p95_us={}",
        swaps + IDS.len(),
        quantile(&switching, 50),
        quantile(&switching, 95),
        quantile(&total, 50),
        quantile(&total, 95)
    );
}
