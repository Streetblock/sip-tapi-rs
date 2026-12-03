use std::future::Future;
use std::io::{self, BufRead};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::Parser;
use rsipstack::sip::Uri;
use sip_tapi_rs::config::Config;
use sip_tapi_rs::cti::{self, Command, Event, State, valid_number};
use sip_tapi_rs::headset::Headset;
use sip_tapi_rs::media::{Media, MediaPlayer};
use sip_tapi_rs::sip::{Call, OfferedCall, SipClient};
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

const INCOMING_ID: u32 = 1 << 31;
const FIRST_CONSOLE_ID: u32 = INCOMING_ID - 1;

#[derive(Parser)]
#[command(version, about = "SIP/WSS softphone with Windows TAPI control")]
struct Cli {
    #[arg(short, long, default_value = "config.local.json")]
    config: PathBuf,
    /// Place one direct SIP call as a guest using the configured WSS endpoint.
    #[arg(long, value_name = "SIP_URI")]
    guest: Option<String>,
}

struct Controls {
    tapi: mpsc::Receiver<Command>,
    console: mpsc::Receiver<String>,
    stop: CancellationToken,
    console_id: u32,
}

enum Input {
    Control(Command),
    Dtmf(String),
}

#[derive(Clone, Copy)]
enum Action {
    Answer,
    Hangup,
    Quit,
}

struct CallEvents<'a> {
    events: &'a broadcast::Sender<Event>,
    id: u32,
    number: &'a str,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let config = Config::read(&cli.config)?;
    if let Some(destination) = cli.guest {
        return run_guest(&config, &destination).await;
    }
    let address = config
        .sip
        .address
        .parse::<Uri>()
        .context("invalid sip.address")?;
    let dial_host = address.host_with_port.to_string();
    let password = std::env::var("SIP_PASSWORD").context("set SIP_PASSWORD")?;
    let mut client = SipClient::connect(&config.sip, password, true).await?;
    let (events, _) = broadcast::channel(32);
    let (tapi, commands) = mpsc::channel(16);
    if let Err(error) = cti::spawn(tapi, events.clone()) {
        client.close().await?;
        return Err(error);
    }
    let mut controls = Controls::new(commands);

    println!("SIP registered. Commands: dial NUMBER, answer, hangup, quit, dtmf DIGITS");
    let result = run(&mut client, &config, &dial_host, &mut controls, &events).await;
    let unregister = client.close().await;
    result.and(unregister)
}

async fn run_guest(config: &Config, destination: &str) -> Result<()> {
    let target: Uri = destination.parse().context("invalid guest SIP URI")?;
    let label = target
        .auth
        .as_ref()
        .map(|auth| auth.user.as_str())
        .filter(|user| !user.chars().any(char::is_control))
        .unwrap_or_default();
    let client = SipClient::connect_guest(&config.sip).await?;
    let (_, commands) = mpsc::channel(1);
    let mut controls = Controls::new(commands);
    let (events, _) = broadcast::channel(8);
    let call = CallEvents {
        events: &events,
        id: FIRST_CONSOLE_ID,
        number: label,
    };
    println!("Guest SIP call. Commands: hangup, quit, dtmf DIGITS");
    let result = dial(&client, config, destination, &mut controls, &call).await;
    call.publish(State::Disconnected);
    let close = client.close().await;
    result.and(close)
}

async fn run(
    client: &mut SipClient,
    config: &Config,
    dial_host: &str,
    controls: &mut Controls,
    events: &broadcast::Sender<Event>,
) -> Result<()> {
    let mut incoming_id = INCOMING_ID;
    loop {
        tokio::select! {
            command = controls.receive(None) => match command {
                Some(Input::Control(Command::Dial { id, number })) => {
                    let call = CallEvents { events, id, number: &number };
                    let destination = format!("sip:{number}@{dial_host}");
                    call.finish(dial(client, config, &destination, controls, &call).await);
                }
                Some(_) => {}
                None => return Ok(()),
            },
            offer = client.next_offer() => {
                let offer = offer?;
                incoming_id = incoming_id.wrapping_add(1) | INCOMING_ID;
                let number = offer.caller().to_owned();
                let number = if valid_number(&number) { number.as_str() } else { "" };
                let call = CallEvents { events, id: incoming_id, number };
                call.publish(State::Offering);
                call.finish(handle_offer(offer, config, controls, &call).await);
            }
        }
    }
}

async fn dial(
    client: &SipClient,
    config: &Config,
    destination: &str,
    controls: &mut Controls,
    events: &CallEvents<'_>,
) -> Result<()> {
    events.publish(State::Dialing);
    let setup = async {
        let media = Media::with_codecs(&config.ice_servers, config.codec_preferences()?).await?;
        client
            .dial_with_ringback(destination, media, || events.publish(State::Ringback))
            .await
    };
    connect_and_run(setup, controls, events).await
}

async fn handle_offer(
    mut offer: OfferedCall,
    config: &Config,
    controls: &mut Controls,
    call: &CallEvents<'_>,
) -> Result<()> {
    let action = tokio::select! {
        () = offer.ended() => return Ok(()),
        () = tokio::time::sleep(Duration::from_secs(45)) => return offer.reject(),
        action = controls.for_call(call, None) => action,
    };
    if !matches!(action, Action::Answer) {
        return offer.reject();
    }
    let setup = async move {
        let media = Media::with_codecs(&config.ice_servers, config.codec_preferences()?).await?;
        offer.answer(media).await
    };
    connect_and_run(setup, controls, call).await
}

async fn connect_and_run(
    setup: impl Future<Output = Result<Call>>,
    controls: &mut Controls,
    events: &CallEvents<'_>,
) -> Result<()> {
    let mut setup = std::pin::pin!(setup);
    let mut call = loop {
        tokio::select! {
            call = &mut setup => break call?,
            action = controls.for_call(events, None) => match action {
                Action::Answer => {}
                Action::Hangup | Action::Quit => return Ok(()),
            },
        }
    };

    let result = run_media(&mut call, controls, events).await;
    let hangup = call.hangup().await;
    result.and(hangup)
}

async fn run_media(
    call: &mut Call,
    controls: &mut Controls,
    events: &CallEvents<'_>,
) -> Result<()> {
    if call.has_ended() {
        return Ok(());
    }
    let codec = call.media.audio_codec()?;
    let sample_rate = call.media.pcm_sample_rate()?;
    let mut headset = Headset::open_at(sample_rate)?;
    let microphone = headset
        .take_microphone()
        .context("missing microphone stream")?;
    let speaker = headset.speaker();
    let mut remote = call.media.take_pcm()?;
    let player = call.media.player();
    let mut transmit = std::pin::pin!(player.play_stream(microphone));
    println!("Audio codec {codec:?}, PCM {sample_rate} Hz mono");
    events.publish(State::Connected);

    loop {
        tokio::select! {
            () = call.ended() => return Ok(()),
            result = &mut transmit => {
                result?;
                bail!("microphone stream ended");
            }
            frame = remote.recv() => {
                let frame = frame.context("remote audio stream ended")?;
                if matches!(speaker.try_send(frame), Err(mpsc::error::TrySendError::Closed(_))) {
                    bail!("speaker stream ended");
                }
            }
            action = controls.for_call(events, Some(&player)) => match action {
                Action::Answer => {}
                Action::Hangup | Action::Quit => return Ok(()),
            }
        }
    }
}

impl Controls {
    fn new(tapi: mpsc::Receiver<Command>) -> Self {
        let stop = CancellationToken::new();
        let signal = stop.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                signal.cancel();
            }
        });
        Self {
            tapi,
            console: read_console(),
            stop,
            console_id: FIRST_CONSOLE_ID,
        }
    }

    async fn receive(&mut self, active: Option<u32>) -> Option<Input> {
        loop {
            let line = tokio::select! {
                biased;
                () = self.stop.cancelled() => return None,
                Some(command) = self.tapi.recv() => return Some(Input::Control(command)),
                Some(line) = self.console.recv() => line,
            };
            let mut fields = line.split_whitespace();
            match (fields.next(), fields.next(), fields.next()) {
                (Some("dial"), Some(number), None) if valid_number(number) => {
                    let id = self.console_id;
                    self.console_id = if id > INCOMING_ID / 2 {
                        id - 1
                    } else {
                        FIRST_CONSOLE_ID
                    };
                    return Some(Input::Control(Command::Dial {
                        id,
                        number: number.to_owned(),
                    }));
                }
                (Some("answer"), None, None) => {
                    if let Some(id) = active {
                        return Some(Input::Control(Command::Answer { id }));
                    }
                    eprintln!("No pending call.");
                }
                (Some("hangup"), None, None) => {
                    if let Some(id) = active {
                        return Some(Input::Control(Command::Drop { id }));
                    }
                    eprintln!("No active call.");
                }
                (Some("quit"), None, None) => {
                    self.stop.cancel();
                    return None;
                }
                (Some("dtmf"), Some(digits), None) | (Some(digits), None, None)
                    if valid_dtmf(digits) =>
                {
                    if active.is_some() {
                        return Some(Input::Dtmf(digits.to_owned()));
                    }
                    eprintln!("DTMF requires a connected call.");
                }
                (None, _, _) => {}
                _ => eprintln!("Use dial NUMBER, answer, hangup, quit, or dtmf DIGITS."),
            }
        }
    }

    async fn for_call(&mut self, call: &CallEvents<'_>, player: Option<&MediaPlayer>) -> Action {
        loop {
            match self.receive(Some(call.id)).await {
                Some(Input::Control(Command::Answer { id })) if id == call.id => {
                    return Action::Answer;
                }
                Some(Input::Control(Command::Drop { id })) if id == call.id => {
                    return Action::Hangup;
                }
                Some(Input::Control(Command::Dial { id, number })) if id != call.id => {
                    eprintln!("A call is already active.");
                    CallEvents {
                        events: call.events,
                        id,
                        number: &number,
                    }
                    .publish(State::Disconnected);
                }
                Some(Input::Dtmf(digits)) => match player {
                    Some(player) => match player.queue_dtmf(&digits) {
                        Ok(()) => println!("DTMF queued."),
                        Err(error) => eprintln!("DTMF: {error:#}"),
                    },
                    None => eprintln!("DTMF requires a connected call."),
                },
                Some(_) => {}
                None => return Action::Quit,
            }
        }
    }
}

fn valid_dtmf(digits: &str) -> bool {
    (1..=32).contains(&digits.len())
        && digits
            .bytes()
            .all(|digit| matches!(digit, b'0'..=b'9' | b'*' | b'#'))
}

impl CallEvents<'_> {
    fn publish(&self, state: State) {
        let _ = self.events.send(Event {
            id: self.id,
            state,
            number: self.number.to_owned(),
        });
        let number = if self.number.is_empty() {
            "unknown"
        } else {
            self.number
        };
        println!("{} {state:?} {number}", self.id);
    }

    fn finish(&self, result: Result<()>) {
        if let Err(error) = result {
            eprintln!("Call {}: {error:#}", self.id);
        }
        self.publish(State::Disconnected);
    }
}

fn read_console() -> mpsc::Receiver<String> {
    let (sender, receiver) = mpsc::channel(8);
    std::thread::spawn(move || {
        for line in io::stdin().lock().lines().map_while(Result::ok) {
            if sender.blocking_send(line).is_err() {
                break;
            }
        }
    });
    receiver
}
