"""Create the isolated, same-binary A/B probe. Never edit repository sources."""

import argparse
import difflib
import json
import shutil
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]


def edit(path, before, after, count=1):
    source = path.read_text()
    if source.count(before) != count:
        raise RuntimeError(f"unexpected source version in {path} at {before!r}")
    path.write_text(source.replace(before, after))


def stage(root):
    root.mkdir()  # a new empty directory only
    agent = root / "agent"
    dest = root / "verification/concurrency/channel-ab"
    (dest / "src").mkdir(parents=True)
    shutil.copytree(ROOT / "agent/src", agent / "src")
    shutil.copytree(ROOT / "agent/examples/cli", agent / "examples/cli")
    shutil.copyfile(ROOT / "agent/Cargo.toml", agent / "Cargo.toml")
    for f in ("Cargo.toml", "Cargo.lock", "src/main.rs"):
        shutil.copyfile(HERE / f, dest / f)
    # Both copies must use the exact same unmodified kernel crate as the stock test.
    edit(agent / "Cargo.toml", 'path = ".."', f"path = {json.dumps(str(ROOT))}")
    edit(agent / "Cargo.toml", 'path = "../native', f'path = "{ROOT}/native', 2)
    edit(dest / "Cargo.toml", 'path = "../../.."', f"path = {json.dumps(str(ROOT))}")
    edit(
        dest / "Cargo.toml",
        "publish = false",
        'publish = false\nautobins = false\n\n[[bin]]\nname = "aios-wait-probe"\npath = "src/main.rs"',
    )
    shutil.copyfile(HERE / "wait_probe.rs", agent / "src/wait_probe.rs")
    edit(
        agent / "src/lib.rs",
        "pub mod adapter;",
        "pub mod adapter;\npub mod wait_probe;",
    )
    ports = agent / "src/ports.rs"
    edit(
        ports,
        "member\n                    .call(|provider, _| provider.prepare_for_turn",
        "crate::wait_probe::call(&member, true, None, |provider, _| provider.prepare_for_turn",
    )
    edit(
        ports,
        "let effect = handler.call_continued(parent, |provider, ctx| {",
        "let effect = crate::wait_probe::call(&handler, false, parent, |provider, ctx| {",
    )
    entry = agent / "src/entry.rs"
    edit(
        entry,
        "task.with_services(move |ctx| work.run(ctx))?;\n            Ok(())\n        });",
        "task.with_services(move |ctx| work.run(ctx))?;\n            Ok(())\n        }).inspect_err(crate::wait_probe::record);",
    )
    main = dest / "src/main.rs"
    edit(
        main,
        "let (auto, pool, gateway) = match plan.mode.as_str() {",
        "aios_agent::wait_probe::select(&plan.mode);\n        let (auto, pool, gateway) = match plan.mode.as_str() {",
    )
    edit(
        main,
        '"mount-off" | "mount-on" =>',
        '"mount-off" | "mount-on" | "mount-catalog" | "mount-tool" | "mount-both" =>',
    )
    edit(main, 'plan.mode == "mount-on"', '(mount_pair && plan.mode != "mount-off")', 2)
    edit(
        main, '"both" => (true, true, None)', '"notice" | "both" => (true, true, None)'
    )
    edit(
        main,
        "let gateway = k.service::<Gateway>",
        "let notify = NOTIFY.load(Ordering::Relaxed);\n    let gateway = k.service::<Gateway>",
    )
    edit(
        main,
        "fn main() -> aios_agent::Result<()> {",
        "static NOTIFY: AtomicBool = AtomicBool::new(false);\nfn main() -> aios_agent::Result<()> {",
    )
    edit(
        main,
        "let (kernel, id) = stock::build(&plan)?;",
        'NOTIFY.store(plan.mode == "notice", Ordering::Relaxed);\n    let (kernel, id) = stock::build(&plan)?;',
    )
    edit(
        main,
        "if let Some(gateway) = gw {",
        """if notify {
                let mut item = item;
                item.entered = us();
                let session = format!("s-{id}");
                let key = format!("key-{id}");
                let (ticket, notice) = h.call(|e, ctx| e.submit_notified(ctx, &session, key, text))
                    .unwrap().unwrap();
                assert_eq!(ticket.session, session);
                assert_eq!(ticket.epoch, 0);
                item.turn=Some(ticket.turn);
                item.submitted=us();
                if let Some(ready) = notice {
                    ready.await;
                }
                item.polls = 1;
                let status=Client::Host(&h).follow(&ticket);
                item.end = us();
                match status {
                    Ok(TurnStatus::Completed(text)) => { item.status="ok".into(); item.detail=text; }
                    Ok(TurnStatus::Failed(error)) => { item.status="failed".into(); item.detail=error; }
                    other => panic!("unexpected after notification {other:?}"),
                }
                item
            } else if let Some(gateway) = gw {""",
    )
    edit(
        main,
        '"retired_pending":retired.pending',
        '"retired_pending":retired.pending,"spawn_errors":aios_agent::wait_probe::errors()',
    )
    for old, new in (
        (ROOT / "agent/src/ports.rs", ports),
        (ROOT / "agent/src/entry.rs", entry),
        (HERE / "src/main.rs", main),
    ):
        print(
            "".join(
                difflib.unified_diff(
                    old.read_text().splitlines(True),
                    new.read_text().splitlines(True),
                    "stock/" + old.name,
                    "probe/" + new.name,
                )
            )
        )


if __name__ == "__main__":
    ap = argparse.ArgumentParser()
    ap.add_argument("new_dir", type=Path)
    stage(ap.parse_args().new_dir.resolve())
