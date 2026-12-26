extern crate plugin_abi as plugin_sdk;
include!("text_service.rs");

#[plugin(name = "reader")]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    let _ = ctx.get::<TextService>()?;
    std::fs::write(ctx.config(), b"applied").map_err(|e| e.to_string())
}
