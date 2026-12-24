use super::{
    Mixed, VERSION,
    testkit::{Decision, run},
};
use std::fs;
use text_tool_sdk::Result;

#[test]
fn text_tool_and_hook_use_the_same_version() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().to_owned();
    fs::write(root.join("sample.txt"), "a\nb\nc\n")?;
    let Decision::Allowed(score) = run::<Mixed>(&root, "count", false)? else {
        panic!("unexpected denial")
    };
    assert_eq!(score.lines, 3);
    assert_eq!(score.score, if cfg!(feature = "v2") { 9 } else { 6 });
    assert_eq!(score.hook.as_deref(), Some(VERSION));
    assert!(root.join(format!("stopped-{VERSION}")).exists());
    Ok(())
}

#[test]
fn denial_skips_the_command() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().to_owned();
    fs::write(root.join("sample.txt"), [b'x'; 20])?;
    assert!(matches!(
        run::<Mixed>(&root, "count", false)?,
        Decision::Denied
    ));
    assert!(!root.join(format!("invoked-{VERSION}")).exists());
    assert!(root.join(format!("stopped-{VERSION}")).exists());
    Ok(())
}

#[cfg(not(feature = "v2"))]
#[test]
fn cancellation_stops_the_pending_call_and_releases_its_task() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().to_owned();
    fs::write(root.join("hold"), "")?;
    fs::write(root.join("sample.txt"), "a\n")?;
    let Err(e) = run::<Mixed>(&root, "count", true) else {
        panic!("call should have been cancelled")
    };
    assert_eq!(e.to_string(), "cancelled");
    assert!(!root.join("invoked-v1").exists());
    assert!(root.join("stopped-v1").exists());
    Ok(())
}
