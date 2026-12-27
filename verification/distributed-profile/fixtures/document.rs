use super::{
    api::{Document, DocumentService},
    journal,
};
use plugin_sdk::{
    affinity::{Binding, BindingKey},
    prelude::*,
};
use std::path::PathBuf;
use std::{
    collections::BTreeSet,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

struct Agent {
    node: String,
    documents: Mutex<BTreeSet<BindingKey>>,
    edits: AtomicU64,
    volume: Option<PathBuf>,
    owner_thread: bool,
}

impl Document for Agent {
    async fn edit(&self, ctx: &Ctx<'_, Call>, create: bool) -> Result<(String, Binding, String)> {
        self.edits.fetch_add(1, Ordering::SeqCst);
        let binding = ctx.binding().ok_or("missing admitted binding")?;
        let principal = ctx.principal().ok_or("missing authenticated principal")?;
        if principal.isolation != binding.key.isolation {
            return Err("identity mismatch".into());
        }
        if let Some(root) = &self.volume {
            journal::wait_at_gate(ctx, root, &self.node, binding, self.owner_thread).await?;
            journal::edit(root, binding, &self.node, &principal.subject, create)?;
        } else if create {
            let mut documents = self.documents.lock().unwrap();
            documents.insert(binding.key.clone());
        } else if !self.documents.lock().unwrap().contains(&binding.key) {
            return Err("document missing on this agent".into());
        }
        Ok((
            self.node.clone(),
            binding.clone(),
            principal.subject.clone(),
        ))
    }

    async fn edits(&self, ctx: &Ctx<'_, Call>) -> Result<u64> {
        ctx.principal().ok_or("missing authenticated principal")?;
        Ok(self.edits.load(Ordering::SeqCst))
    }

    async fn location(&self, ctx: &Ctx<'_, Call>) -> Result<String> {
        if ctx.binding().is_some() || ctx.principal().is_none() {
            return Err("unexpected ordinary call metadata".into());
        }
        Ok(self.node.clone())
    }
}

pub fn provide(ctx: &mut Ctx<'_, Setup>, owner_thread: bool) -> StartResult {
    let mut node = ctx.config_text();
    let mut volume = None;
    if node.starts_with('{') {
        let data = ctx.config_as::<plugin_sdk::Value>()?;
        node = data["node"].as_str().ok_or("missing node")?.to_owned();
        volume = Some(
            data["journal"]
                .as_str()
                .ok_or("missing business journal")?
                .into(),
        );
    }
    if node.is_empty() {
        node = std::env::var("PROFILE_NODE").map_err(|err| err.to_string())?;
    }
    ctx.provide::<DocumentService>(Agent {
        node,
        documents: Mutex::default(),
        edits: AtomicU64::default(),
        volume,
        owner_thread,
    })
}
