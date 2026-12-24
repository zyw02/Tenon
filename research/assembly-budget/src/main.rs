mod kernel;
#[cfg(any(
    feature = "worker",
    feature = "dynamic",
    feature = "interpreter",
    feature = "aot"
))]
mod routes;
#[cfg(any(
    feature = "worker",
    feature = "dynamic",
    feature = "interpreter",
    feature = "aot"
))]
mod work;

fn main() {
    if std::env::args().nth(1).as_deref() == Some("bare") {
        // Same minimal workload, with or without a loader linked in.
        let k = kernel::bare();
        println!("ready");
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "end");
        std::hint::black_box(&k);
        return;
    }
    #[cfg(any(
        feature = "worker",
        feature = "dynamic",
        feature = "interpreter",
        feature = "aot"
    ))]
    routes::run();
}
