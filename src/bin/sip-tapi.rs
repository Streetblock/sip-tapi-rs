use std::future::Future;
use std::io::{self, BufRead};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail, ensure};
use clap::{ArgGroup, Parser};
use sip_tapi_rs::call_service::{
    CallService, Command, Event, LocalCommand, Notification, State, valid_number,
};
use sip_tapi_rs::config::{Config, SipConfig};
use sip_tapi_rs::cti;
use sip_tapi_rs::headset::Headset;
use sip_tapi_rs::media::{Media, PcmIo};
use sip_tapi_rs::sip::{
    PlainTransport, SipClient, SipTarget, SipUnavailable, TlsAuth, TlsRegistration,
};
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

#[path = "sip-tapi/credentials.rs"]
mod credentials;

#[derive(Parser)]
#[command(
    version,
    about = "SIP softphone with Windows TAPI control",
    group(ArgGroup::new("classic").args(["sip_tls", "sip_tcp", "sip_udp"]).conflicts_with("guest")),
    group(ArgGroup::new("plain").args(["sip_tcp", "sip_udp"]).requires("allow_plaintext")
        .conflicts_with_all(["line_auth", "check_tls", "sip_tls_port"]))
)]
struct Cli {
    /// Path to the SIP configuration. Windows can also use the configured user profile.
    #[arg(short, long)]
    config: Option<PathBuf>,
    /// Place one direct SIP call as a guest using the configured WSS endpoint.
    #[arg(long, value_name = "SIP_URI", conflicts_with_all = ["allow_plaintext", "sip_port", "sip_tls_port", "check_tls", "line_auth", "dns_srv"])]
    guest: Option<String>,
    /// Use classic SIP/TLS with SRTP and the specified outbound proxy.
    #[arg(long, value_name = "HOST", conflicts_with_all = ["allow_plaintext", "sip_port"])]
    sip_tls: Option<String>,
    /// Use unencrypted SIP over TCP with plain RTP audio.
    #[arg(long, value_name = "HOST")]
    sip_tcp: Option<String>,
    /// Use unencrypted SIP over UDP with plain RTP audio.
    #[arg(long, value_name = "HOST")]
    sip_udp: Option<String>,
    /// Explicitly allow unencrypted signaling and voice on this network.
    #[arg(long, requires = "plain")]
    allow_plaintext: bool,
    /// Override the unencrypted SIP/TCP or SIP/UDP port (default 5060).
    #[arg(long, requires = "plain")]
    sip_port: Option<u16>,
    /// Override the classic SIP/TLS port (default 5061).
    #[arg(long, requires = "sip_tls")]
    sip_tls_port: Option<u16>,
    /// Discover SRV records for the selected transport. TLS verifies the original domain.
    #[arg(long, requires = "classic", conflicts_with_all = ["sip_tls_port", "sip_port"])]
    dns_srv: bool,
    /// Authenticate via the access line. Do not read stored credentials or SIP_PASSWORD.
    #[arg(long, requires = "sip_tls")]
    line_auth: bool,
    /// Verify TLS without sending a SIP request or reading any password.
    #[arg(long, requires = "sip_tls", conflicts_with_all = ["register_only", "line_auth"])]
    check_tls: bool,
    /// Register and immediately remove only this contact. Do not place or accept calls.
    #[arg(long, conflicts_with = "guest")]
    register_only: bool,
    /// Wait for manually answered calls with speaker output only. Disable dialing and CTI.
    #[arg(long, conflicts_with_all = ["guest", "register_only", "check_tls"])]
    receive_only: bool,
    /// Read a UTF-8 SIP password from redirected stdin and save it for this profile.
    #[cfg(windows)]
    #[arg(long, conflicts_with_all = ["guest", "line_auth", "register_only", "check_tls", "receive_only"])]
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
    let mut config = Config::read(&path)?;
    #[cfg(windows)]
    if cli.store_credential {
        // Setup pipes the password into stdin. Never interpret it as a phone number.
        ensure!(
            !config.sip.address.contains('{')
                && config.sip.auth_user.as_deref() != Some("{sip_username}"),
            "storing credentials requires a fixed SIP identity"
        );
        return credentials::store(&config.sip);
    }
    if cli.allow_plaintext {
        eprintln!(
            "Warning: SIP signaling and voice are unencrypted. The proxy identity is not verified."
        );
    }
    if !cli.check_tls && cli.guest.is_none() {
        prompt_identity(&mut config.sip, io::stdin().lock())?;
    }
    let (events, _) = broadcast::channel(32);
    let (commands, addressed) = mpsc::channel(16);
    if let Some(destination) = cli.guest {
        return console_service(addressed, events, false)
            .run_guest(
                &config,
                &destination,
                |media| start_headset(media, false),
                report,
            )
            .await;
    }

    if cli.receive_only {
        // Check the default speaker before registering for a time-sensitive call.
        drop(Headset::playback_only(8000)?);
    }
    let client = match cli.sip_tls.as_deref() {
        Some(host) => {
            let target = if cli.dns_srv {
                SipTarget::Srv { domain: host }
            } else {
                SipTarget::Direct {
                    host,
                    port: cli.sip_tls_port.unwrap_or(5061),
                }
            };
            if cli.check_tls {
                target.check(&config.sip).await?;
                println!("TLS verified for {host}. No SIP request sent.");
                return Ok(());
            }
            let auth = if cli.line_auth {
                TlsAuth::Line
            } else {
                TlsAuth::Password(credentials::password(&config.sip)?)
            };
            if cli.register_only {
                TlsRegistration::probe(&config.sip, target, auth).await?;
                registration_confirmed();
                return Ok(());
            }
            SipClient::connect_tls_with(&config.sip, target, auth, true).await?
        }
        None => {
            let password = credentials::password(&config.sip)?;
            let plain = cli
                .sip_tcp
                .as_deref()
                .map(|host| (host, PlainTransport::Tcp))
                .or_else(|| {
                    cli.sip_udp
                        .as_deref()
                        .map(|host| (host, PlainTransport::Udp))
                });
            let client = if let Some((host, transport)) = plain {
                let target = if cli.dns_srv {
                    SipTarget::Srv { domain: host }
                } else {
                    SipTarget::Direct {
                        host,
                        port: cli.sip_port.unwrap_or(5060),
                    }
                };
                SipClient::connect_plain(
                    &config.sip,
                    target,
                    transport,
                    password,
                    !cli.register_only,
                )
                .await?
            } else {
                SipClient::connect(&config.sip, password, !cli.register_only).await?
            };
            if cli.register_only {
                client.unregister().await?;
                registration_confirmed();
                return Ok(());
            }
            client
        }
    };
    if cli.receive_only {
        drop(commands);
        println!("SIP registered. Waiting for calls. Microphone and dialing disabled.");
        println!("Use answer, hangup, dtmf KEY or quit. Never type a received PIN here.");
    } else if let Err(error) = cti::spawn(commands, events.clone()) {
        client.close().await?;
        return Err(error);
    } else {
        println!("SIP registered. Commands: dial NUMBER, answer, hangup, quit, dtmf DIGITS");
    }

    console_service(addressed, events, cli.receive_only)
        .run(
            client,
            &config,
            |media| start_headset(media, cli.receive_only),
            report,
        )
        .await
}

fn prompt_identity(sip: &mut SipConfig, mut input: impl BufRead) -> Result<()> {
    let mut line = String::new();
    if sip.address.contains("{e164}") {
        eprintln!("Own phone number in international format (+country code and digits):");
        input.read_line(&mut line)?;
        sip.address = number_address(&sip.address, line.trim())?;
    } else if sip.address.contains("{national}") {
        eprintln!("Own phone number including area code and leading 0 (digits only):");
        input.read_line(&mut line)?;
        let number = line.trim();
        ensure!(
            number.starts_with('0') && !number.starts_with("00") && valid_number(number),
            "expected a national number with area code and leading 0"
        );
        sip.address = sip.address.replace("{national}", number);
    }
    if sip.auth_user.as_deref() == Some("{sip_username}") {
        eprintln!("SIP username for this number (SIP_USERNAME):");
        line.clear();
        input.read_line(&mut line)?;
        let user = line.trim();
        ensure!(
            (1..=255).contains(&user.len())
                && user
                    .bytes()
                    .all(|c| c.is_ascii_graphic() && !matches!(c, b'"' | b'\\')),
            "invalid SIP username"
        );
        sip.auth_user = Some(user.to_owned());
    }
    Ok(())
}

fn number_address(template: &str, number: &str) -> Result<String> {
    ensure!(
        number.starts_with('+')
            && !number.starts_with("+0")
            && number.len() <= 16
            && valid_number(number),
        "expected an international phone number with + and up to 15 digits"
    );
    Ok(template.replace("{e164}", number))
}

fn registration_confirmed() {
    println!("REGISTER: 200 OK. Deregistration: 200 OK. No call placed.");
}

fn console_service(
    addressed: mpsc::Receiver<Command>,
    events: broadcast::Sender<Event>,
    receive_only: bool,
) -> CallService {
    let stop = CancellationToken::new();
    let signal = stop.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            signal.cancel();
        }
    });
    CallService::new(addressed, read_console(receive_only), events, stop)
}

fn start_headset(
    media: &mut Media,
    receive_only: bool,
) -> Result<impl Future<Output = Result<()>> + use<>> {
    let codec = media.audio_codec()?;
    let (
        PcmIo {
            sample_rate,
            input,
            mut output,
        },
        transmit,
    ) = media.open_pcm()?;
    let mut headset = if receive_only {
        Headset::playback_only(sample_rate)?
    } else {
        Headset::open_at(sample_rate)?
    };
    let mut microphone = headset.take_microphone();
    let speaker = headset.speaker();
    println!("Audio codec {codec:?}, PCM {sample_rate} Hz mono");

    Ok(async move {
        let _headset = headset;
        let mut transmit = std::pin::pin!(transmit);
        loop {
            tokio::select! {
                result = &mut transmit => return result,
                frame = async {
                    match &mut microphone {
                        Some(mic) => mic.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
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
    })
}

fn report(notification: Notification) {
    match notification {
        Notification::GuestReady => println!("Guest SIP call. Commands: hangup, quit, dtmf DIGITS"),
        Notification::State(Event { id, state, number }) => {
            let number = if number.is_empty() {
                "unknown"
            } else {
                &number
            };
            if state == State::Offering {
                println!(
                    "\x07Incoming call from {number}. Type answer and press Enter to listen, or hangup to decline."
                );
            } else {
                println!("{id} {state:?} {number}");
            }
        }
        Notification::IncomingOfferEnded {
            id,
            elapsed,
            reason,
        } => println!("Call {id}: incoming offer ended after {elapsed:.2?} ({reason})"),
        Notification::CallError { id, error } => eprintln!("Call {id}: {error:#}"),
        Notification::ControlError(error) => eprintln!("{error:#}"),
        Notification::DtmfQueued => println!("DTMF queued."),
        Notification::DtmfReceived { id, .. } => println!("Call {id}: DTMF received."),
    }
}

fn read_console(receive_only: bool) -> mpsc::Receiver<LocalCommand> {
    let (sender, receiver) = mpsc::channel(8);
    std::thread::spawn(move || {
        for line in io::stdin().lock().lines().map_while(Result::ok) {
            if let Some(command) = parse_console(&line, receive_only)
                && sender.blocking_send(command).is_err()
            {
                return;
            }
        }
        if receive_only {
            let _ = sender.blocking_send(LocalCommand::Quit);
        }
    });
    receiver
}

fn parse_console(line: &str, receive_only: bool) -> Option<LocalCommand> {
    let mut fields = line.split_whitespace();
    match (fields.next(), fields.next(), fields.next()) {
        (Some("dial"), Some(number), None) if !receive_only && valid_number(number) => {
            Some(LocalCommand::Dial(number.to_owned()))
        }
        (Some("answer"), None, None) => Some(LocalCommand::Answer),
        (Some("hangup"), None, None) => Some(LocalCommand::Hangup),
        (Some("quit"), None, None) => Some(LocalCommand::Quit),
        (Some("dtmf"), Some(digits), None)
            if valid_dtmf(digits) && (!receive_only || digits.len() == 1) =>
        {
            Some(LocalCommand::Dtmf(digits.to_owned()))
        }
        (Some(digits), None, None) if !receive_only && valid_dtmf(digits) => {
            Some(LocalCommand::Dtmf(digits.to_owned()))
        }
        (None, _, _) => None,
        _ if receive_only => {
            eprintln!("Use answer, hangup, quit, or dtmf followed by a single key.");
            None
        }
        _ => {
            eprintln!("Use dial NUMBER, answer, hangup, quit, or dtmf DIGITS.");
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
    fn line_auth_and_dns_are_explicit_and_never_implicit_fallbacks() {
        let args = ["sip-tapi", "--sip-tls", "example.invalid"];
        let default = Cli::try_parse_from(args).unwrap();
        assert!(!default.line_auth && !default.dns_srv && !default.receive_only);
        for flag in ["--dns-srv", "--line-auth", "--check-tls"] {
            assert!(Cli::try_parse_from(["sip-tapi", flag]).is_err());
        }
        for flags in [
            &["--dns-srv", "--sip-tls-port", "5061"][..],
            &["--allow-plaintext"],
            &["--sip-port", "5060"],
            &["--check-tls", "--register-only"],
            &["--check-tls", "--receive-only"],
            &["--receive-only", "--register-only"],
        ] {
            assert!(
                Cli::try_parse_from(args.into_iter().chain(flags.iter().copied())).is_err(),
                "unexpectedly accepted {flags:?}"
            );
        }
    }

    #[test]
    fn plain_sip_needs_consent_and_cannot_mix_transports() {
        for option in ["--sip-tcp", "--sip-udp"] {
            let args = ["sip-tapi", option, "example.invalid", "--allow-plaintext"];
            assert!(Cli::try_parse_from(&args[..3]).is_err());
            for flag in ["--register-only", "--receive-only", "--dns-srv"] {
                assert!(Cli::try_parse_from(args.into_iter().chain([flag])).is_ok());
            }
            for flags in [
                &["--sip-tls", "example.invalid"][..],
                &["--guest", "sip:guest@example.invalid"],
                &["--line-auth"],
                &["--check-tls"],
                &["--sip-tls-port", "5061"],
                &["--dns-srv", "--sip-port", "5060"],
            ] {
                assert!(
                    Cli::try_parse_from(args.into_iter().chain(flags.iter().copied())).is_err()
                );
            }
        }
        assert!(
            Cli::try_parse_from([
                "sip-tapi",
                "--sip-udp",
                "x",
                "--sip-tcp",
                "y",
                "--allow-plaintext"
            ])
            .is_err()
        );
        assert!(Cli::try_parse_from(["sip-tapi", "--allow-plaintext"]).is_err());
        assert!(Cli::try_parse_from(["sip-tapi", "--sip-port", "5060"]).is_err());
    }

    #[test]
    fn national_account_separates_phone_number_and_digest_username() -> Result<()> {
        let config: Config = serde_json::from_str(include_str!("../../config.dg.example.json"))?;
        let mut sip = config.sip.clone();
        let mut input = &b"030123456\naccount42\nanswer\n"[..];
        prompt_identity(&mut sip, &mut input)?;
        assert_eq!(sip.address, "sip:030123456@dg.voip.dg-w.de");
        assert_eq!(sip.auth_user.as_deref(), Some("account42"));
        assert_eq!(input, b"answer\n");
        for bad in ["+4930123", "004930123", "030 123", "123", "030@bad", ""] {
            assert!(
                prompt_identity(
                    &mut config.sip.clone(),
                    format!("{bad}\naccount42\n").as_bytes()
                )
                .is_err()
            );
        }
        for bad in ["", "a b", "a\"b", "a\\b", "user\rname"] {
            assert!(
                prompt_identity(
                    &mut config.sip.clone(),
                    format!("030123\n{bad}\n").as_bytes()
                )
                .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn number_prompt_accepts_only_international_digits() {
        let template = "sip:{e164}@example.invalid";
        assert_eq!(
            number_address(template, "+4930123").unwrap(),
            "sip:+4930123@example.invalid"
        );
        for invalid in [
            "",
            "+01234",
            "030123",
            "+49 30123",
            "+49123@other",
            "+1234567890123456",
        ] {
            assert!(number_address(template, invalid).is_err());
        }
    }

    #[test]
    fn receive_only_does_not_dial_or_forward_pasted_numbers() {
        for input in ["dial 1234", "123456", "dtmf 123456", "#"] {
            assert!(parse_console(input, true).is_none());
            assert!(parse_console(input, false).is_some());
        }
        assert!(matches!(
            parse_console("answer", true),
            Some(LocalCommand::Answer)
        ));
        assert!(
            matches!(parse_console("dtmf #", true), Some(LocalCommand::Dtmf(key)) if key == "#")
        );
        assert!(matches!(
            parse_console("hangup", true),
            Some(LocalCommand::Hangup)
        ));
        assert!(matches!(
            parse_console("quit", true),
            Some(LocalCommand::Quit)
        ));
    }
}
