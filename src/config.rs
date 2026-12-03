use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub sip: SipConfig,
    #[serde(default)]
    pub audio_codec: AudioCodec,
    #[serde(default)]
    pub ice_servers: Vec<IceServerConfig>,
}

#[derive(Debug, Default, Clone, Copy, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum AudioCodec {
    #[default]
    Pcmu,
    Pcma,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SipConfig {
    pub wss_url: String,
    pub address: String,
    pub registrar: Option<String>,
    pub auth_user: Option<String>,
    pub origin: Option<String>,
    pub ca_pem: Option<PathBuf>,
    #[serde(default)]
    pub system_tls: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IceServerConfig {
    pub urls: Vec<String>,
    #[serde(default)]
    pub username: String,
}

impl Config {
    pub fn read(path: &Path) -> Result<Self> {
        let input = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read configuration {}", path.display()))?;
        let mut config: Self = serde_json::from_str(&input).context("invalid configuration")?;
        let parent = std::fs::canonicalize(path)?
            .parent()
            .map(Path::to_path_buf)
            .context("configuration has no parent directory")?;
        if let Some(ca) = &mut config.sip.ca_pem {
            *ca = parent.join(&*ca);
        }
        Ok(config)
    }
}

impl SipConfig {
    pub(crate) fn wss(&self) -> Result<url::Url> {
        let url = url::Url::parse(&self.wss_url).context("invalid sip.wss_url")?;
        ensure!(
            url.scheme() == "wss" && url.host().is_some(),
            "sip.wss_url must use wss://"
        );
        ensure!(
            url.username().is_empty() && url.password().is_none() && url.fragment().is_none(),
            "sip.wss_url cannot contain credentials or a fragment"
        );
        Ok(url)
    }
}
