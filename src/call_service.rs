//! Conversation lifecycle shared by the console and TAPI adapters.

use std::future::Future;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use rsipstack::sip::Uri;
use tokio::sync::{broadcast, mpsc};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::config::Config;
use crate::media::{Media, MediaPlayer};
use crate::sip::{Call, OfferedCall, SipClient};

// Keep the TAPI provider's wire ID ranges and the console's separate range.
pub(crate) const INCOMING_ID: u32 = 1 << 31;
const FIRST_LOCAL_ID: u32 = INCOMING_ID - 1;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Command {
    Dial { id: u32, number: String },
    Answer { id: u32 },
    Drop { id: u32 },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum State {
    Dialing,
    Ringback,
    Offering,
    Connected,
    Disconnected,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Event {
    pub id: u32,
    pub state: State,
    pub number: String,
}

/// Requests from a controller that operates on the current call.
pub enum LocalCommand {
    Dial(String),
    Answer,
    Hangup,
    Dtmf(String),
    Quit,
}

/// Status and feedback for the host application.
pub enum Notification {
    GuestReady,
    State(Event),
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
    DtmfQueued,
    /// One completed key press received from the remote party.
    DtmfReceived {
        id: u32,
        digit: char,
    },
}

pub struct CallService {
    controls: Controls,
    events: broadcast::Sender<Event>,
}

struct Controls {
    addressed: mpsc::Receiver<Command>,
    local: mpsc::Receiver<LocalCommand>,
    stop: CancellationToken,
    local_id: u32,
}

enum Input {
    Control(Command),
    Dtmf(String),
}

enum Action {
    Answer,
    EndCall,
}

struct CallEvents<'a> {
    events: &'a broadcast::Sender<Event>,
    notify: &'a (dyn Fn(Notification) + Sync),
    id: u32,
    number: &'a str,
}

pub fn valid_number(value: &str) -> bool {
    let digits = value.strip_prefix('+').unwrap_or(value);
    (3..=20).contains(&digits.len()) && digits.bytes().all(|byte| byte.is_ascii_digit())
}

impl CallService {
    /// Create a service driven by addressed commands and current-call commands.
    /// Use `LocalCommand::Quit` or cancel `stop` to shut it down.
    pub fn new(
        addressed: mpsc::Receiver<Command>,
        local: mpsc::Receiver<LocalCommand>,
        events: broadcast::Sender<Event>,
        stop: CancellationToken,
    ) -> Self {
        Self {
            controls: Controls {
                addressed,
                local,
                stop,
                local_id: FIRST_LOCAL_ID,
            },
            events,
        }
    }

    /// Serve one active call at a time and close the registered SIP client on exit.
    /// The audio factory opens the application's media endpoints and returns an owned task.
    pub async fn run<F>(
        mut self,
        mut client: SipClient,
        config: &Config,
        mut start_audio: impl FnMut(&mut Media) -> Result<F>,
        notify: impl Fn(Notification) + Sync,
    ) -> Result<()>
    where
        F: Future<Output = Result<()>>,
    {
        let result = self
            .run_registered(&mut client, config, &mut start_audio, &notify)
            .await;
        let close = client.close().await;
        result.and(close)
    }

    /// Place one direct guest call without SIP registration.
    pub async fn run_guest<F>(
        mut self,
        config: &Config,
        destination: &str,
        mut start_audio: impl FnMut(&mut Media) -> Result<F>,
        notify: impl Fn(Notification) + Sync,
    ) -> Result<()>
    where
        F: Future<Output = Result<()>>,
    {
        let target: Uri = destination.parse().context("invalid guest SIP URI")?;
        let label = target
            .auth
            .as_ref()
            .map(|auth| auth.user.as_str())
            .filter(|user| !user.chars().any(char::is_control))
            .unwrap_or_default();
        let client = tokio::select! {
            biased;
            () = self.controls.stop.cancelled() => return Ok(()),
            client = SipClient::connect_guest(&config.sip) => client?,
        };
        let call = CallEvents {
            events: &self.events,
            notify: &notify,
            id: FIRST_LOCAL_ID,
            number: label,
        };
        notify(Notification::GuestReady);
        let result = dial(
            &client,
            config,
            destination,
            &mut self.controls,
            &call,
            &mut start_audio,
        )
        .await;
        call.publish(State::Disconnected);
        let close = client.close().await;
        result.and(close)
    }

    async fn run_registered<F>(
        &mut self,
        client: &mut SipClient,
        config: &Config,
        start_audio: &mut impl FnMut(&mut Media) -> Result<F>,
        notify: &(dyn Fn(Notification) + Sync),
    ) -> Result<()>
    where
        F: Future<Output = Result<()>>,
    {
        let address: Uri = config.sip.address.parse().context("invalid sip.address")?;
        let dial_host = address.host_with_port.to_string();
        let mut incoming_id = INCOMING_ID;
        loop {
            tokio::select! {
                command = self.controls.receive(None, notify) => match command {
                    Some(Input::Control(Command::Dial { id, number })) => {
                        let call = CallEvents { events: &self.events, notify, id, number: &number };
                        let result = async {
                            ensure!(valid_number(&number), "invalid dial string");
                            let destination = format!("sip:{number}@{dial_host}");
                            dial(client, config, &destination, &mut self.controls, &call, start_audio).await
                        }.await;
                        call.finish(result);
                    }
                    Some(_) => {}
                    None => return Ok(()),
                },
                offer = client.next_offer() => {
                    let offer = offer?;
                    incoming_id = incoming_id.wrapping_add(1) | INCOMING_ID;
                    let number = offer.caller().to_owned();
                    let number = if valid_number(&number) { number.as_str() } else { "" };
                    let call = CallEvents { events: &self.events, notify, id: incoming_id, number };
                    call.publish(State::Offering);
                    call.finish(handle_offer(offer, config, &mut self.controls, &call, start_audio).await);
                }
            }
        }
    }
}

async fn dial<F: Future<Output = Result<()>>>(
    client: &SipClient,
    config: &Config,
    destination: &str,
    controls: &mut Controls,
    events: &CallEvents<'_>,
    start_audio: &mut impl FnMut(&mut Media) -> Result<F>,
) -> Result<()> {
    events.publish(State::Dialing);
    let setup = async {
        let media = client
            .create_media(&config.ice_servers, config.codec_preferences()?)
            .await?;
        client
            .dial_with_ringback(destination, media, || events.publish(State::Ringback))
            .await
    };
    connect_and_run(setup, controls, events, start_audio).await
}

async fn handle_offer<F: Future<Output = Result<()>>>(
    mut offer: OfferedCall,
    config: &Config,
    controls: &mut Controls,
    call: &CallEvents<'_>,
    start_audio: &mut impl FnMut(&mut Media) -> Result<F>,
) -> Result<()> {
    let started = Instant::now();
    let action = tokio::select! {
        () = offer.ended() => {
            call.offer_ended(started.elapsed(), offer.end_reason());
            return Ok(());
        }
        () = tokio::time::sleep(Duration::from_secs(45)) => {
            call.offer_ended(started.elapsed(), "local ring timeout".into());
            return offer.reject();
        }
        action = controls.for_call(call, None) => action,
    };
    if !matches!(action, Action::Answer) {
        let reason = if controls.stop.is_cancelled() {
            "local client shutdown"
        } else {
            "local hangup requested"
        };
        call.offer_ended(started.elapsed(), reason.into());
        return offer.reject();
    }
    let setup = async move {
        let media = offer
            .create_media(&config.ice_servers, config.codec_preferences()?)
            .await?;
        offer.answer(media).await
    };
    connect_and_run(setup, controls, call, start_audio).await
}

async fn connect_and_run<F: Future<Output = Result<()>>>(
    setup: impl Future<Output = Result<Call>>,
    controls: &mut Controls,
    events: &CallEvents<'_>,
    start_audio: &mut impl FnMut(&mut Media) -> Result<F>,
) -> Result<()> {
    let mut setup = std::pin::pin!(setup);
    let mut call = loop {
        tokio::select! {
            call = &mut setup => break call?,
            action = controls.for_call(events, None) => match action {
                Action::Answer => {}
                Action::EndCall => return Ok(()),
            },
        }
    };

    let result = run_media(&mut call, controls, events, start_audio).await;
    let hangup = call.hangup().await;
    result.and(hangup)
}

async fn run_media<F: Future<Output = Result<()>>>(
    call: &mut Call,
    controls: &mut Controls,
    events: &CallEvents<'_>,
    start_audio: &mut impl FnMut(&mut Media) -> Result<F>,
) -> Result<()> {
    if call.has_ended() {
        return Ok(());
    }
    let player = call.media.player();
    let mut dtmf = call.media.take_dtmf()?;
    let mut audio = std::pin::pin!(start_audio(&mut call.media)?);
    events.publish(State::Connected);

    loop {
        tokio::select! {
            () = call.ended() => return Ok(()),
            result = &mut audio => return result,
            digit = dtmf.recv() => match digit {
                Ok(digit) => (events.notify)(Notification::DtmfReceived { id: events.id, digit }),
                Err(broadcast::error::RecvError::Lagged(count)) => (events.notify)(
                    Notification::ControlError(anyhow!("received DTMF queue lagged by {count} events"))
                ),
                Err(broadcast::error::RecvError::Closed) => return Ok(()),
            },
            action = controls.for_call(events, Some(&player)) => match action {
                Action::Answer => {}
                Action::EndCall => return Ok(()),
            },
        }
    }
}

impl Controls {
    async fn receive(
        &mut self,
        active: Option<u32>,
        notify: &(dyn Fn(Notification) + Sync),
    ) -> Option<Input> {
        loop {
            let request = tokio::select! {
                biased;
                () = self.stop.cancelled() => return None,
                Some(command) = self.addressed.recv() => return Some(Input::Control(command)),
                Some(request) = self.local.recv() => request,
            };
            match request {
                LocalCommand::Dial(number) => {
                    let id = self.local_id;
                    self.local_id = if id > INCOMING_ID / 2 {
                        id - 1
                    } else {
                        FIRST_LOCAL_ID
                    };
                    return Some(Input::Control(Command::Dial { id, number }));
                }
                LocalCommand::Answer => match active {
                    Some(id) => return Some(Input::Control(Command::Answer { id })),
                    None => notify(Notification::ControlError(anyhow!("No pending call."))),
                },
                LocalCommand::Hangup => match active {
                    Some(id) => return Some(Input::Control(Command::Drop { id })),
                    None => notify(Notification::ControlError(anyhow!("No active call."))),
                },
                LocalCommand::Dtmf(digits) => match active {
                    Some(_) => return Some(Input::Dtmf(digits)),
                    None => notify(Notification::ControlError(anyhow!(
                        "DTMF requires a connected call."
                    ))),
                },
                LocalCommand::Quit => {
                    self.stop.cancel();
                    return None;
                }
            }
        }
    }

    async fn for_call(&mut self, call: &CallEvents<'_>, player: Option<&MediaPlayer>) -> Action {
        loop {
            match self.receive(Some(call.id), call.notify).await {
                Some(Input::Control(Command::Answer { id })) if id == call.id => {
                    return Action::Answer;
                }
                Some(Input::Control(Command::Drop { id })) if id == call.id => {
                    return Action::EndCall;
                }
                Some(Input::Control(Command::Dial { id, number })) if id != call.id => {
                    (call.notify)(Notification::ControlError(anyhow!(
                        "A call is already active."
                    )));
                    CallEvents {
                        id,
                        number: &number,
                        ..*call
                    }
                    .publish(State::Disconnected);
                }
                Some(Input::Dtmf(digits)) => {
                    let outcome = match player {
                        Some(player) => match player.queue_dtmf(&digits) {
                            Ok(()) => Notification::DtmfQueued,
                            Err(error) => Notification::ControlError(error.context("DTMF")),
                        },
                        None => {
                            Notification::ControlError(anyhow!("DTMF requires a connected call."))
                        }
                    };
                    (call.notify)(outcome);
                }
                Some(_) => {}
                None => return Action::EndCall,
            }
        }
    }
}

impl CallEvents<'_> {
    fn offer_ended(&self, elapsed: Duration, reason: String) {
        (self.notify)(Notification::IncomingOfferEnded {
            id: self.id,
            elapsed,
            reason,
        });
    }

    fn publish(&self, state: State) {
        let event = Event {
            id: self.id,
            state,
            number: self.number.to_owned(),
        };
        let _ = self.events.send(event.clone());
        (self.notify)(Notification::State(event));
    }

    fn finish(&self, result: Result<()>) {
        if let Err(error) = result {
            (self.notify)(Notification::CallError { id: self.id, error });
        }
        self.publish(State::Disconnected);
    }
}
