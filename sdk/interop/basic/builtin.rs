//! Local test host for the exact same echo.rs used by the dylib build.
use example_echo::api::EchoService;
use plugin_sdk::{Result, host};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let mut builder = host::builder();
    example_echo::register(&mut builder)?;
    let kernel = builder.build();
    kernel.set_target("local", host::Target::from_ids(&["echo"]))?;
    let handle = kernel
        .service::<EchoService>("local")
        .ok_or("echo unavailable")?;
    let reply = EchoService::bind(&handle).send("hello".into()).await?;
    assert_eq!(reply, "hello");
    println!("{reply}");
    kernel.set_target("local", host::Target::default())?;
    Ok(())
}
