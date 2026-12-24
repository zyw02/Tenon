mod search;
use plugin_abi::{Context, Plugin, Reply, Request, Result};
use search::Documents;

impl Plugin for Documents {
    fn start(_: &mut Context<'_>, config: String) -> Result<Self> {
        Documents::open(&config)
    }
    async fn call(&mut self, request: Request) -> Result<Reply> {
        Ok(Reply {
            call_id: request.call_id,
            text: self.search(&request.text)?,
        })
    }
}
plugin_abi::export!(Documents);
