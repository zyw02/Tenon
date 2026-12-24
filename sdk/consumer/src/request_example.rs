//! Standalone downstream project. Its only direct dependency is plugin-sdk.
use plugin_sdk::{
    envelope::{Body, Envelope, Outcome, Value},
    host::{self, KernelBuilder, Target},
    plugin_json,
    prelude::*,
};

mod contracts {
    use plugin_sdk::prelude::*;

    #[service(key = "memory", version = "1.0", accessor = "memory")]
    pub trait Memory {
        fn search(&self, query: &str) -> Result<String>;
    }

    #[service(key = "lookup", version = "1.0", accessor = "lookup")]
    pub trait Lookup {
        fn run(&self, ctx: &Ctx<'_, Call>, query: &str) -> Result<String>;
    }
}
use contracts::*;

struct Store;
impl Memory for Store {
    fn search(&self, query: &str) -> Result<String> {
        match query {
            "release" => Ok("1.0".to_owned()),
            _ => Err("entry not found".into()),
        }
    }
}

struct Reader;
impl Lookup for Reader {
    fn run(&self, ctx: &Ctx<'_, Call>, query: &str) -> Result<String> {
        ctx.memory().search(query)
    }
}

fn main() -> Result<()> {
    let store = Manifest::new("store").provide::<MemoryService>(MemoryService::MINOR);
    let reader = Manifest::new("reader")
        .inject::<MemoryService>(MemoryService::MINOR)
        .provide::<LookupService>(LookupService::MINOR);

    if std::env::args().nth(1).as_deref() == Some("--manifest") {
        println!(
            "{}",
            plugin_json(&reader, env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"))?
        );
        return Ok(());
    }

    let mut builder = KernelBuilder::new();
    host::register(&mut builder, store, |ctx| {
        ctx.provide::<MemoryService>(Store)
    })?;
    host::register(&mut builder, reader, |ctx| {
        ctx.provide::<LookupService>(Reader)
    })?;
    let kernel = builder.build();
    kernel.set_target("app", Target::from_ids(&["store", "reader"]))?;

    // This demo binds a single local fixture to a fixed, trusted entrypoint.
    // Never derive a host grant or caller identity from an untrusted frame.
    let request = Envelope::decode(include_bytes!("request.json"))?;
    request.check_service::<LookupService>()?;
    let Body::Request {
        request_id,
        payload,
        ..
    } = &request.body
    else {
        unreachable!()
    };
    let query = payload
        .get("query")
        .and_then(Value::as_str)
        .ok_or("expected string query")?;
    let handle = kernel
        .service::<LookupService>("app")
        .ok_or("lookup unavailable")?;
    let value = LookupService::bind(&handle).run(query)?;
    let reply = Envelope {
        protocol_version: request.protocol_version.clone(),
        version: request.version.clone(),
        source: "reader.1".into(),
        scope_id: "app".into(),
        revision: 1,
        body: Body::Response(Outcome::Ok {
            request_id: request_id.clone(),
            payload: value.into(),
        }),
    };
    let bytes = reply.encode()?;
    request.check_response(&Envelope::decode(&bytes)?)?;
    println!("{}", String::from_utf8(bytes)?);
    Ok(())
}
