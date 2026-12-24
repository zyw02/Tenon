use plugin_sdk::prelude::*;

#[event(topic = "example/ping", version = "1.0", dispatch = "emit", payload = u64, wire)]
pub struct Ping;

#[event(topic = "example/wrap", version = "1.0", dispatch = "waterfall",
        asynchronous = true, payload = u64, result = String, wire)]
pub struct Wrap;
