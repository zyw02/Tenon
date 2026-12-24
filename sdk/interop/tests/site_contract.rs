use plugin_sdk::prelude::*;

#[service(key = "site.labels", version = "1.0", accessor = "site_label", wire)]
pub trait SiteLabel {
    async fn lookup(&self, id: u64) -> Result<String>;
}
