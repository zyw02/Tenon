use plugin_sdk::prelude::*;

#[event(topic="mixed/notify", version="1.0", dispatch="parallel", payload=u64)]
pub struct Notify;
#[event(topic="mixed/decide", version="1.0", dispatch="serial", payload=u64, result=u64)]
pub struct Decide;
#[event(topic="mixed/around", version="1.0", dispatch="waterfall", asynchronous=true, payload=u64, result=u64)]
pub struct Around;
#[event(topic="mixed/counts", version="1.0", dispatch="bail", payload=u64, result=Vec<u64>)]
pub struct Counts;

#[service(key = "mixed", version = "1.0")]
pub trait Mixed {
    async fn echo(&self, ctx: &Ctx<'_, Call>, id: u64) -> Result<u64>;
    #[method(mixin = "snapshot")]
    fn read(&self) -> Result<Vec<u64>>;
}
