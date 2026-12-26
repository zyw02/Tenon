#[service(key = "typed.reader", version = "1.0", accessor = "typed_reader", wire)]
pub trait Reader {
    async fn read(&self, ctx: &Ctx<'_, Call>, n: u64) -> Result<Option<String>>;
    async fn at_start(&self) -> Result<Option<String>>;
}
