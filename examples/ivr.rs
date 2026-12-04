use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use sip_tapi_rs::config::Config;
use sip_tapi_rs::sip::SipClient;
use tokio_util::sync::CancellationToken;

#[path = "ivr/caller.rs"]
mod ivr_caller;
#[path = "ivr/menu.rs"]
mod menu;
#[path = "ivr/wav.rs"]
mod wav;

#[derive(Parser)]
#[command(about = "Answer SIP calls with a WAV menu. Press 1 to play an option or # to hang up.")]
struct Cli {
    /// Path to the SIP configuration.
    #[arg(short, long, default_value = "config.local.json")]
    config: PathBuf,
    /// Mono 16-bit PCM WAV to play after answering.
    #[arg(long)]
    welcome_wav: PathBuf,
    /// Mono 16-bit PCM WAV to play when the caller presses 1.
    #[arg(long)]
    option_one_wav: PathBuf,
    /// Seconds to wait for a key after each announcement.
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u64).range(1..))]
    timeout_seconds: u64,
    /// Accept callers matching a number, inclusive range, digit mask (X), or prefix (*).
    /// Repeat to combine rules. Write each rule without spaces.
    #[arg(long, value_name = "RULE")]
    allow_caller: Vec<ivr_caller::CallerRule>,
    /// Use classic SIP/TLS with SRTP and the specified outbound proxy.
    #[arg(long, value_name = "HOST")]
    sip_tls: Option<String>,
    /// Override the classic SIP/TLS port (default 5061).
    #[arg(long, requires = "sip_tls")]
    sip_tls_port: Option<u16>,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let config = Config::read(&cli.config)?;
    let prompts = menu::Prompts::new(
        wav::read_wave(&cli.welcome_wav)?,
        wav::read_wave(&cli.option_one_wav)?,
    )?;

    let password = std::env::var("SIP_PASSWORD").context("set SIP_PASSWORD")?;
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

    let stop = CancellationToken::new();
    let signal = stop.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            signal.cancel();
        }
    });
    println!("SIP registered. Waiting for calls. Press Ctrl+C to stop.");
    menu::run(
        client,
        &config,
        &prompts,
        Duration::from_secs(cli.timeout_seconds),
        &cli.allow_caller,
        stop,
    )
    .await
}
