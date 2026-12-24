//! Only the code paths change. IDs, slots, permissions and protocol validation
//! always come from the original registration.
use std::path::{Path, PathBuf};
use std::sync::Arc;

use aios_kernel::{ComponentBatch, Kernel, KernelBuilder, Manifest, StartContext, StartResult};
use serde::Deserialize;

use super::{Adapter, WorkerChannel, dsh};
use crate::Result;
use crate::code_update::{Image, Kind, Source};

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerEntry {
    Program,
    Argument(usize),
}

pub enum Reloadable {
    Worker(Adapter, WorkerEntry),
    Dsh(dsh::DshPlugin),
}

impl Reloadable {
    fn specification(&self, channel: &WorkerChannel) -> Result<(Manifest, Source)> {
        match self {
            Self::Worker(adapter, entry) => {
                let command = &adapter.command;
                let path = match entry {
                    WorkerEntry::Program => command.program.clone(),
                    WorkerEntry::Argument(index) => PathBuf::from(
                        command
                            .args
                            .get(*index)
                            .ok_or("invalid worker code argument index")?,
                    ),
                };
                let source = Source::new(adapter.component, vec![path], Kind::Worker)?;
                Ok((super::factory(adapter.clone(), channel.clone())?.0, source))
            }
            Self::Dsh(plugin) => {
                if channel != &WorkerChannel::default() {
                    return Err("configure mounted DSH plugin limits on the shared runtime".into());
                }
                let mut entries = vec![PathBuf::from(&plugin.module)];
                for dep in &plugin.dependencies {
                    let path = Path::new(&dep.module);
                    if path.is_absolute() {
                        entries.push(path.to_owned());
                    } else if dep.module.starts_with('.') || dep.module.contains(':') {
                        return Err(
                            "DSH code dependency must use a package name or absolute path".into(),
                        );
                    }
                }
                let source = Source::new(plugin.component, entries, Kind::Dsh)?;
                Ok((dsh::factory(plugin.clone())?.0, source))
            }
        }
    }

    fn start(
        &self,
        ctx: &mut StartContext<'_>,
        image: &Arc<Image>,
        channel: &WorkerChannel,
    ) -> StartResult {
        image.pin(ctx)?;
        let project = |s: &str| -> Result<String> {
            image
                .project(Path::new(s))?
                .into_os_string()
                .into_string()
                .map_err(|_| "code path is not UTF-8".into())
        };
        match self {
            Self::Worker(adapter, entry) => {
                let mut active = adapter.clone();
                let command = &mut active.command;
                match entry {
                    WorkerEntry::Program => command.program = image.project(&command.program)?,
                    WorkerEntry::Argument(index) => {
                        command.args[*index] = project(&command.args[*index])?
                    }
                }
                let (_, start) = super::factory(active, channel.clone())?;
                start(ctx)
            }
            Self::Dsh(plugin) => {
                let mut active = plugin.clone();
                active.module = project(&active.module)?;
                for dep in &mut active.dependencies {
                    if Path::new(&dep.module).is_absolute() {
                        dep.module = project(&dep.module)?;
                    }
                }
                let (_, start) = dsh::factory(active)?;
                start(ctx)
            }
        }
    }

    pub fn register(self, builder: &mut KernelBuilder) -> Result<Source> {
        self.register_with_channel(builder, WorkerChannel::default())
    }

    pub fn register_with_channel(
        self,
        builder: &mut KernelBuilder,
        channel: WorkerChannel,
    ) -> Result<Source> {
        let (manifest, source) = self.specification(&channel)?;
        builder
            .register_configured(manifest, move |ctx, image| self.start(ctx, image, &channel))?;
        Ok(source)
    }

    pub fn install(self, kernel: &Kernel) -> Result<Source> {
        self.install_with_channel(kernel, WorkerChannel::default())
    }

    pub fn install_with_channel(self, kernel: &Kernel, channel: WorkerChannel) -> Result<Source> {
        let (manifest, source) = self.specification(&channel)?;
        let mut batch = ComponentBatch::new();
        batch.register_configured(manifest, move |ctx, image| self.start(ctx, image, &channel))?;
        kernel.register_components(batch)?;
        Ok(source)
    }
}
