mod work;
use plugin_abi::{Context, Plugin, Reply, Request, Result};
struct Hash;
impl Plugin for Hash {
    fn start(_: &mut Context<'_>, _: String) -> Result<Self> {
        Ok(Self)
    }
    async fn call(&mut self, r: Request) -> Result<Reply> {
        Ok(Reply {
            call_id: r.call_id,
            text: work::checksum(r.text.as_bytes()).to_string(),
        })
    }
}
plugin_abi::export!(Hash);
