//! A contract, two components, and the host which selects them.
//! No business service is built into the kernel.
use plugin_sdk::{
    host::{KernelBuilder, register},
    prelude::*,
};

mod contracts {
    use plugin_sdk::prelude::*;

    #[service(key = "memory", version = "1.0", accessor = "memory")]
    pub trait Memory {
        fn search(&self, query: &str) -> Result<String>;
    }
}

mod provider {
    use super::contracts::*;
    use plugin_sdk::prelude::*;

    struct Store;
    impl Memory for Store {
        fn search(&self, query: &str) -> Result<String> {
            match query {
                "release" => Ok("1.0".into()),
                _ => Err("entry not found".into()),
            }
        }
    }

    pub fn manifest() -> Manifest {
        Manifest::new("store").provide::<MemoryService>(MemoryService::MINOR)
    }
    pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
        ctx.provide::<MemoryService>(Store)
    }
}

mod consumer {
    use super::contracts::*;
    use plugin_sdk::prelude::*;

    pub fn manifest() -> Manifest {
        Manifest::new("reader").inject::<MemoryService>(MemoryService::MINOR)
    }
    pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
        let query = "release";
        let result = ctx.memory().search(query)?;
        println!("{result}");
        Ok(())
    }
}

fn main() -> Result<()> {
    let mut builder = KernelBuilder::new();
    register(&mut builder, provider::manifest(), provider::apply)?;
    register(&mut builder, consumer::manifest(), consumer::apply)?;
    let kernel = builder.build();
    let candidate = kernel.prepare("app", &["reader", "store"])?;
    kernel.commit(candidate)?;
    Ok(())
}
