//! A pending owner can be released deterministically by cancelling its caller.
use plugin_abi::{Context, Plugin, Reply, Request, Result};

struct Receiver(usize);

impl Plugin for Receiver {
    fn start(_: &mut Context<'_>, _: String) -> Result<Self> {
        Ok(Self(0))
    }

    async fn call(&mut self, request: Request) -> Result<Reply> {
        if request.text == "hold" {
            std::future::pending::<()>().await;
        }
        self.0 += 1;
        Ok(Reply {
            text: format!("{}-{}", request.text, self.0),
            call_id: request.call_id,
        })
    }
}

plugin_abi::export!(Receiver);
