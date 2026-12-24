extern crate plugin_abi as plugin_sdk;
include!("text_service.rs");
use std::io::Write;
use std::path::Path;

fn note(path: &Path, tag: u8) -> StartResult {
    std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
        .and_then(|mut f| f.write_all(&[tag]))
        .map_err(|e| e.to_string())
}

#[plugin(name = "observer", optional(TextService))]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    let path = std::path::PathBuf::from(ctx.config());
    let parent = path.clone();
    ctx.effect(|| {
        note(&parent, b'P')?;
        Ok(move || note(&parent, b'p'))
    })?;
    ctx.plugin(move |local| {
        let branch = path.clone();
        local.inject::<TextService>(move |child| {
            let record = branch.clone();
            child.effect(|| {
                note(&record, b'A')?;
                Ok(move || note(&record, b'a'))
            })?;
            Ok(())
        })?;
        Ok(())
    })?;
    Ok(())
}
