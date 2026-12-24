// One caller per instance; no cross-instance sharing of a mutable service.
fn main() {
    use std::sync::Barrier;
    let policy = std::env::args().nth(1).unwrap();
    let count: usize = std::env::args().nth(2).unwrap().parse().unwrap();
    assert!([1, 4, 16].contains(&count));
    let mut hosts: Vec<_> = (0..count)
        .map(|_| backend::Backend::start(&policy))
        .collect();
    let data = std::fs::read("in-6").unwrap();
    let data = data.as_slice();
    let start = &Barrier::new(count + 1);
    let wait = &Barrier::new(count + 1);
    let finish = &Barrier::new(count + 1);
    let release = &Barrier::new(count + 1);
    std::thread::scope(|scope| {
        let jobs: Vec<_> = hosts
            .iter_mut()
            .map(|host| {
                scope.spawn(move || {
                    let mut times = Vec::with_capacity(64);
                    for _ in 0..6 {
                        assert_eq!(host.call(data).unwrap(), 28051);
                    }
                    wait.wait();
                    start.wait();
                    for _ in 0..64 {
                        let t = Instant::now();
                        let value = host.call(black_box(data)).unwrap();
                        times.push(t.elapsed().as_nanos() as u64);
                        assert_eq!(value, 28051);
                    }
                    finish.wait();
                    release.wait();
                    times
                })
            })
            .collect();
        wait.wait();
        let t = Instant::now();
        start.wait();
        finish.wait();
        let total = t.elapsed().as_nanos();
        println!("{total}");
        io::stdout().flush().unwrap();
        // Hold every instance and caller for the memory snapshot.
        let mut signal = String::new();
        io::stdin().read_line(&mut signal).unwrap();
        release.wait();
        let mut times = Vec::with_capacity(count * 64);
        for job in jobs {
            times.extend(job.join().unwrap());
        }
        times.sort_unstable();
        println!(
            "{} {} {}",
            times[times.len() / 2],
            times[(times.len() * 95).div_ceil(100) - 1],
            times[times.len() - 1]
        );
    });
}
