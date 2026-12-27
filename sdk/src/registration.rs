//! An SDK factory can be added at boot or after the kernel has started.
//! Both paths use the kernel catalog and the same service admission policy.
use kernel::{ComponentBatch, Kernel, KernelBuilder};

mod sealed {
    use super::*;

    pub trait Registry {
        fn plugin_batch(&mut self) -> &mut ComponentBatch;
    }
    impl Registry for KernelBuilder {
        fn plugin_batch(&mut self) -> &mut ComponentBatch {
            self.service_components()
        }
    }
    impl Registry for PluginBatch {
        fn plugin_batch(&mut self) -> &mut ComponentBatch {
            &mut self.0
        }
    }
}

/// Registration target accepted by SDK plugins and their generated entry points.
pub trait PluginRegistry: sealed::Registry {}
impl PluginRegistry for KernelBuilder {}
impl PluginRegistry for PluginBatch {}

/// Stage factories for a live SDK host. A registration does not grant a
/// component a slot in a product: the current target still decides that.
/// A successful install publishes the catalog. Inspect the scope's target
/// report for readiness, missing dependencies, or activation failures.
#[derive(Default)]
pub struct PluginBatch(ComponentBatch);

impl PluginBatch {
    pub fn new() -> Self {
        Self::default()
    }
    /// Install all registrations into a builder, or leave it unchanged on error.
    pub fn install_at_boot(self, builder: &mut KernelBuilder) -> crate::StartResult {
        Ok(builder.register_service_components(self.0)?)
    }

    fn checked(self, kernel: &Kernel) -> crate::Result<ComponentBatch> {
        if !kernel.requires_service_channels() {
            return Err("SDK plugins require a host built with host::builder()".into());
        }
        Ok(self.0)
    }
    /// For targets whose lifecycle operations are synchronous.
    pub fn install(self, kernel: &Kernel) -> crate::StartResult {
        Ok(kernel.register_components(self.checked(kernel)?)?)
    }
    /// Supports both synchronous and asynchronous lifecycle operations.
    pub async fn install_async(self, kernel: &Kernel) -> crate::StartResult {
        Ok(kernel
            .register_components_async(self.checked(kernel)?)
            .await?)
    }
}
