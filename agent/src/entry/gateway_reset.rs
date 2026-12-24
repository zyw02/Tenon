use aios_kernel::CallContext;
use serde::{Deserialize, Serialize};

use super::{AgentEntry, Ledger, LedgerState, SessionManager};
use crate::Result;

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct GatewaySession {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reset: Option<Reset>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Reset {
    request: String,
    previous_boundary: Option<String>,
    phase: Phase,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(tag = "state", content = "epoch", rename_all = "snake_case")]
enum Phase {
    Prepared,
    Committed(u64),
}

impl GatewaySession {
    fn prepared(&self) -> Option<&str> {
        match self.reset.as_ref()? {
            Reset {
                request,
                phase: Phase::Prepared,
                ..
            } => Some(request),
            _ => None,
        }
    }

    pub(super) fn commit(&mut self, epoch: u64) {
        self.reset.as_mut().expect("prepared reset").phase = Phase::Committed(epoch);
    }

    fn reset(&self, request: &str) -> Result<&Reset> {
        self.reset
            .as_ref()
            .filter(|reset| reset.request == request)
            .ok_or_else(|| "unknown Gateway reset".into())
    }
}

impl LedgerState {
    fn gateway_manages_session(&self, session: &str) -> bool {
        self.sessions.get(session).is_some_and(|session| {
            // Older ledgers recorded the request's origin only on the turn.
            session.gateway.is_some()
                || session
                    .requests
                    .values()
                    .any(|turn| self.turns[turn].native_gateway)
        })
    }

    pub(super) fn check_gateway_reset(&self, session: &str, request: Option<&str>) -> Result<()> {
        let prepared = self
            .sessions
            .get(session)
            .and_then(|session| session.gateway.as_ref())
            .and_then(GatewaySession::prepared);
        match (prepared, request) {
            (Some(active), Some(requested)) if active == requested => Ok(()),
            (_, Some(_)) => Err("unknown or settled Gateway reset".into()),
            (Some(_), None) => Err("Gateway session reset is unresolved".into()),
            (None, None) => Ok(()),
        }
    }

    fn gateway(&self, session: &str) -> Result<&GatewaySession> {
        self.sessions
            .get(session)
            .and_then(|session| session.gateway.as_ref())
            .ok_or_else(|| "session has no Gateway binding".into())
    }
}

impl Ledger {
    fn prepare_gateway_reset(
        &self,
        session: &str,
        request: String,
        previous_boundary: Option<String>,
    ) -> Result<bool> {
        if request.is_empty()
            || request.len() > 128
            || previous_boundary
                .as_ref()
                .is_some_and(|id| id.is_empty() || id.len() > 128)
        {
            return Err("invalid Gateway reset identity".into());
        }
        self.update(|state| {
            if !state.gateway_manages_session(session) {
                return Ok(false);
            }
            let current = state
                .sessions
                .get_mut(session)
                .expect("checked Gateway session");
            if current.active.is_some() || state.controls.contains(session) {
                return Err("session is busy".into());
            }
            if current.epoch == u64::MAX {
                return Err("session epochs exhausted".into());
            }
            let gateway = current.gateway.get_or_insert_with(Default::default);
            if let Some(reset) = &gateway.reset {
                if matches!(reset.phase, Phase::Prepared) {
                    if reset.request == request {
                        if reset.previous_boundary != previous_boundary {
                            return Err(
                                "Gateway reset no longer matches its prepared transcript".into()
                            );
                        }
                        return Ok(true);
                    }
                    return Err("Gateway session reset is unresolved".into());
                }
                if reset.request == request {
                    return Err("Gateway reset identity was already settled".into());
                }
            }
            gateway.reset = Some(Reset {
                request,
                previous_boundary,
                phase: Phase::Prepared,
            });
            Ok(true)
        })
    }

    fn gateway_reset_phase(&self, session: &str, request: &str) -> Result<Phase> {
        Ok(self.lock()?.gateway(session)?.reset(request)?.phase)
    }
}

impl AgentEntry {
    pub(crate) fn gateway_reset_state(
        &self,
        ctx: CallContext<'_>,
        session: &str,
    ) -> Result<serde_json::Value> {
        ctx.with_dependency::<SessionManager, _>(|ledger, _| {
            let state = ledger.lock()?;
            let prepared = state.gateway(session).ok()
                .and_then(|gateway| gateway.reset.as_ref())
                .filter(|reset| matches!(reset.phase, Phase::Prepared));
            Ok(serde_json::json!({ "managed": state.gateway_manages_session(session), "reset": prepared }))
        })?
    }

    pub(crate) fn prepare_gateway_reset(
        &self,
        ctx: CallContext<'_>,
        session: &str,
        request: String,
        previous_boundary: Option<String>,
    ) -> Result<bool> {
        ctx.with_dependency::<SessionManager, _>(|ledger, _| {
            ledger.prepare_gateway_reset(session, request, previous_boundary)
        })?
    }

    pub(crate) fn finish_gateway_reset(
        &self,
        ctx: CallContext<'_>,
        session: &str,
        request: &str,
    ) -> Result<u64> {
        let phase = ctx.with_dependency::<SessionManager, _>(|ledger, _| {
            ledger.gateway_reset_phase(session, request)
        })??;
        match phase {
            Phase::Committed(epoch) => Ok(epoch),
            Phase::Prepared => self.reset_with_hooks(ctx, session, Some(request)),
        }
    }
}
