use super::reachable::reachable;
use super::*;
use files::hash_file;
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};

#[test]
fn every_three_module_graph_matches_the_intersection_of_closed_supersets() {
    // Exhaustive independent specification, including self-imports, cycles,
    // unreachable files and multiple entry points.
    for graph in 0u16..512 {
        let row = |i: usize| (graph >> (3 * i)) & 7;
        let imports: Vec<Vec<_>> = (0..3)
            .map(|i| (0..3).filter(|&j| row(i) & (1 << j) != 0).collect())
            .collect();
        let mask = |n: u16| (0..3).map(|i| n & (1 << i) != 0).collect::<Vec<_>>();
        for entries in 0..8 {
            let expected = (0u16..8)
                .filter(|&set| entries & !set == 0)
                .filter(|&set| (0..3).all(|i| set & (1 << i) == 0 || row(i) & !set == 0))
                .fold(7, |common, set| common & set);
            assert_eq!(reachable(&mask(entries), &imports), Some(mask(expected)));
        }
    }
}

#[test]
fn code_cycles_are_iterative_and_invalid_edges_are_rejected() {
    let mut roots = vec![false; 4096];
    roots[0] = true;
    let mut imports: Vec<_> = (0..4096).map(|i| vec![(i + 1) % 4096]).collect();
    assert_eq!(reachable(&roots, &imports), Some(vec![true; 4096]));
    imports[4095] = vec![4096];
    assert_eq!(reachable(&roots, &imports), None);
    assert_eq!(reachable(&roots[..1], &imports), None);
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "aios-code-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn release_rejects_ambiguous_or_incomplete_graphs() {
    let dir = Scratch::new();
    let path = dir.0.join("release.json");
    let hash = "a".repeat(64);
    let entry = json!({"path":"worker","sha256":hash});
    for files in [
        json!([entry, entry]),
        json!([{"path":"../worker","sha256":hash}]),
        json!([{"path":"/worker","sha256":hash}]),
        json!([{"path":"a//worker","sha256":hash}]),
        json!([{"path":"worker","sha256":hash,"imports":["missing"]}]),
        json!([{"path":"worker","sha256":hash,"imports":["worker","worker"]}]),
        json!([{"path":"worker","sha256":"abc"}]),
    ] {
        fs::write(&path, json!({"version":1,"files":files}).to_string()).unwrap();
        assert!(Release::read(&path).is_err(), "{files}");
    }
    fs::write(&path, json!({"version":1,"files":[entry]}).to_string()).unwrap();
    let release = Release::read(&path).unwrap();
    assert!(release.closure(&[dir.0.join("unknown")]).is_err());
    assert!(release.closure(&[dir.0.with_extension("outside")]).is_err());
}

#[cfg(unix)]
#[test]
fn linked_paths_are_rejected_before_copying_code() {
    use std::os::unix::fs::symlink;
    let dir = Scratch::new();
    let program = dir.0.join("worker");
    fs::write(&program, b"code").unwrap();
    let link = dir.0.join("entry");
    symlink(&program, &link).unwrap();
    let parent = dir.0.join("loop");
    symlink(&dir.0, &parent).unwrap();
    for file in [link, parent.join("worker")] {
        assert!(hash_file(&file, &mut 65536).is_err());
    }
    assert!(hash_file(&program, &mut 3).is_err());
}

#[test]
fn repeated_releases_keep_only_current_previous_and_held_images() {
    let dir = Scratch::new();
    let program = dir.0.join("worker");
    let mut updates = CodeUpdates::new(Settings {
        cache: Some(dir.0.clone()),
        max_bytes: Some(1),
        max_cache_bytes: Some(4),
        ..Default::default()
    })
    .unwrap();
    updates.track(
        "worker".into(),
        Source::new("slot", vec![program.clone()], Kind::Worker).unwrap(),
    );
    fs::write(&program, [0u8]).unwrap();
    updates.assemble(["slot"].into_iter(), |_| Ok(1)).unwrap();
    let held = updates.current.select("slot");
    for n in 1u8..=120 {
        fs::write(&program, [n]).unwrap();
        let before = updates.report(n.into(), &BTreeSet::new());
        let rejected = updates.reload(n.into(), false, |_| Err("cannot start".into()));
        assert!(rejected.is_err());
        let after = updates.report(n.into(), &BTreeSet::new());
        assert_eq!(before["active"], after["active"]);
        assert_eq!(before["previous"], after["previous"]);
        assert_eq!(before["cache_bytes"], after["cache_bytes"]);
        let next = updates
            .reload(n.into(), false, |_| Ok(u64::from(n) + 1))
            .unwrap();
        assert_eq!(next.1, ["worker"]);
        assert_eq!(updates.cache_bytes(), if n == 1 { 2 } else { 3 });
    }
    drop(held);
    assert_eq!(updates.cache_bytes(), 2);
    updates.assemble(std::iter::empty(), |_| Ok(122)).unwrap();
    assert_eq!(updates.cache_bytes(), 0);
    assert!(!updates.report(122, &BTreeSet::new())["previous"].is_object());
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
}
