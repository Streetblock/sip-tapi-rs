use std::env;
use std::path::PathBuf;

use anyhow::{Context, Result};
use sip_tapi_rs::config::SipConfig;

pub fn default_config_path() -> PathBuf {
    let local = PathBuf::from("config.local.json");
    #[cfg(windows)]
    if matches!(local.try_exists(), Ok(false))
        && let Some(profile) = env::var_os("LOCALAPPDATA")
    {
        let configured = PathBuf::from(profile).join(r"Streetblock\SipTapi\config.local.json");
        if !matches!(configured.try_exists(), Ok(false)) {
            return configured;
        }
    }
    local
}

pub fn password(config: &SipConfig) -> Result<String> {
    #[cfg(not(windows))]
    let _ = config;
    match env::var("SIP_PASSWORD") {
        Ok(password) => Ok(password),
        #[cfg(windows)]
        Err(env::VarError::NotPresent) => sip_tapi_wincred::read_password(&target(config)?)
            .context("cannot read SIP password from Windows Credential Manager")?
            .context("no password for this SIP profile; run Setup-SipTapi.ps1 or set SIP_PASSWORD"),
        Err(error) => Err(error).context("set SIP_PASSWORD"),
    }
}

#[cfg(windows)]
fn target(config: &SipConfig) -> Result<String> {
    use std::fmt::Write;

    // Credential names are case-insensitive in Windows. Hex encodes a digest of
    // the exact account and endpoint data, independently of the config filename.
    let identity = serde_json::to_vec(&(
        &config.address,
        &config.auth_user,
        &config.wss_url,
        &config.registrar,
    ))?;
    let digest = ring::digest::digest(&ring::digest::SHA256, &identity);
    let mut name = String::from("Streetblock/SipTapi/");
    for byte in digest.as_ref() {
        write!(&mut name, "{byte:02x}")?;
    }
    Ok(name)
}

#[cfg(windows)]
pub fn store(config: &SipConfig) -> Result<()> {
    use std::io::{self, IsTerminal, Read};

    use anyhow::ensure;
    use sip_tapi_wincred::MAX_PASSWORD_BYTES;
    use zeroize::Zeroizing;

    let stdin = io::stdin();
    ensure!(
        !stdin.is_terminal(),
        "run Setup-SipTapi.ps1 to enter the password securely"
    );
    let mut password = Zeroizing::new(Vec::new());
    stdin
        .lock()
        .take((MAX_PASSWORD_BYTES + 1) as u64)
        .read_to_end(&mut password)
        .context("cannot read SIP password from the setup process")?;
    let password = std::str::from_utf8(&password).context("SIP password must be UTF-8")?;
    sip_tapi_wincred::write_password(&target(config)?, password)
        .context("cannot save SIP password to Windows Credential Manager")?;
    println!("SIP password saved to Windows Credential Manager.");
    Ok(())
}
