use std::future::Future;
use std::io::{self, BufRead, IsTerminal};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::Parser;
use sip_tapi_rs::call_service::{
    CallService, Command, Event, LocalCommand, Notification, State, valid_number,
};
use sip_tapi_rs::config::Config;
use sip_tapi_rs::cti;
use sip_tapi_rs::headset::Headset;
use sip_tapi_rs::media::{Media, PcmIo};
use sip_tapi_rs::sip::{SipClient, SipUnavailable};
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

#[path = "sip-tapi/credentials.rs"]
mod credentials;

#[derive(Parser)]
#[command(version, about = "SIP/WSS softphone with Windows TAPI control")]
struct Cli {
    /// Path to the SIP configuration. Windows can also use the configured user profile.
    #[arg(short, long)]
    config: Option<PathBuf>,
    /// Place one direct SIP call as a guest using the configured WSS endpoint.
    #[arg(long, value_name = "SIP_URI")]
    guest: Option<String>,
    /// Use classic SIP/TLS with SRTP and the specified outbound proxy.
    #[arg(long, value_name = "HOST", conflicts_with = "guest")]
    sip_tls: Option<String>,
    /// Override the classic SIP/TLS port (default 5061).
    #[arg(long, requires = "sip_tls")]
    sip_tls_port: Option<u16>,
    /// Read a UTF-8 SIP password from redirected stdin and save it for this profile.
    #[cfg(windows)]
    #[arg(long, conflicts_with = "guest")]
    store_credential: bool,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {error:?}");
            if cfg!(windows) && error.is::<SipUnavailable>() {
                // The Windows background launcher restarts the client on this status.
                ExitCode::from(75)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

async fn run() -> Result<()> {
    let cli = Cli::parse();
    let path = cli.config.unwrap_or_else(credentials::default_config_path);
    let config = Config::read(&path)?;
    #[cfg(windows)]
    if cli.store_credential {
        return credentials::store(&config.sip);
    }
    let (events, _) = broadcast::channel(32);
    if let Some(destination) = cli.guest {
        return CallService::new(mpsc::channel(1).1, read_console(), events, console_stop())
            .run_guest(&config, &destination, start_headset, report)
            .await;
    }

    let password = credentials::password(&config.sip)?;
    let client = match cli.sip_tls {
        Some(host) => {
            SipClient::connect_tls(
                &config.sip,
                &host,
                cli.sip_tls_port.unwrap_or(5061),
                password,
                true,
            )
            .await?
        }
        None => SipClient::connect(&config.sip, password, true).await?,
    };
    let service = match cti::spawn(read_console(), events, console_stop()) {
        Ok(service) => service,
        Err(error) => {
            client.close().await?;
            return Err(error);
        }
    };
    println!("SIP registered. {COMMANDS}");
    service.run(client, &config, start_headset, report).await
}

fn console_stop() -> CancellationToken {
    let stop = CancellationToken::new();
    let signal = stop.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            signal.cancel();
        }
    });
    stop
}

fn start_headset(media: &mut Media) -> Result<impl Future<Output = Result<()>> + use<>> {
    let codec = media.audio_codec()?;
    let (
        PcmIo {
            sample_rate,
            input,
            mut output,
        },
        transmit,
    ) = media.open_pcm()?;
    let mut hold = media.subscribe_device();
    let mut initial = if hold.is_held() {
        None
    } else {
        Some(Headset::open_at(sample_rate)?)
    };
    println!("Audio codec {codec:?}, PCM {sample_rate} Hz mono");

    Ok(async move {
        let mut transmit = std::pin::pin!(transmit);
        loop {
            if hold.is_held() {
                initial.take();
                tokio::select! {
                    result = &mut transmit => return result,
                    changed = hold.changed() => changed?,
                }
                continue;
            }

            // Never reopen with the previous call's capture/playback buffers.
            let mut headset = match initial.take() {
                Some(headset) => headset,
                None => Headset::open_at(sample_rate)?,
            };
            let mut microphone = headset
                .take_microphone()
                .context("missing microphone stream")?;
            let speaker = headset.speaker();
            output = output.resubscribe();
            loop {
                tokio::select! {
                    biased;
                    changed = hold.changed() => {
                        changed?;
                        break;
                    }
                    result = &mut transmit => return result,
                    frame = microphone.recv() => {
                        let frame = frame.context("microphone stream ended")?;
                        if matches!(input.try_send(frame), Err(mpsc::error::TrySendError::Closed(_))) {
                            bail!("outgoing audio stream ended");
                        }
                    }
                    frame = output.recv() => match frame {
                        Ok(frame) => {
                            if matches!(speaker.try_send(frame.to_vec()), Err(mpsc::error::TrySendError::Closed(_))) {
                                bail!("speaker stream ended");
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(broadcast::error::RecvError::Closed) => return Ok(()),
                    }
                }
            }
        }
    })
}

fn print_call(Event { id, state, number }: Event) {
    let number = if number.is_empty() {
        "unknown"
    } else {
        &number
    };
    println!("{id} {state:?} {number}");
}

fn report(notification: Notification) {
    match notification {
        Notification::GuestReady => println!("Guest SIP call. Commands: hangup, quit, dtmf DIGITS"),
        Notification::State(event) => {
            if event.state == State::Offering && io::stdout().is_terminal() {
                println!(
                    "\x07Incoming call. Use answer {} or hangup {}.",
                    event.id, event.id
                );
            }
            print_call(event);
        }
        Notification::Calls(calls) => {
            if calls.is_empty() {
                println!("No calls.");
            }
            for event in calls {
                print_call(event);
            }
        }
        Notification::IncomingOfferEnded {
            id,
            elapsed,
            reason,
        } => println!("Call {id}: incoming offer ended after {elapsed:.2?} ({reason})"),
        Notification::CallError { id, error } => eprintln!("Call {id}: {error:#}"),
        Notification::ControlError(error) => eprintln!("{error:#}"),
        Notification::Transferred { id, consultation } => match consultation {
            Some(other) => println!("Transfer confirmed for calls {id} and {other}."),
            None => println!("Transfer confirmed for call {id}."),
        },
        Notification::DtmfQueued => println!("DTMF queued."),
        Notification::DtmfReceived { id, .. } => println!("Call {id}: DTMF received."),
    }
}

fn read_console() -> mpsc::Receiver<LocalCommand> {
    let (sender, receiver) = mpsc::channel(8);
    std::thread::spawn(move || {
        for line in io::stdin().lock().lines().map_while(Result::ok) {
            if let Some(command) = parse_console(&line)
                && sender.blocking_send(command).is_err()
            {
                break;
            }
        }
    });
    receiver
}

const COMMANDS: &str = "Commands: calls, dial NUMBER, answer [ID], hold [ID], resume [ID], swap [HELD_ID], conference [ID1 ID2], split ID_TO_HOLD, hangup all, blind NUMBER [ID], complete ORIGINAL_ID CONSULTATION_ID, hangup [ID], dtmf DIGITS, quit";

fn parse_console(line: &str) -> Option<LocalCommand> {
    let mut fields = line.split_whitespace();
    let values = (fields.next(), fields.next(), fields.next());
    if fields.next().is_some() {
        eprintln!("{COMMANDS}");
        return None;
    }
    let id = |text: &str| text.parse::<u32>().ok().filter(|value| *value != 0);
    match values {
        (Some("conference"), None, None) => Some(LocalCommand::Conference),
        (Some("conference"), Some(first), Some(second)) => {
            let (id, other) = (id(first)?, id(second)?);
            (id != other).then_some(LocalCommand::Addressed(Command::Conference { id, other }))
        }
        (Some("split"), Some(call), None) => {
            Some(LocalCommand::Addressed(Command::Split { id: id(call)? }))
        }
        (Some("hangup"), Some("all"), None) => Some(LocalCommand::HangupConference),
        (Some("blind"), Some(number), None) if valid_number(number) => {
            Some(LocalCommand::BlindTransfer(number.to_owned()))
        }
        (Some("blind"), Some(number), Some(call)) if valid_number(number) => {
            Some(LocalCommand::Addressed(Command::BlindTransfer {
                id: id(call)?,
                number: number.to_owned(),
            }))
        }
        (Some("complete"), Some(original), Some(consultation)) => {
            let (id, consultation) = (id(original)?, id(consultation)?);
            (id != consultation).then_some(LocalCommand::Addressed(Command::CompleteTransfer {
                id,
                consultation,
            }))
        }
        (Some("dial"), Some(number), None) if valid_number(number) => {
            Some(LocalCommand::Dial(number.to_owned()))
        }
        (Some("answer"), None, None) => Some(LocalCommand::Answer),
        (Some("hangup"), None, None) => Some(LocalCommand::Hangup),
        (Some("quit"), None, None) => Some(LocalCommand::Quit),
        (Some("calls"), None, None) => Some(LocalCommand::Calls),
        (Some("hold"), None, None) => Some(LocalCommand::Hold),
        (Some("resume"), None, None) => Some(LocalCommand::Resume),
        (Some("swap"), None, None) => Some(LocalCommand::Swap),
        (Some(verb @ ("answer" | "hangup" | "hold" | "resume" | "swap")), Some(value), None) => {
            let Ok(id @ 1..) = value.parse::<u32>() else {
                eprintln!("Use a numeric ID from 'calls'.");
                return None;
            };
            Some(LocalCommand::Addressed(match verb {
                "answer" => Command::Answer { id },
                "hangup" => Command::Drop { id },
                "hold" => Command::Hold { id },
                "resume" => Command::Resume { id },
                "swap" => Command::Swap { id },
                _ => unreachable!(),
            }))
        }
        (Some("dtmf"), Some(digits), None) | (Some(digits), None, None) if valid_dtmf(digits) => {
            Some(LocalCommand::Dtmf(digits.to_owned()))
        }
        (None, _, _) => None,
        _ => {
            eprintln!("{COMMANDS}");
            None
        }
    }
}

fn valid_dtmf(digits: &str) -> bool {
    (1..=32).contains(&digits.len())
        && digits
            .bytes()
            .all(|digit| matches!(digit, b'0'..=b'9' | b'*' | b'#'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conference_commands_are_explicit_about_members_and_the_held_party() {
        assert_eq!(parse_console("conference"), Some(LocalCommand::Conference));
        assert_eq!(
            parse_console("conference 7 11"),
            Some(LocalCommand::Addressed(Command::Conference {
                id: 7,
                other: 11
            }))
        );
        assert_eq!(
            parse_console("split 7"),
            Some(LocalCommand::Addressed(Command::Split { id: 7 }))
        );
        assert_eq!(
            parse_console("hangup all"),
            Some(LocalCommand::HangupConference)
        );
        for invalid in [
            "conference 1",
            "conference 2 2",
            "conference 0 2",
            "conference 1 2 3",
            "split",
            "split 0",
            "split 7 11",
            "hangup all 12",
        ] {
            assert_eq!(parse_console(invalid), None);
        }
    }

    #[test]
    fn console_targets_calls_without_confusing_dtmf_and_ids() {
        assert_eq!(parse_console("calls"), Some(LocalCommand::Calls));
        assert_eq!(parse_console("swap"), Some(LocalCommand::Swap));
        assert_eq!(
            parse_console("hold 7"),
            Some(LocalCommand::Addressed(Command::Hold { id: 7 }))
        );
        assert_eq!(
            parse_console("resume 7"),
            Some(LocalCommand::Addressed(Command::Resume { id: 7 }))
        );
        assert_eq!(
            parse_console("answer 2147483649"),
            Some(LocalCommand::Addressed(Command::Answer { id: 2147483649 }))
        );
        assert_eq!(
            parse_console("hangup 23"),
            Some(LocalCommand::Addressed(Command::Drop { id: 23 }))
        );
        assert_eq!(parse_console("23"), Some(LocalCommand::Dtmf("23".into())));
        assert_eq!(
            parse_console("blind +49123"),
            Some(LocalCommand::BlindTransfer("+49123".into()))
        );
        assert_eq!(
            parse_console("blind 123 7"),
            Some(LocalCommand::Addressed(Command::BlindTransfer {
                id: 7,
                number: "123".into()
            }))
        );
        assert_eq!(
            parse_console("complete 7 9"),
            Some(LocalCommand::Addressed(Command::CompleteTransfer {
                id: 7,
                consultation: 9
            }))
        );
        for invalid in [
            "blind sip:123@example.org",
            "blind 123 0",
            "complete 7 7",
            "complete 7 9 extra",
            "complete 7",
            "hold 0",
            "answer -1",
            "swap 4294967296",
            "hangup 2 3",
            "calls 1",
        ] {
            assert_eq!(parse_console(invalid), None);
        }
    }
}
