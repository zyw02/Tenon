use plugin_sdk::prelude::*;

#[event(topic = "audit", version = "1.0", dispatch = "emit", payload = u64)]
pub struct Audit;
#[event(topic = "unapproved", version = "1.0", dispatch = "emit", payload = u64)]
pub struct Secret;
#[event(topic = "around", version = "1.0", dispatch = "waterfall", asynchronous = true, payload = u64, result = String)]
pub struct Around;
#[event(topic = "check", version = "1.0", dispatch = "waterfall", payload = u64, result = String)]
pub struct Check;
#[event(topic = "record", version = "1.0", dispatch = "emit", payload = u64)]
pub struct Record;
#[event(topic = "decide", version = "1.0", dispatch = "serial", payload = u64, result = String)]
pub struct Decide;
#[event(topic = "before", version = "1.0", dispatch = "bail", payload = u64, result = String)]
pub struct Before;
#[event(topic = "notify", version = "1.0", dispatch = "parallel", payload = u64)]
pub struct Notify;

#[service(key = "port", version = "1.0", wire)]
pub trait Port {
    async fn attempt(&self, ctx: &Ctx<'_, Call>, id: u64) -> Result<String>;
}
