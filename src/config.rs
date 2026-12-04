use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub sip: SipConfig,
    pub audio_codecs: Option<Vec<AudioCodec>>,
    pub audio_codec: Option<AudioCodec>,
    #[serde(default)]
    pub ice_servers: Vec<IceServerConfig>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum AudioCodec {
    #[default]
    Pcmu,
    Pcma,
    G722,
    Opus,
}

const DEFAULT_CODECS: &[AudioCodec] = &[AudioCodec::Opus, AudioCodec::Pcmu, AudioCodec::Pcma];

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SipConfig {
    #[serde(default)]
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
        config.codec_preferences()?;
        let parent = std::fs::canonicalize(path)?
            .parent()
            .map(Path::to_path_buf)
            .context("configuration has no parent directory")?;
        if let Some(ca) = &mut config.sip.ca_pem {
            *ca = parent.join(&*ca);
        }
        Ok(config)
    }

    pub fn codec_preferences(&self) -> Result<&[AudioCodec]> {
        match (&self.audio_codecs, &self.audio_codec) {
            (Some(_), Some(_)) => anyhow::bail!("set audio_codecs or audio_codec"),
            (Some(codecs), None) => {
                ensure!(!codecs.is_empty(), "audio_codecs must not be empty");
                ensure!(
                    codecs
                        .iter()
                        .enumerate()
                        .all(|(index, codec)| !codecs[..index].contains(codec)),
                    "audio_codecs must not contain duplicates"
                );
                Ok(codecs)
            }
            (None, Some(codec)) => Ok(std::slice::from_ref(codec)),
            (None, None) => Ok(DEFAULT_CODECS),
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn config_with(options: &str) -> Config {
        serde_json::from_str(&format!(
            r#"{{"sip":{{"wss_url":"wss://example.test","address":"sip:phone@example.test"}}{options}}}"#
        ))
        .unwrap()
    }

    #[test]
    fn codec_preferences_default_to_opus_and_keep_legacy_single_codec() {
        assert_eq!(
            config_with("").codec_preferences().unwrap(),
            [AudioCodec::Opus, AudioCodec::Pcmu, AudioCodec::Pcma]
        );
        assert_eq!(
            config_with(r#","audio_codec":"PCMA""#)
                .codec_preferences()
                .unwrap(),
            [AudioCodec::Pcma]
        );
        assert_eq!(
            config_with(r#","audio_codecs":["PCMA","G722","OPUS"]"#)
                .codec_preferences()
                .unwrap(),
            [AudioCodec::Pcma, AudioCodec::G722, AudioCodec::Opus]
        );
    }

    #[test]
    fn codec_preferences_reject_ambiguous_offers() {
        for options in [
            r#","audio_codecs":[]"#,
            r#","audio_codecs":["OPUS","OPUS"]"#,
            r#","audio_codec":"PCMA","audio_codecs":["OPUS"]"#,
        ] {
            assert!(config_with(options).codec_preferences().is_err());
        }
    }
}
