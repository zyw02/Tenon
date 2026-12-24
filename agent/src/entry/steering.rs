use std::sync::atomic::Ordering;

use serde::{Deserialize, Serialize};

use super::{Ledger, SessionView, Ticket, TurnStatus, record};
use crate::Result;

const MAX_INPUTS: usize = 8;

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct SteeringReceipt {
    pub ticket: Ticket,
    pub sequence: usize,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", content = "detail", rename_all = "snake_case")]
pub enum SteeringStatus {
    Queued,
    Committed,
    Rejected(String),
    Uncommitted,
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Input {
    key: String,
    pub(super) text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) denial: Option<String>,
}

impl Ledger {
    pub(super) fn steer(
        &self,
        ticket: &Ticket,
        key: String,
        input: String,
    ) -> Result<SteeringReceipt> {
        if key.trim().is_empty()
            || key.len() > 256
            || input.trim().is_empty()
            || input.len() > 65_536
        {
            return Err("invalid steering key or input".into());
        }
        let sequence = self.update(|state| {
            record(state, ticket)?;
            let turn = state.turns.get_mut(&ticket.turn).expect("checked turn");
            if let Some((index, accepted)) = turn
                .steering
                .iter()
                .enumerate()
                .find(|(_, previous)| previous.key == key)
            {
                if accepted.text != input {
                    return Err("steering key reused with different input".into());
                }
                return Ok(index + 1);
            }
            if turn.status != TurnStatus::Pending
                || turn.steering_closed
                || turn.cancel.load(Ordering::Acquire)
            {
                return Err("turn is closed to new steering input".into());
            }
            if turn.steering.len() >= MAX_INPUTS {
                return Err("turn steering input limit reached".into());
            }
            turn.steering.push(Input {
                key,
                text: input,
                denial: None,
            });
            Ok(turn.steering.len())
        })?;
        self.inbox_changed.notify_all();
        Ok(SteeringReceipt {
            ticket: ticket.clone(),
            sequence,
        })
    }

    pub(super) fn follow_steering(&self, receipt: &SteeringReceipt) -> Result<SteeringStatus> {
        let state = self.lock()?;
        let turn = record(&state, &receipt.ticket)?;
        let input = receipt
            .sequence
            .checked_sub(1)
            .and_then(|index| turn.steering.get(index))
            .ok_or("unknown steering receipt")?;
        Ok(match &turn.status {
            TurnStatus::Pending => SteeringStatus::Queued,
            TurnStatus::Completed(_) => match &input.denial {
                Some(reason) => SteeringStatus::Rejected(reason.clone()),
                None => SteeringStatus::Committed,
            },
            _ => SteeringStatus::Uncommitted,
        })
    }
}

impl SessionView<'_> {
    /// Take the accepted suffix. At finalization, atomically seal input if the suffix is empty.
    pub(crate) fn take_steering(&self, seal_if_empty: bool) -> Result<Vec<(usize, String)>> {
        let mut state = self.ledger.lock()?;
        self.active(&state)?;
        let turn = state
            .turns
            .get_mut(&self.ticket.turn)
            .expect("checked turn");
        let seen = self.steering_seen.get();
        if seen == turn.steering.len() && seal_if_empty {
            turn.steering_closed = true;
        }
        self.steering_seen.set(turn.steering.len());
        Ok(turn
            .steering
            .iter()
            .enumerate()
            .skip(seen)
            .map(|(index, input)| (index, input.text.clone()))
            .collect())
    }

    pub(crate) fn reject_steering(&self, index: usize, reason: String) {
        self.steering_denials.borrow_mut().insert(index, reason);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn closing_input_rejects_new_work_but_keeps_the_previous_receipt() -> Result<()> {
        let ledger = Arc::new(Ledger::default());
        let (ticket, turn) = ledger.accept("session", "initial".into(), "input".into())?;
        let view = SessionView::new(&ledger, &ticket);
        let receipt = ledger.steer(&ticket, "first".into(), "follow-up".into())?;
        assert_eq!(view.take_steering(true)?, vec![(0, "follow-up".into())]);
        assert!(view.take_steering(true)?.is_empty());
        assert!(
            ledger
                .steer(&ticket, "late".into(), "new input".into())
                .is_err()
        );
        assert_eq!(
            ledger.steer(&ticket, "first".into(), "follow-up".into())?,
            receipt
        );
        let mut forged = ticket.clone();
        forged.epoch += 1;
        assert!(
            ledger
                .steer(&forged, "first".into(), "follow-up".into())
                .is_err()
        );
        assert_eq!(ledger.follow_steering(&receipt)?, SteeringStatus::Queued);
        turn.expect("accepted turn")
            .finish(TurnStatus::Cancelled, None, None)?;
        assert_eq!(
            ledger.follow_steering(&receipt)?,
            SteeringStatus::Uncommitted
        );
        Ok(())
    }
}
