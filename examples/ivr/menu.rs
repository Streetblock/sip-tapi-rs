use std::time::Duration;

use anyhow::{Result, bail, ensure};
use audio_codec::BoxedResampler;
use sip_tapi_rs::call_service::{CallService, Command, Notification, State};
use sip_tapi_rs::config::Config;
use sip_tapi_rs::media::MediaPlayer;
use sip_tapi_rs::sip::SipClient;
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

use crate::ivr_caller::{CallerRule, allows};

pub struct Prompts {
    welcome: Prompt,
    option_one: Prompt,
}

struct Prompt {
    narrowband: Vec<i16>,
    wideband: Vec<i16>,
}

impl Prompts {
    pub fn new(welcome: (u32, Vec<i16>), option_one: (u32, Vec<i16>)) -> Result<Self> {
        Ok(Self {
            welcome: Prompt::new(welcome)?,
            option_one: Prompt::new(option_one)?,
        })
    }
}

impl Prompt {
    fn new((rate, samples): (u32, Vec<i16>)) -> Result<Self> {
        ensure!(
            rate != 0 && !samples.is_empty(),
            "announcement needs nonempty PCM"
        );
        let convert = |output_rate| -> Result<Vec<i16>> {
            if rate as usize == output_rate {
                return Ok(samples.clone());
            }
            Ok(BoxedResampler::new(rate as usize, output_rate)?.resample(&samples))
        };
        Ok(Self {
            narrowband: convert(8_000)?,
            wideband: convert(16_000)?,
        })
    }

    fn samples(&self, rate: u32) -> Result<&[i16]> {
        match rate {
            8_000 => Ok(&self.narrowband),
            16_000 => Ok(&self.wideband),
            _ => bail!("unsupported IVR PCM rate: {rate} Hz"),
        }
    }
}

/// Answer allowed calls and run a fixed menu using the shared call service.
pub async fn run(
    client: SipClient,
    config: &Config,
    prompts: &Prompts,
    wait: Duration,
    allowed_callers: &[CallerRule],
    stop: CancellationToken,
) -> Result<()> {
    let (commands, addressed) = mpsc::channel(4);
    let (_local_commands, local) = mpsc::channel(1);
    let (events, _) = broadcast::channel(8);
    let (digits, _) = broadcast::channel(32);
    CallService::new(addressed, local, events, stop)
        .run(
            client,
            config,
            |media| {
                let rate = media.pcm_sample_rate()?;
                Ok(play_menu(
                    media.player(),
                    prompts.welcome.samples(rate)?,
                    prompts.option_one.samples(rate)?,
                    digits.subscribe(),
                    wait,
                ))
            },
            |notification| match notification {
                Notification::State(event) if event.state == State::Offering => {
                    let command = if allows(allowed_callers, &event.number) {
                        Command::Answer { id: event.id }
                    } else {
                        Command::Drop { id: event.id }
                    };
                    if let Err(error) = commands.try_send(command) {
                        eprintln!("Could not submit a decision for call {}: {error}", event.id);
                    }
                }
                Notification::DtmfReceived { digit, .. } => {
                    let _ = digits.send(digit);
                }
                Notification::CallError { id, error } => eprintln!("Call {id}: {error:#}"),
                Notification::ControlError(error) => eprintln!("{error:#}"),
                _ => {}
            },
        )
        .await
}

async fn play_menu(
    player: MediaPlayer,
    welcome: &[i16],
    option_one: &[i16],
    mut digits: broadcast::Receiver<char>,
    wait: Duration,
) -> Result<()> {
    let mut announcement = welcome;
    loop {
        let selection = tokio::select! {
            biased;
            selection = wait_for_selection(&mut digits) => Some(selection?),
            played = player.play(announcement) => {
                played?;
                tokio::time::timeout(wait, wait_for_selection(&mut digits))
                    .await
                    .ok()
                    .transpose()?
            }
        };
        match selection {
            Some(MenuAction::PlayOptionOne) => announcement = option_one,
            Some(MenuAction::Hangup) | None => return Ok(()),
        }
    }
}

enum MenuAction {
    PlayOptionOne,
    Hangup,
}

async fn wait_for_selection(digits: &mut broadcast::Receiver<char>) -> Result<MenuAction> {
    loop {
        match digits.recv().await? {
            '1' => return Ok(MenuAction::PlayOptionOne),
            '#' => return Ok(MenuAction::Hangup),
            _ => {}
        }
    }
}
