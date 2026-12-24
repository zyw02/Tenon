use plugin_sdk::prelude::*;

#[event(topic = "site/notice", version = "1.0", dispatch = "emit", payload = u64, wire)]
pub struct SiteNotice;

#[event(topic = "site/wrap", version = "1.0", dispatch = "waterfall", asynchronous = true, payload = u64, result = String, wire)]
pub struct SiteWrap;
