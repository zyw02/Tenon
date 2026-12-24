//! Compile-fail specimens. Never loaded by the host.
use plugin_abi::{Context, Reply};

#[cfg(borrow)]
fn capture(ctx: &mut Context<'_>) {
    ctx.after(move |_| {
        ctx.spawn(|_| Ok(()));
        Ok(())
    });
}

#[cfg(callback)]
fn callback() -> Reply {
    Reply {
        text: Box::new(|| String::from("callback")),
        call_id: "1".into(),
    }
}

#[cfg(label)]
fn borrowed_label() -> Reply {
    Reply {
        text: "an address in this library",
        call_id: "1".into(),
    }
}
