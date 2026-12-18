//! A local conference keeps both SIP dialogs. Only the previously held
//! party needs a re-INVITE. Until it succeeds the two media paths stay apart.
use super::{Action, Controller, Notification, State, Transition};
use anyhow::{Context, Result, ensure};

impl Controller<'_> {
    pub(super) fn begin_conference(&mut self, id: u32, other: u32) -> Result<()> {
        ensure!(id != other, "Choose two different calls.");
        let (active, held) = if self.connected() == Some(id) {
            (id, other)
        } else {
            (other, id)
        };
        self.expect(active, State::Connected)?;
        self.expect(held, State::Held)?;
        self.conference.prepare(active, held)?;
        if let Err(error) = self.send(held, Action::SetHeld(false)) {
            self.conference.clear();
            return Err(error);
        }
        self.transition = Some(Transition::Joining { active, held });
        Ok(())
    }

    pub(super) fn begin_split(&mut self, held: u32) -> Result<()> {
        self.expect(held, State::Conferenced)?;
        let other = self
            .calls
            .keys()
            .copied()
            .find(|&id| id != held)
            .context("Missing conference participant.")?;
        self.expect(other, State::Conferenced)?;
        self.send(held, Action::SetHeld(true))?;
        self.transition = Some(Transition::Splitting { held, other });
        Ok(())
    }

    pub(super) fn changing_conference(&self) -> bool {
        matches!(
            self.transition,
            Some(
                Transition::Joining { .. }
                    | Transition::Splitting { .. }
                    | Transition::Reholding { .. }
            )
        )
    }

    pub(super) fn conference_hold_result(&mut self, id: u32, holding: bool, result: Result<()>) {
        match self.transition {
            Some(Transition::Joining { active, held }) if held == id && !holding => {
                self.transition = None;
                if let Err(error) = result {
                    self.conference.clear();
                    self.complete(false);
                    (self.notify)(Notification::ControlError(error));
                    return;
                }
                // A user hangup can beat the worker's terminal event. Do
                // not briefly bridge to an already cancelled participant.
                if !self.available(active) || !self.available(held) {
                    self.conference.clear();
                    if self.available(held) {
                        self.state(held, State::Connected);
                    }
                    self.complete(false);
                    return;
                }
                if let Err(error) = self.conference.join() {
                    // Resume already succeeded. Keep the second device gated
                    // until it is safely held again, or close that leg.
                    (self.notify)(Notification::ControlError(error));
                    self.complete(false);
                    if self.send(held, Action::SetHeld(true)).is_ok() {
                        self.transition = Some(Transition::Reholding { held });
                    } else {
                        self.calls[&held].stop.cancel();
                    }
                    return;
                }
                self.state(active, State::Conferenced);
                self.state(held, State::Conferenced);
                self.complete(true);
            }
            Some(Transition::Splitting { held, other }) if held == id && holding => {
                self.transition = None;
                match result {
                    Ok(()) => {
                        self.conference.clear();
                        self.state(held, State::Held);
                        self.state(other, State::Connected);
                        self.complete(true);
                    }
                    Err(error) => {
                        // The re-INVITE was rejected. Both legs are still live.
                        self.complete(false);
                        (self.notify)(Notification::ControlError(error));
                    }
                }
            }
            Some(Transition::Reholding { held }) if held == id && holding => {
                self.transition = None;
                match result {
                    Ok(()) => self.conference.clear(),
                    Err(error) => {
                        self.calls[&held].stop.cancel();
                        (self.notify)(Notification::ControlError(error));
                    }
                }
            }
            _ => {}
        }
    }

    fn available(&self, id: u32) -> bool {
        self.calls
            .get(&id)
            .is_some_and(|slot| !slot.stop.is_cancelled() && !slot.actions.is_closed())
    }

    pub(super) fn conference_leg_ended(&mut self, id: u32) {
        match self.transition {
            Some(Transition::Joining { active, held }) if id == active || id == held => {
                self.conference.clear();
                self.complete(false);
                // The resume may still finish. Treat its result as an
                // ordinary retrieval and keep further operations serialized.
                self.transition = (id == active).then_some(Transition::Starting {
                    target: held,
                    previous: None,
                });
            }
            Some(Transition::Reholding { held }) if id == held => {
                self.conference.clear();
                self.transition = None;
            }
            Some(Transition::Splitting { held, other }) if id == held || id == other => {
                self.complete(false);
                self.transition = (id == other).then_some(Transition::Holding {
                    source: held,
                    next: None,
                });
            }
            _ => {}
        }
        if let Ok(remaining) = self.unique(Some(State::Conferenced)) {
            self.conference.clear();
            if self.available(remaining) {
                self.state(remaining, State::Connected);
            }
        }
    }
}
