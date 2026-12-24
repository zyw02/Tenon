#[service(
    key = "incremental-gate",
    version = "1.0",
    accessor = "incremental_gate",
    wire
)]
pub trait Gate {
    async fn wait(&self, id: u64) -> Result<()>;
}
