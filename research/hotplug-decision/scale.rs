// Included after the same imports and digest checks as the single-instance experiment.
fn main() {
    let policy = std::env::args().nth(1).unwrap();
    let mut hosts = Vec::new();
    let data = std::fs::read("in-6").unwrap();
    println!("ready");
    io::stdout().flush().unwrap();
    for line in io::stdin().lock().lines() {
        let line = line.unwrap();
        if line == "trim" {
            assert!(hosts.is_empty());
            unsafe extern "C" {
                fn malloc_trim(pad: usize) -> i32;
            }
            // SAFETY: glibc-only experiment. All plugin threads have exited.
            unsafe {
                malloc_trim(0);
            }
            println!("trimmed");
            io::stdout().flush().unwrap();
            continue;
        }
        let n: usize = line.parse().unwrap();
        assert!(n <= 16);
        hosts.truncate(n);
        while hosts.len() < n {
            hosts.push(backend::Backend::start(&policy));
        }
        for host in &mut hosts {
            assert_eq!(host.call(&data).unwrap(), 28051);
        }
        println!("{}", hosts.len());
        io::stdout().flush().unwrap();
    }
}
