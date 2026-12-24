use greeting_plugin::api::GreetingService;
use plugin_sdk::{Result, host};

#[tokio::test]
async fn publish_call_and_withdraw() -> Result<()> {
    let mut builder = host::builder();
    greeting_plugin::register(&mut builder)?;
    let kernel = builder.build();
    kernel.set_target("demo", host::Target::from_ids(&["greeting"]))?;

    let handle = kernel
        .service::<GreetingService>("demo")
        .ok_or("missing greeting")?;
    let response = GreetingService::bind(&handle).greet("Ada".into()).await?;
    assert_eq!(response, "Hello, Ada!");

    kernel.set_target("demo", host::Target::default())?;
    assert!(kernel.service::<GreetingService>("demo").is_none());
    Ok(())
}
