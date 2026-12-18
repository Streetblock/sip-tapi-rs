//! Conversation lifecycle shared by the console and TAPI adapters.
//!
//! The controller is the sole owner of audio focus. Each dialog has an
//! independent worker, so a ringing call or a pending re-INVITE cannot stop
//! the other call's RTP clock, cancellation, or BYE handling.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use futures_util::{StreamExt, stream::FuturesUnordered};
use rsipstack::sip::Uri;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::config::Config;
use crate::media::{Conference, Media};
use crate::sip::{MAX_CALLS, OfferedCall, SipClient};

mod conference;
#[cfg(test)]
mod tests;
mod worker;

// Keep the TAPI provider's wire ID ranges and the console's separate range.
pub(crate) const INCOMING_ID: u32 = 1 << 31;
const FIRST_LOCAL_ID: u32 = INCOMING_ID - 1;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Command {
    Dial {
        id: u32,
        number: String,
    },
    Answer {
        id: u32,
    },
    Drop {
        id: u32,
    },
    Hold {
        id: u32,
    },
    Resume {
        id: u32,
    },
    /// Put the connected call on hold and retrieve the held call with this ID.
    Swap {
        id: u32,
    },
    /// Locally bridge the connected call and the held call, in either order.
    Conference {
        id: u32,
        other: u32,
    },
    /// End the bridge, placing this participant on hold.
    Split {
        id: u32,
    },
    /// Transfer the specified dialog to a number in the registered SIP domain.
    BlindTransfer {
        id: u32,
        number: String,
    },
    /// Transfer the original party to an established consultation dialog.
    CompleteTransfer {
        id: u32,
        consultation: u32,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum State {
    Dialing,
    Ringback,
    Offering,
    Connected,
    Held,
    Conferenced,
    Disconnected,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Event {
    pub id: u32,
    pub state: State,
    pub number: String,
}

/// Shortcuts select the only applicable call. Address a specific call when
/// there are multiple candidates (e.g. two simultaneous incoming offers).
#[derive(Debug, Eq, PartialEq)]
pub enum LocalCommand {
    Dial(String),
    Answer,
    Hangup,
    Hold,
    Resume,
    Swap,
    Conference,
    HangupConference,
    BlindTransfer(String),
    Calls,
    Addressed(Command),
    Dtmf(String),
    Quit,
}

pub enum Notification {
    GuestReady,
    State(Event),
    Calls(Vec<Event>),
    IncomingOfferEnded {
        id: u32,
        elapsed: Duration,
        reason: String,
    },
    CallError {
        id: u32,
        error: anyhow::Error,
    },
    ControlError(anyhow::Error),
    Transferred {
        id: u32,
        consultation: Option<u32>,
    },
    DtmfQueued,
    DtmfReceived {
        id: u32,
        digit: char,
    },
}

/// Only the adapter needs an acknowledgement in addition to call events.
/// A reply belongs to a single pipe connection and cannot reach a new client.
pub(crate) enum Request {
    Control {
        command: Command,
        reply: Option<oneshot::Sender<bool>>,
    },
    #[cfg(any(windows, test))]
    Snapshot(oneshot::Sender<(Vec<Event>, broadcast::Receiver<Event>)>),
}

enum Commands {
    Direct(mpsc::Receiver<Command>),
    Adapter(mpsc::Receiver<Request>),
}

impl Commands {
    async fn recv(&mut self) -> Option<Request> {
        match self {
            Self::Direct(queue) => queue.recv().await.map(|command| Request::Control {
                command,
                reply: None,
            }),
            Self::Adapter(queue) => queue.recv().await,
        }
    }
}

pub struct CallService {
    addressed: Commands,
    local: mpsc::Receiver<LocalCommand>,
    events: broadcast::Sender<Event>,
    stop: CancellationToken,
    single_call: bool,
}

pub fn valid_number(value: &str) -> bool {
    let digits = value.strip_prefix('+').unwrap_or(value);
    (3..=20).contains(&digits.len()) && digits.bytes().all(|byte| byte.is_ascii_digit())
}

impl CallService {
    pub fn new(
        addressed: mpsc::Receiver<Command>,
        local: mpsc::Receiver<LocalCommand>,
        events: broadcast::Sender<Event>,
        stop: CancellationToken,
    ) -> Self {
        Self::from_commands(Commands::Direct(addressed), local, events, stop)
    }

    pub(crate) fn with_adapter(
        addressed: mpsc::Receiver<Request>,
        local: mpsc::Receiver<LocalCommand>,
        events: broadcast::Sender<Event>,
        stop: CancellationToken,
    ) -> Self {
        Self::from_commands(Commands::Adapter(addressed), local, events, stop)
    }

    fn from_commands(
        addressed: Commands,
        local: mpsc::Receiver<LocalCommand>,
        events: broadcast::Sender<Event>,
        stop: CancellationToken,
    ) -> Self {
        Self {
            addressed,
            local,
            events,
            stop,
            single_call: false,
        }
    }

    /// Retain SIP 486 for controllers that cannot surface a waiting call.
    pub fn single_call(mut self) -> Self {
        self.single_call = true;
        self
    }

    /// Open the application's media endpoints once per connected dialog.
    /// The returned driver keeps running on hold, with its media gated.
    /// For local conferences use Media::open_pcm on both calls. A device
    /// driver follows Media::subscribe_device to share a single headset.
    pub async fn run<F>(
        self,
        client: SipClient,
        config: &Config,
        start_audio: impl FnMut(&mut Media) -> Result<F>,
        notify: impl Fn(Notification) + Sync,
    ) -> Result<()>
    where
        F: Future<Output = Result<()>>,
    {
        let result = self
            .serve(&client, config, None, start_audio, &notify)
            .await;
        result.and(client.close().await)
    }

    /// Place one direct guest call without SIP registration.
    pub async fn run_guest<F>(
        self,
        config: &Config,
        destination: &str,
        start_audio: impl FnMut(&mut Media) -> Result<F>,
        notify: impl Fn(Notification) + Sync,
    ) -> Result<()>
    where
        F: Future<Output = Result<()>>,
    {
        let target: Uri = destination.parse().context("invalid guest SIP URI")?;
        let label = target
            .auth
            .map(|auth| auth.user)
            .filter(|user| !user.chars().any(char::is_control))
            .unwrap_or_default();
        let client = tokio::select! {
            biased;
            () = self.stop.cancelled() => return Ok(()),
            client = SipClient::connect_guest(&config.sip) => client?,
        };
        notify(Notification::GuestReady);
        let result = self
            .serve(
                &client,
                config,
                Some((label, destination)),
                start_audio,
                &notify,
            )
            .await;
        result.and(client.close().await)
    }

    async fn serve<F>(
        mut self,
        client: &SipClient,
        config: &Config,
        guest: Option<(String, &str)>,
        start_audio: impl FnMut(&mut Media) -> Result<F>,
        notify: &(dyn Fn(Notification) + Sync),
    ) -> Result<()>
    where
        F: Future<Output = Result<()>>,
    {
        let guest_mode = guest.is_some();
        let dial_host = if guest_mode {
            String::new()
        } else {
            config
                .sip
                .address
                .parse::<Uri>()
                .context("invalid sip.address")?
                .host_with_port
                .to_string()
        };
        let _reserved = (self.single_call && !guest_mode)
            .then(|| client.restrict_to_one_call())
            .transpose()?;
        let mut controller = Controller {
            conference: Conference::default(),
            calls: BTreeMap::new(),
            transition: None,
            reply: None,
            events: self.events,
            notify,
            dial_host,
            limit: if self.single_call || guest_mode {
                1
            } else {
                MAX_CALLS
            },
        };
        let mut incoming = INCOMING_ID;
        let mut local = FIRST_LOCAL_ID;
        let (updates, mut progress) = mpsc::unbounded_channel();
        // Futures are polled locally: CPAL streams can be thread-affine.
        let audio = Mutex::new(start_audio);
        let mut workers = FuturesUnordered::new();
        let mut launch = guest.map(|(label, uri)| {
            controller.insert(FIRST_LOCAL_ID, label, Start::Dial(uri.to_owned()))
        });

        let result = loop {
            if let Some(job) = launch.take() {
                workers.push(job.run(client, config, &audio, notify, &updates));
            }
            let (request, reply) = tokio::select! {
                () = self.stop.cancelled() => break Ok(()),
                Some(req) = self.addressed.recv() => match req {
                    Request::Control { command, reply } => (LocalCommand::Addressed(command), reply),
                    #[cfg(any(windows, test))]
                    Request::Snapshot(reply) => {
                        // Both actions happen on the controller's single writer
                        // before the next request or worker update can run.
                        let _ = reply.send((controller.snapshot(), controller.events.subscribe()));
                        continue;
                    }
                },
                Some(cmd) = self.local.recv() => (cmd, None),
                Some(()) = workers.next(), if !workers.is_empty() => continue,
                Some((id, change)) = progress.recv() => {
                    if guest_mode && let Update::Ended(result) = change {
                        controller.remove(id);
                        break result;
                    }
                    launch = controller.update(id, change);
                    continue;
                }
                offer = client.next_offer(), if !guest_mode => {
                    let offer = match offer {
                        Ok(offer) => offer,
                        Err(err) => break Err(err),
                    };
                    if controller.full() {
                        let _ = offer.reject();
                        continue;
                    }
                    incoming = incoming.wrapping_add(1) | INCOMING_ID;
                    let number = if valid_number(offer.caller()) { offer.caller().to_owned() } else { String::new() };
                    launch = Some(controller.insert(incoming, number, Start::Offer(Box::new(offer))));
                    continue;
                }
            };
            if request == LocalCommand::Quit {
                self.stop.cancel();
                break Ok(());
            }
            match controller.dispatch(request, reply, &mut local) {
                Ok(job) => launch = job,
                Err(err) => notify(Notification::ControlError(err)),
            }
        };

        // Finish each dialog before unregistering, even during a handoff.
        for slot in controller.calls.values() {
            slot.stop.cancel();
        }
        while workers.next().await.is_some() {}
        controller.abort_transition();
        controller.conference.clear();
        while let Some(&id) = controller.calls.keys().next() {
            controller.remove(id);
        }
        result
    }
}

struct Slot {
    event: Event,
    actions: mpsc::Sender<Action>,
    stop: CancellationToken,
}

enum Action {
    Answer,
    SetHeld(bool),
    TransferTarget,
    Transfer(String),
    Dtmf(String),
}

enum Start {
    Dial(String),
    Offer(Box<OfferedCall>),
}

struct Job {
    id: u32,
    conference: Conference,
    start: Start,
    actions: mpsc::Receiver<Action>,
    stop: CancellationToken,
}

enum Update {
    Ringback,
    Connected,
    HoldResult(bool, Result<()>),
    TransferTarget(Result<String>),
    TransferResult(Result<()>),
    Ended(Result<()>),
}

/// A change of focus is serialized. A failed second leg retrieves only a
/// call we held automatically, never one the user had explicitly parked.
#[derive(Debug)]
enum Transition {
    Holding {
        source: u32,
        next: Option<Command>,
    },
    Starting {
        target: u32,
        previous: Option<u32>,
    },
    Joining {
        active: u32,
        held: u32,
    },
    Splitting {
        held: u32,
        other: u32,
    },
    Reholding {
        held: u32,
    },
    Preparing {
        original: u32,
        consultation: u32,
    },
    Transferring {
        original: u32,
        consultation: Option<u32>,
    },
}

struct Controller<'a> {
    conference: Conference,
    calls: BTreeMap<u32, Slot>,
    transition: Option<Transition>,
    reply: Option<oneshot::Sender<bool>>,
    events: broadcast::Sender<Event>,
    notify: &'a (dyn Fn(Notification) + Sync),
    dial_host: String,
    limit: usize,
}

impl Controller<'_> {
    fn pending_dial(&self) -> Option<u32> {
        match &self.transition {
            Some(Transition::Holding {
                next: Some(Command::Dial { id, .. }),
                ..
            }) => Some(*id),
            _ => None,
        }
    }

    fn full(&self) -> bool {
        self.calls.len() + usize::from(self.pending_dial().is_some()) >= self.limit
    }

    fn snapshot(&self) -> Vec<Event> {
        let mut calls: Vec<_> = self.calls.values().map(|s| s.event.clone()).collect();
        // Auto-hold reserves the outgoing ID before its worker starts. A
        // reconnecting provider must not reissue it during that interval.
        if let Some(Transition::Holding {
            next: Some(Command::Dial { id, number }),
            ..
        }) = &self.transition
        {
            calls.push(Event {
                id: *id,
                number: number.clone(),
                state: State::Dialing,
            });
        }
        calls
    }

    fn publish(&self, event: Event) {
        let _ = self.events.send(event.clone());
        (self.notify)(Notification::State(event));
    }

    fn insert(&mut self, id: u32, number: String, start: Start) -> Job {
        let state = match start {
            Start::Dial(_) => State::Dialing,
            Start::Offer(_) => State::Offering,
        };
        let event = Event { id, number, state };
        let (sender, actions) = mpsc::channel(8);
        let stop = CancellationToken::new();
        self.calls.insert(
            id,
            Slot {
                event: event.clone(),
                actions: sender,
                stop: stop.clone(),
            },
        );
        self.publish(event);
        Job {
            id,
            conference: self.conference.clone(),
            start,
            actions,
            stop,
        }
    }

    fn state(&mut self, id: u32, state: State) {
        if let Some(slot) = self.calls.get_mut(&id) {
            slot.event.state = state;
            let event = slot.event.clone();
            self.publish(event);
        }
    }

    fn remove(&mut self, id: u32) {
        if let Some(slot) = self.calls.remove(&id) {
            self.publish(Event {
                state: State::Disconnected,
                ..slot.event
            });
        }
    }

    fn connected(&self) -> Option<u32> {
        self.calls
            .values()
            .find(|s| s.event.state == State::Connected)
            .map(|s| s.event.id)
    }

    fn unique(&self, state: Option<State>) -> Result<u32> {
        let mut matches = self
            .calls
            .values()
            .filter(|s| state.is_none_or(|v| s.event.state == v));
        let id = matches.next().context("No matching call.")?.event.id;
        ensure!(matches.next().is_none(), "Specify a call ID (see 'calls').");
        Ok(id)
    }

    fn dispatch(
        &mut self,
        request: LocalCommand,
        reply: Option<oneshot::Sender<bool>>,
        local: &mut u32,
    ) -> Result<Option<Job>> {
        let immediate = matches!(
            request,
            LocalCommand::Addressed(Command::Dial { .. } | Command::Drop { .. })
        );
        let result = self.request(request, local);
        if let Some(reply) = reply {
            if immediate || result.is_err() {
                let _ = reply.send(result.is_ok());
            } else {
                // All other addressed operations own the serialized transition.
                debug_assert!(self.transition.is_some() && self.reply.is_none());
                self.reply = Some(reply);
            }
        }
        result
    }

    fn complete(&mut self, success: bool) {
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(success);
        }
    }

    fn request(&mut self, request: LocalCommand, local: &mut u32) -> Result<Option<Job>> {
        let cmd = match request {
            LocalCommand::Addressed(cmd) => cmd,
            LocalCommand::Dial(number) => {
                let id = *local;
                *local = if id > INCOMING_ID / 2 {
                    id - 1
                } else {
                    FIRST_LOCAL_ID
                };
                Command::Dial { id, number }
            }
            LocalCommand::Conference => Command::Conference {
                id: self.unique(Some(State::Connected))?,
                other: self.unique(Some(State::Held))?,
            },
            LocalCommand::HangupConference => {
                ensure!(
                    self.calls.len() == 2
                        && self
                            .calls
                            .values()
                            .all(|slot| slot.event.state == State::Conferenced),
                    "No active conference."
                );
                for slot in self.calls.values() {
                    slot.stop.cancel();
                }
                return Ok(None);
            }
            LocalCommand::BlindTransfer(number) => Command::BlindTransfer {
                id: self.unique(Some(State::Connected))?,
                number,
            },
            LocalCommand::Answer => Command::Answer {
                id: self.unique(Some(State::Offering))?,
            },
            LocalCommand::Hold => Command::Hold {
                id: self.unique(Some(State::Connected))?,
            },
            LocalCommand::Resume => Command::Resume {
                id: self.unique(Some(State::Held))?,
            },
            LocalCommand::Swap => Command::Swap {
                id: self.unique(Some(State::Held))?,
            },
            LocalCommand::Hangup => {
                let id = match self.transition {
                    Some(Transition::Starting { target, .. }) => target,
                    Some(Transition::Holding {
                        next:
                            Some(
                                Command::Dial { id, .. }
                                | Command::Answer { id }
                                | Command::Swap { id },
                            ),
                        ..
                    }) => id,
                    _ => self.connected().map_or_else(|| self.unique(None), Ok)?,
                };
                Command::Drop { id }
            }
            LocalCommand::Calls => {
                (self.notify)(Notification::Calls(self.snapshot()));
                return Ok(None);
            }
            LocalCommand::Dtmf(digits) => {
                ensure!(
                    self.transition.is_none(),
                    "Cannot send DTMF while switching calls."
                );
                let id = self.unique(Some(State::Connected))?;
                self.send(id, Action::Dtmf(digits))?;
                return Ok(None);
            }
            LocalCommand::Quit => unreachable!("quit handled by the service"),
        };

        if let Command::Drop { id } = cmd {
            if self.pending_dial() == Some(id)
                && let Some(Transition::Holding { source, next }) = &mut self.transition
            {
                let pending = next.replace(Command::Resume { id: *source });
                self.cancel_dial(pending);
            } else {
                self.calls
                    .get(&id)
                    .context("Unknown call ID.")?
                    .stop
                    .cancel();
            }
            return Ok(None);
        }
        if let Command::Dial { id, number } = &cmd {
            ensure!(
                !self.calls.contains_key(id) && self.pending_dial() != Some(*id),
                "Call ID already in use."
            );
            if self.full()
                || self.transition.is_some()
                || !valid_number(number)
                || *id == 0
                || *id >= INCOMING_ID
            {
                self.cancel_dial(Some(cmd));
                bail!("Invalid dial request or no free call slot.");
            }
        }
        ensure!(
            self.transition.is_none(),
            "A call operation is already in progress."
        );
        let active = self.connected();
        match cmd {
            Command::Conference { id, other } => {
                self.begin_conference(id, other)?;
                return Ok(None);
            }
            Command::Split { id } => {
                self.begin_split(id)?;
                return Ok(None);
            }
            Command::BlindTransfer { id, number } => {
                ensure!(
                    !self.dial_host.is_empty(),
                    "Transfer requires a registered account."
                );
                ensure!(valid_number(&number), "Invalid transfer number.");
                self.established(id)?;
                self.send(
                    id,
                    Action::Transfer(format!("sip:{number}@{}", self.dial_host)),
                )?;
                self.transition = Some(Transition::Transferring {
                    original: id,
                    consultation: None,
                });
                return Ok(None);
            }
            Command::CompleteTransfer { id, consultation } => {
                ensure!(id != consultation, "Choose two different calls.");
                if active == Some(id) {
                    self.expect(id, State::Connected)?;
                    self.expect(consultation, State::Held)?;
                } else {
                    self.expect(id, State::Held)?;
                    self.expect(consultation, State::Connected)?;
                }
                // Read the current dialog identifiers from the consultation
                // worker. Neither the CLI nor TAPI supplies a raw Refer-To URI.
                self.send(consultation, Action::TransferTarget)?;
                self.transition = Some(Transition::Preparing {
                    original: id,
                    consultation,
                });
                return Ok(None);
            }
            Command::Hold { id } => {
                ensure!(active == Some(id), "Hold requires a connected call.");
                self.hold(id, None)?;
                return Ok(None);
            }
            Command::Answer { id } => self.expect(id, State::Offering)?,
            Command::Resume { id } => {
                self.expect(id, State::Held)?;
                ensure!(active.is_none(), "Use swap to switch calls.");
            }
            Command::Swap { id } => {
                self.expect(id, State::Held)?;
                ensure!(active.is_some(), "Use resume to retrieve the held call.");
            }
            Command::Dial { .. } => {}
            Command::Drop { .. } => unreachable!(),
        }
        if let Some(source) = active {
            self.hold(source, Some(cmd))?;
            Ok(None)
        } else {
            self.start(cmd, None)
        }
    }

    fn established(&self, id: u32) -> Result<()> {
        let slot = self.calls.get(&id).context("Unknown call ID.")?;
        ensure!(
            matches!(slot.event.state, State::Connected | State::Held)
                && !slot.stop.is_cancelled()
                && !slot.actions.is_closed(),
            "Transfer requires an established call."
        );
        Ok(())
    }

    fn expect(&self, id: u32, state: State) -> Result<()> {
        let slot = self.calls.get(&id).context("Unknown call ID.")?;
        ensure!(
            slot.event.state == state && !slot.stop.is_cancelled(),
            "Invalid call state."
        );
        Ok(())
    }

    fn send(&self, id: u32, action: Action) -> Result<()> {
        let slot = self.calls.get(&id).context("Unknown call ID.")?;
        ensure!(!slot.stop.is_cancelled(), "Call is ending.");
        slot.actions
            .try_send(action)
            .map_err(|_| anyhow!("Call unavailable or command queue full."))
    }

    fn hold(&mut self, source: u32, next: Option<Command>) -> Result<()> {
        if let Err(error) = self.send(source, Action::SetHeld(true)) {
            self.cancel_dial(next);
            return Err(error);
        }
        self.transition = Some(Transition::Holding { source, next });
        Ok(())
    }

    fn start(&mut self, cmd: Command, previous: Option<u32>) -> Result<Option<Job>> {
        let (target, job) = match cmd {
            Command::Dial { id, number } => {
                let uri = format!("sip:{number}@{}", self.dial_host);
                (id, Some(self.insert(id, number, Start::Dial(uri))))
            }
            Command::Answer { id } => {
                self.send(id, Action::Answer)?;
                (id, None)
            }
            Command::Resume { id } | Command::Swap { id } => {
                self.send(id, Action::SetHeld(false))?;
                (id, None)
            }
            _ => unreachable!("only dial, answer or retrieve can take focus"),
        };
        self.transition = Some(Transition::Starting { target, previous });
        Ok(job)
    }

    fn cancel_dial(&self, cmd: Option<Command>) {
        if let Some(Command::Dial { id, number }) = cmd {
            self.publish(Event {
                id,
                state: State::Disconnected,
                number,
            });
        }
    }

    fn abort_transition(&mut self) {
        self.complete(false);
        if let Some(Transition::Holding { next, .. }) = self.transition.take() {
            self.cancel_dial(next);
        }
    }

    fn restore(&mut self, previous: Option<u32>) {
        if let Some(id) = previous
            && self.calls.contains_key(&id)
            && let Err(error) = self.start(Command::Resume { id }, None)
        {
            (self.notify)(Notification::ControlError(error));
        }
    }

    fn prepared(&mut self, id: u32, target: Result<String>) {
        let Some(Transition::Preparing {
            original,
            consultation,
        }) = self.transition
        else {
            return;
        };
        if consultation != id {
            return;
        }
        let result = target.and_then(|uri| {
            self.established(consultation)?;
            self.send(original, Action::Transfer(uri))
        });
        if let Err(error) = result {
            self.abort_transition();
            (self.notify)(Notification::ControlError(error));
            return;
        }
        self.transition = Some(Transition::Transferring {
            original,
            consultation: Some(consultation),
        });
    }

    fn transferred(&mut self, id: u32, result: Result<()>) {
        let Some(Transition::Transferring {
            original,
            consultation,
        }) = self.transition
        else {
            return;
        };
        if original != id {
            return;
        }
        self.transition = None;
        self.complete(result.is_ok());
        if let Err(error) = result {
            (self.notify)(Notification::ControlError(error));
            if consultation.is_some_and(|id| !self.calls.contains_key(&id))
                && self.connected().is_none()
            {
                self.restore(Some(original));
            }
            return;
        }

        // Only a successful final NOTIFY authorizes us to release the dialogs.
        // A consultation BYE may already have arrived as part of Replaces.
        (self.notify)(Notification::Transferred { id, consultation });
        for id in [Some(original), consultation].into_iter().flatten() {
            if let Some(slot) = self.calls.get(&id) {
                slot.stop.cancel();
            }
        }
    }

    fn update(&mut self, id: u32, change: Update) -> Option<Job> {
        match change {
            Update::Ringback => self.state(id, State::Ringback),
            Update::TransferTarget(target) => self.prepared(id, target),
            Update::TransferResult(result) => self.transferred(id, result),
            Update::HoldResult(held, result) if self.changing_conference() => {
                self.conference_hold_result(id, held, result);
            }
            Update::Connected | Update::HoldResult(false, Ok(())) => {
                self.transition = None;
                self.state(id, State::Connected);
                self.complete(true);
            }
            Update::HoldResult(true, Ok(())) => {
                self.state(id, State::Held);
                if let Some(Transition::Holding {
                    source,
                    next: Some(cmd),
                }) = self.transition.take()
                {
                    let previous = (cmd != Command::Resume { id: source }).then_some(source);
                    match self.start(cmd, previous) {
                        Ok(job) => return job,
                        Err(err) => {
                            self.complete(false);
                            (self.notify)(Notification::ControlError(err));
                            self.restore(previous);
                        }
                    }
                } else {
                    self.complete(true);
                }
            }
            Update::HoldResult(_, Err(error)) => {
                self.complete(false);
                (self.notify)(Notification::ControlError(error));
                if let Some(Transition::Starting { previous, .. }) = self.transition {
                    self.transition = None;
                    self.restore(previous);
                } else {
                    self.abort_transition();
                }
            }
            Update::Ended(result) => {
                if let Err(error) = result {
                    (self.notify)(Notification::CallError { id, error });
                }
                self.remove(id);
                self.conference_leg_ended(id);
                match &mut self.transition {
                    Some(Transition::Preparing {
                        original,
                        consultation,
                    }) if *original == id || *consultation == id => {
                        // The consultation vanished before its Replaces URI
                        // arrived. No REFER will run to restore the held leg.
                        let remaining = if *consultation == id {
                            *original
                        } else {
                            *consultation
                        };
                        self.abort_transition();
                        if self.expect(remaining, State::Held).is_ok() {
                            self.restore(Some(remaining));
                        }
                    }
                    Some(Transition::Transferring { original, .. }) if *original == id => {
                        self.abort_transition()
                    }
                    Some(Transition::Starting { target, previous }) if *target == id => {
                        let rollback = *previous;
                        self.complete(false);
                        self.transition = None;
                        self.restore(rollback);
                    }
                    Some(Transition::Holding { source, .. }) if *source == id => {
                        self.abort_transition()
                    }
                    Some(Transition::Holding { source, next }) if matches!(next.as_ref(), Some(Command::Answer { id: target } | Command::Swap { id: target }) if *target == id) =>
                    {
                        // The caller disappeared while we were holding the first call.
                        *next = Some(Command::Resume { id: *source });
                        self.complete(false);
                    }
                    _ => {}
                }
            }
        }
        None
    }
}
