//! Synchronization used only by the mixed-plugin integration test.
use super::VERSION;
use std::{
    fs,
    path::Path,
    thread,
    time::{Duration, Instant},
};
use text_tool_sdk::{Cancellation, Result, Tasks};
pub fn watch(dir: &Path, tasks: &mut Tasks) -> Result<()> {
    let marker = dir.join(format!("stopped-{VERSION}"));
    tasks.spawn(move |stop| {
        while !stop.cancelled() {
            thread::sleep(Duration::from_millis(2));
        }
        fs::write(marker, b"done").unwrap();
    })?;
    Ok(())
}
pub fn pause(dir: &Path, cancel: Cancellation<'_>) -> Result<()> {
    if VERSION == "v1" && dir.join("hold").exists() {
        fs::write(dir.join("entered"), b"v1")?;
        let until = Instant::now() + Duration::from_secs(12);
        while !dir.join("resume").exists() {
            if cancel.cancelled() || Instant::now() > until {
                return Err("cancelled".into());
            }
            thread::sleep(Duration::from_millis(2));
        }
    }
    fs::write(dir.join(format!("invoked-{VERSION}")), b"called")?;
    Ok(())
}
