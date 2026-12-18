//! A local hold and a peer-initiated hold are independent. Watch both from the
//! media tasks themselves so muting never waits for a separate forwarding task.

use tokio::sync::watch;

use super::conference::Role;

#[derive(Clone)]
pub(super) struct HoldControl {
    pub(super) local: watch::Sender<bool>,
    pub(super) remote: watch::Sender<bool>,
}

impl HoldControl {
    pub(super) fn new() -> Self {
        Self {
            local: watch::Sender::new(false),
            remote: watch::Sender::new(false),
        }
    }

    pub(super) fn subscribe(&self) -> MediaHold {
        MediaHold {
            local: self.local.subscribe(),
            remote: self.remote.subscribe(),
            role: None,
        }
    }
}

/// A subscription to SIP hold state or device availability. A device
/// subscription additionally accounts for local conference routing.
#[derive(Clone)]
pub struct MediaHold {
    local: watch::Receiver<bool>,
    remote: watch::Receiver<bool>,
    role: Option<watch::Receiver<Role>>,
}

impl MediaHold {
    pub(super) fn with_role(mut self, role: watch::Receiver<Role>) -> Self {
        self.role = Some(role);
        self
    }

    /// Read all states and mark their current values as seen.
    pub fn is_held(&mut self) -> bool {
        self.snapshot().0
    }

    pub(super) fn snapshot(&mut self) -> (bool, bool) {
        let local = self.local.borrow_and_update();
        let remote = self.remote.borrow_and_update();
        let mut held = *local || *remote;
        let mut changed = local.has_changed() || remote.has_changed();
        if let Some(role) = &mut self.role {
            let role = role.borrow_and_update();
            changed |= role.has_changed();
            held = match *role {
                Role::Direct => held,
                Role::Owner => false,
                Role::Suppressed => true,
            };
        }
        (held, changed)
    }

    /// Wait for either side to change. Recheck `is_held` after waking.
    pub async fn changed(&mut self) -> Result<(), watch::error::RecvError> {
        tokio::select! {
            result = self.local.changed() => result,
            result = self.remote.changed() => result,
            result = async {
                match &mut self.role {
                    Some(role) => role.changed().await,
                    None => std::future::pending().await,
                }
            } => result,
        }
    }

    /// Drop buffered data even if hold and resume happened between two ticks.
    pub(super) fn discard_buffered(&mut self) -> bool {
        let (held, changed) = self.snapshot();
        held || changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn either_party_can_keep_the_call_on_hold() {
        let control = HoldControl::new();
        let mut state = control.subscribe();
        assert!(!state.is_held());
        control.remote.send_replace(true);
        state.changed().await.unwrap();
        assert!(state.is_held());
        control.local.send_replace(true);
        control.remote.send_replace(false);
        assert!(state.is_held());
        control.local.send_replace(false);
        state.changed().await.unwrap();
        assert!(!state.is_held());
    }
}
