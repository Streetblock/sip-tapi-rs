//! SDES key negotiation and packet protection for classic SIP over TLS.
//!
//! An SDP `crypto` attribute contains the master key. Send SDP carrying this
//! attribute only over authenticated, encrypted signaling and keep it out of logs.

use anyhow::{Context as _, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use bytes::Bytes;
use ring::rand::{SecureRandom as _, SystemRandom};
use subtle::ConstantTimeEq as _;
use webrtc_srtp::context::Context;
use webrtc_srtp::option::{srtcp_replay_protection, srtp_replay_protection};
use webrtc_srtp::protection_profile::ProtectionProfile;
use zeroize::Zeroizing;

pub const MEDIA_PROFILE: &str = "RTP/SAVP";
const SUITE: &str = "AES_CM_128_HMAC_SHA1_80";
const PROFILE: ProtectionProfile = ProtectionProfile::Aes128CmHmacSha1_80;
const MASTER_KEY_LEN: usize = 16;
const KEY_AND_SALT_LEN: usize = MASTER_KEY_LEN + 14;
const INLINE_KEY_LEN: usize = 40;
const MAX_TAG: u32 = 999_999_999;
const REPLAY_WINDOW: usize = 64;
const RTCP_HEADER_AND_SSRC_LEN: usize = 8;
const SRTCP_TRAILER_LEN: usize = 4 + 10;
const SRTCP_ENCRYPTED: u8 = 0x80;

/// A single SDES `crypto` attribute for the `RTP/SAVP` profile.
pub struct SrtpDescription {
    tag: u32,
    key: Zeroizing<[u8; KEY_AND_SALT_LEN]>,
}

impl SrtpDescription {
    /// Create an offer with a fresh master key and salt from the operating system.
    pub fn offer(tag: u32) -> Result<Self> {
        ensure!((1..=MAX_TAG).contains(&tag), "invalid SDES tag");
        let mut key = Zeroizing::new([0; KEY_AND_SALT_LEN]);
        SystemRandom::new()
            .fill(&mut *key)
            .map_err(|_| anyhow::anyhow!("could not generate an SRTP key"))?;
        Ok(Self { tag, key })
    }

    /// Read the value after `a=crypto:` for a peer's secure media section.
    /// This profile supports one inline key with the default lifetime and replay settings.
    pub fn parse(media_profile: &str, attribute_value: &str) -> Result<Self> {
        ensure!(media_profile == MEDIA_PROFILE, "SDES requires RTP/SAVP");
        ensure!(
            !attribute_value
                .bytes()
                .any(|byte| byte.is_ascii_control() && byte != b'\t'),
            "invalid SDES attribute"
        );
        let mut fields = attribute_value.split_ascii_whitespace();
        let tag = fields.next().context("missing SDES tag")?;
        ensure!(
            tag.len() <= 9 && !tag.starts_with('0') && tag.bytes().all(|b| b.is_ascii_digit()),
            "invalid SDES tag"
        );
        let tag = tag.parse()?;
        ensure!(fields.next() == Some(SUITE), "unsupported SDES suite");
        let encoded = fields
            .next()
            .and_then(|field| field.strip_prefix("inline:"))
            .context("SDES requires an inline master key")?;
        ensure!(
            fields.next().is_none(),
            "unsupported SDES session parameters"
        );
        ensure!(encoded.len() == INLINE_KEY_LEN, "invalid SDES inline key");
        let mut key = Zeroizing::new([0; KEY_AND_SALT_LEN]);
        let decoded = STANDARD
            .decode_slice(encoded, &mut *key)
            .map_err(|_| anyhow::anyhow!("invalid SDES inline key"))?;
        ensure!(decoded == KEY_AND_SALT_LEN, "invalid SDES inline key");
        Ok(Self { tag, key })
    }

    pub fn tag(&self) -> u32 {
        self.tag
    }

    /// Return the confidential value to place after `a=crypto:` in the local SDP.
    pub fn attribute_value(&self) -> Zeroizing<String> {
        let mut value = Zeroizing::new(format!("{} {SUITE} inline:", self.tag));
        STANDARD.encode_string(&*self.key, &mut value);
        value
    }

    /// Answer a peer offer with a fresh send key and its original attribute tag.
    pub fn answer_offer(self) -> Result<(Self, SrtpSession)> {
        let answer = Self::offer(self.tag)?;
        let session = answer.session_with(&self)?;
        Ok((answer, session))
    }

    /// Check the peer's answer against this offer and derive both contexts.
    pub fn accept_answer(self, answer: Self) -> Result<SrtpSession> {
        ensure!(
            self.tag == answer.tag,
            "SDES answer tag differs from the offer"
        );
        self.session_with(&answer)
    }

    fn session_with(&self, peer: &Self) -> Result<SrtpSession> {
        let (send_key, send_salt) = self.key.split_at(MASTER_KEY_LEN);
        let (receive_key, receive_salt) = peer.key.split_at(MASTER_KEY_LEN);
        ensure!(
            !bool::from(send_key.ct_eq(receive_key)),
            "SRTP send and receive master keys must be distinct"
        );
        Ok(SrtpSession {
            tx: Context::new(send_key, send_salt, PROFILE, None, None)?,
            rx: Context::new(
                receive_key,
                receive_salt,
                PROFILE,
                Some(srtp_replay_protection(REPLAY_WINDOW)),
                Some(srtcp_replay_protection(REPLAY_WINDOW)),
            )?,
        })
    }
}

/// Independent transmit and receive contexts for one call's RTP and RTCP traffic.
pub struct SrtpSession {
    tx: Context,
    rx: Context,
}

impl SrtpSession {
    /// Protect an RTP packet with its next per-stream sequence number.
    pub fn protect_rtp(&mut self, packet: &[u8]) -> Result<Bytes> {
        Ok(self.tx.encrypt_rtp(packet)?)
    }

    pub fn unprotect_rtp(&mut self, packet: &[u8]) -> Result<Bytes> {
        Ok(self.rx.decrypt_rtp(packet)?)
    }

    pub fn protect_rtcp(&mut self, packet: &[u8]) -> Result<Bytes> {
        Ok(self.tx.encrypt_rtcp(packet)?)
    }

    pub fn unprotect_rtcp(&mut self, packet: &[u8]) -> Result<Bytes> {
        // Validate length before the SRTP context reads the index. This profile
        // requires the encryption bit on every incoming RTCP packet.
        let index = packet
            .len()
            .checked_sub(SRTCP_TRAILER_LEN)
            .filter(|&offset| offset >= RTCP_HEADER_AND_SSRC_LEN)
            .context("truncated SRTCP packet")?;
        ensure!(
            packet[index] & SRTCP_ENCRYPTED != 0,
            "SRTCP requires encryption"
        );
        Ok(self.rx.decrypt_rtcp(packet)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RTP: &[u8] = &[
        0x80, 8, 0, 1, 0, 0, 0, 160, 1, 2, 3, 4, 10, 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 120,
        130, 140, 150, 160,
    ];
    const RTCP: &[u8] = &[0x80, 201, 0, 1, 1, 2, 3, 4];

    fn pair() -> Result<(SrtpSession, SrtpSession)> {
        let local = SrtpDescription::offer(42)?;
        let remote_offer = SrtpDescription::parse(MEDIA_PROFILE, &local.attribute_value())?;
        let (answer, bob) = remote_offer.answer_offer()?;
        assert_eq!(answer.tag(), 42);
        let remote_answer = SrtpDescription::parse(MEDIA_PROFILE, &answer.attribute_value())?;
        let alice = local.accept_answer(remote_answer)?;
        Ok((alice, bob))
    }

    #[test]
    fn protects_rtp_and_rtcp_in_both_directions() -> Result<()> {
        let (mut alice, mut bob) = pair()?;
        let to_bob = alice.protect_rtp(RTP)?;
        let to_alice = bob.protect_rtp(RTP)?;
        assert_ne!(to_bob, to_alice);
        assert_ne!(&to_bob[..RTP.len()], RTP);
        assert_eq!(bob.unprotect_rtp(&to_bob)?.as_ref(), RTP);
        assert_eq!(alice.unprotect_rtp(&to_alice)?.as_ref(), RTP);

        let to_bob = alice.protect_rtcp(RTCP)?;
        let to_alice = bob.protect_rtcp(RTCP)?;
        assert_ne!(to_bob, to_alice);
        assert_eq!(bob.unprotect_rtcp(&to_bob)?.as_ref(), RTCP);
        assert_eq!(alice.unprotect_rtcp(&to_alice)?.as_ref(), RTCP);
        assert!(alice.unprotect_rtcp(&to_alice).is_err());
        Ok(())
    }

    #[test]
    fn rejects_tampered_and_replayed_packets() -> Result<()> {
        let (mut alice, mut bob) = pair()?;
        let wire = alice.protect_rtp(RTP)?;
        let mut tampered = wire.to_vec();
        *tampered.last_mut().unwrap() ^= 1;
        assert!(bob.unprotect_rtp(&tampered).is_err());
        assert_eq!(bob.unprotect_rtp(&wire)?.as_ref(), RTP);
        assert!(bob.unprotect_rtp(&wire).is_err());

        let wire = alice.protect_rtcp(RTCP)?;
        assert!(
            bob.unprotect_rtcp(&wire[..RTCP_HEADER_AND_SSRC_LEN])
                .is_err()
        );
        let mut tampered = wire.to_vec();
        tampered[RTCP.len()] &= !SRTCP_ENCRYPTED;
        assert!(bob.unprotect_rtcp(&tampered).is_err());
        let mut tampered = wire.to_vec();
        *tampered.last_mut().unwrap() ^= 1;
        assert!(bob.unprotect_rtcp(&tampered).is_err());
        assert_eq!(bob.unprotect_rtcp(&wire)?.as_ref(), RTCP);
        Ok(())
    }

    #[test]
    fn rejects_downgrades_unsupported_crypto_and_mismatched_answers() -> Result<()> {
        let key = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwd";
        let attribute = format!("1 {SUITE} inline:{key}");
        assert!(SrtpDescription::parse("RTP/AVP", &attribute).is_err());
        assert!(SrtpDescription::parse(MEDIA_PROFILE, "").is_err());
        for value in [
            format!("01 {SUITE} inline:{key}"),
            format!("1000000000 {SUITE} inline:{key}"),
            format!("1 AES_CM_128_HMAC_SHA1_32 inline:{key}"),
            format!("1 {SUITE} inline:short"),
            format!("{attribute}|2^20"),
            format!("{attribute} UNENCRYPTED_SRTP"),
            format!("{attribute}\r\na=sendrecv"),
        ] {
            assert!(SrtpDescription::parse(MEDIA_PROFILE, &value).is_err());
        }

        let offer = SrtpDescription::offer(1)?;
        assert!(offer.accept_answer(SrtpDescription::offer(2)?).is_err());
        let offer = SrtpDescription::offer(1)?;
        let reflected_answer = SrtpDescription::parse(MEDIA_PROFILE, &offer.attribute_value())?;
        assert!(offer.accept_answer(reflected_answer).is_err());
        Ok(())
    }
}
