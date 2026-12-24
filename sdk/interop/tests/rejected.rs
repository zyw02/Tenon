//! Negative integration fixture. Never selected for production.
use plugin_contracts::{CatalogService, ReportService};
use plugin_sdk::prelude::*;

#[plugin(name = "directory", provide(CatalogService), optional(ReportService))]
pub fn apply(_: &mut Ctx<'_, Setup>) -> StartResult {
    Err("candidate self-check failed".into())
}
