extern crate plugin_abi as plugin_sdk;
include!("text_service.rs");
use std::{
    io::Write,
    path::{Path, PathBuf},
    task::Poll,
};

fn note(path: &Path, phase: &[u8]) -> StartResult {
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut file| file.write_all(phase))
        .map_err(|e| e.to_string())
}

#[plugin(name = "text-provider", provide(TextService))]
pub async fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    let (file, mode) = ctx.config().split_once('|').ok_or("test configuration")?;
    let log = PathBuf::from(file);
    let mode = mode.to_owned();
    if mode != "pure" {
        let file = log.clone();
        ctx.effect(|| {
            note(&file, b"A")?;
            Ok(move || note(&file, b"a"))
        })?;
    }
    // This export must never become visible on the first Pending poll.
    ctx.provide::<TextService>(Store)?;
    let mut first = true;
    std::future::poll_fn(|cx| {
        if std::mem::take(&mut first) {
            cx.waker().wake_by_ref();
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    })
    .await;
    if mode == "stall" {
        note(&log, b"B")?;
        std::future::pending::<()>().await;
    }
    if mode.starts_with("group") {
        let file = log.clone();
        let group = ctx
            .effect_async("startup", || async move {
                note(&file, b"D")?;
                Ok(move || async move {
                    let mut first = true;
                    std::future::poll_fn(|cx| {
                        if std::mem::take(&mut first) {
                            cx.waker().wake_by_ref();
                            Poll::Pending
                        } else {
                            Poll::Ready(())
                        }
                    })
                    .await;
                    note(&file, b"d")
                })
            })
            .await?;
        let file = log.clone();
        group.defer("second", move || note(&file, b"e"))?;
        assert_eq!(group.info().unwrap().children.len(), 2);
        if mode == "group_stall" {
            std::future::pending::<()>().await;
        }
        if mode == "group_fail" {
            return Err("declined after async install".into());
        }
    }
    if mode == "reject" {
        return Err("rejected after suspension".into());
    }
    if mode == "ok" {
        note(&log, b"C")?;
    }
    Ok(())
}
struct Store;
impl Text for Store {
    async fn read_value(&self, n: u64) -> Result<String> {
        Ok(format!("async-{n}"))
    }
}
