use plugin_abi::{Context, Plugin, Reply, Request, Result};

struct Echo(String);
impl Plugin for Echo {
    fn start(ctx: &mut Context<'_>, config: String) -> Result<Self> {
        ctx.after(|reply| {
            reply.text.push_str(concat!("/", env!("VERSION")));
            Ok(())
        });
        Ok(Self(config))
    }

    async fn call(&mut self, req: Request) -> Result<Reply> {
        Ok(Reply {
            text: format!("{}{}:{}", self.0, env!("VERSION"), req.text),
            call_id: req.call_id,
        })
    }
}
plugin_abi::export!(Echo);
