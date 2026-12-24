extern crate plugin_abi as plugin_sdk;

include!("text_service.rs");
use std::io::Write;
use std::path::{Path, PathBuf};

fn note(file: &Path, message: &[u8]) -> StartResult {
    std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(file)
        .and_then(|mut log| log.write_all(message))
        .map_err(|e| e.to_string())
}

#[plugin(name = "text-provider", provide(TextService))]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    let (path, mode) = ctx.config().split_once('|').ok_or("missing test path")?;
    let log = PathBuf::from(path);
    let reject = mode == "reject";
    for (start, stop) in [(b'A', b'a'), (b'B', b'b')] {
        let file = log.clone();
        ctx.effect(|| {
            note(&file, &[start])?;
            Ok(move || note(&file, &[stop]))
        })?;
    }
    if reject {
        return Err("reject after registration".into());
    }
    ctx.provide::<TextService>(Store)
}
struct Store;
impl Text for Store {
    async fn read_value(&self, n: u64) -> Result<String> {
        Ok(format!("local-{n}"))
    }
}
