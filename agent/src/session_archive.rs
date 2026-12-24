use serde::{Deserialize, Serialize};

use crate::{HookContext, Message, Result, slot};

slot!(SessionArchive, "session.archive", dyn SessionArchiveSink);

#[derive(Clone, Deserialize, Serialize)]
pub struct ArchivedSession {
    pub identity: HookContext,
    pub history: Vec<Message>,
}

pub trait SessionArchiveSink: Send + Sync {
    /// Identifies one destination across compatible worker replacements.
    fn consumer(&self) -> &str;

    /// Acknowledge only after the snapshot is durable. The same snapshot may
    /// arrive again after a lost reply or after the receiving process restarts.
    fn store(&self, snapshot: &ArchivedSession) -> Result<()>;
}
