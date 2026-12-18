//! Direction-only renegotiation. Keep the existing ICE/DTLS or SDES/SRTP
//! session alive, including its keys, sequence numbers and replay windows.

use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use ring::rand::{SecureRandom as _, SystemRandom};
use rsipstack::dialog::dialog::{DialogState, DialogStateReceiver, TransactionHandle};
use rsipstack::dialog::invite_dialog::InviteDialog;
use rsipstack::dialog::reinvite::ReinviteOptions;
use rsipstack::sip::{Header, Method, Request, Response, StatusCode};
use rsipstack::transaction::key::TransactionRole;
use tokio::sync::{Mutex, mpsc, watch};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;
use webrtc::sdp::description::{common::Attribute, session::SessionDescription};
use zeroize::Zeroizing;

use super::{Media, SDP_CONTENT_TYPE, SIP_TIMEOUT, sdp_text};

pub(super) struct Hold(Arc<Mutex<Option<Session>>>);

struct Session {
    local: Zeroizing<String>,
    remote: Zeroizing<String>,
    original_offer: Option<Zeroizing<String>>,
    version: u64,
    local_held: bool,
    awaiting_ack: Option<CancellationToken>,
    remote_held: watch::Sender<bool>,
}

impl Hold {
    /// Service the peer's offers even while the application isn't polling
    /// Call::ended. Forward lifecycle events to the original call owner.
    pub(super) fn observe(
        local: &str,
        remote: &str,
        offered: bool,
        remote_held: watch::Sender<bool>,
        mut states: DialogStateReceiver,
        transfers: super::transfer::Transfers,
    ) -> (Self, DialogStateReceiver) {
        // A call that has already negotiated a more complex SDP can still
        // continue, but cannot use this restricted renegotiation path.
        let session = Arc::new(Mutex::new(
            Session::new(local, remote, offered, remote_held).ok(),
        ));
        let hold = Self(session.clone());
        let (sender, receiver) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut confirmed = false;
            loop {
                let state = tokio::select! {
                    () = sender.closed() => return,
                    event = states.recv() => match event {
                        Some(event) => event,
                        None => return,
                    },
                };
                match state {
                    DialogState::Notify(_, request, handle) => {
                        transfers.notify(&request, handle).await;
                    }
                    DialogState::Updated(_, request, handle) => {
                        if request.method == Method::Update && request.body.is_empty() {
                            let _ = handle.reply(StatusCode::OK).await;
                            continue;
                        }
                        let Ok(mut session) = session.try_lock() else {
                            let _ = handle.reply(StatusCode::RequestPending).await;
                            continue;
                        };
                        if let Some(session) = session.as_mut() {
                            session.answer(request, handle).await;
                        } else {
                            let _ = handle.reply(StatusCode::NotAcceptableHere).await;
                        }
                    }
                    DialogState::Confirmed(..) if confirmed => {}
                    other => {
                        confirmed |= other.is_confirmed();
                        if sender.send(other).is_err() {
                            return;
                        }
                    }
                }
            }
        });
        (hold, receiver)
    }

    pub(super) async fn set_held(
        &self,
        dialog: &InviteDialog,
        media: &Media,
        held: bool,
    ) -> Result<()> {
        let mut retried = false;
        loop {
            let mut state = self.0.lock().await;
            let session = state
                .as_mut()
                .context("hold requires a single negotiated audio stream")?;
            if session.local_held == held {
                return Ok(());
            }
            // The peer can issue a command immediately after receiving our 200.
            // Its ACK may still be in transit. Do not start a competing INVITE.
            if let Some(ack) = &session.awaiting_ack {
                timeout(SIP_TIMEOUT, ack.cancelled())
                    .await
                    .context("previous re-INVITE ACK timed out")?;
                session.awaiting_ack = None;
            }
            let offer = session.local_sdp(held)?;
            // Mute before sending the offer. Only unmute once resume succeeds.
            media.set_local_held(true);
            let response = send_offer(dialog, offer)
                .await
                .inspect_err(|_| media.set_local_held(session.local_held))?;
            if response.status_code == StatusCode::RequestPending && !retried {
                // Let the other endpoint's offer through during the retry window.
                // RFC 3261 §14.1 assigns the Call-ID owner the later window.
                drop(state);
                retried = true;
                sleep(retry_delay(dialog.role())).await;
                continue;
            }
            if !(200..300).contains(&u16::from(response.status_code.clone())) {
                media.set_local_held(session.local_held);
                bail!("re-INVITE failed with {}", response.status_code);
            }
            let answer = sdp_text(&response.headers, response.body())
                .and_then(|sdp| session.check_remote(sdp, false))
                .and_then(|direction| {
                    ensure!(
                        !held || direction == "inactive",
                        "expected an inactive answer"
                    );
                    Ok(direction)
                });
            // A 2xx has already been ACKed. Continuing with incompatible media
            // would risk sending audio under the wrong negotiated conditions.
            let direction = match answer {
                Ok(direction) => direction,
                Err(error) => {
                    media.close();
                    let _ = timeout(SIP_TIMEOUT, dialog.hangup()).await;
                    return Err(error.context("incompatible SDP in re-INVITE answer"));
                }
            };
            // An inactive answer to our own hold is not a second, remote hold.
            if !held {
                session.update_remote(direction != "sendrecv");
            }
            session.local_held = held;
            media.set_local_held(held);
            return Ok(());
        }
    }
}

fn retry_delay(role: TransactionRole) -> Duration {
    let mut bytes = [0; 2];
    let _ = SystemRandom::new().fill(&mut bytes);
    let random = u64::from(u16::from_ne_bytes(bytes));
    let ticks = match role {
        TransactionRole::Client => 210 + random % 191,
        TransactionRole::Server => random % 201,
    };
    Duration::from_millis(ticks * 10)
}

async fn send_offer(dialog: &InviteDialog, offer: String) -> Result<Response> {
    let request = dialog.prepare_reinvite(
        Some(vec![Header::ContentType(SDP_CONTENT_TYPE.into())]),
        Some(offer.into_bytes()),
    )?;
    // The stack keeps driving the ACK even when a hangup drops this future.
    let options = ReinviteOptions::default();
    let _cancel = options.cancellation.clone().drop_guard();
    let response = timeout(SIP_TIMEOUT, dialog.send_reinvite(request, options))
        .await
        .context("SIP re-INVITE timed out")??
        .context("no re-INVITE response")?;
    Ok(response)
}

impl Session {
    fn new(
        local: &str,
        remote: &str,
        offered: bool,
        remote_held: watch::Sender<bool>,
    ) -> Result<Self> {
        let (mut local, _) = parse(local)?;
        let (mut remote, direction) = parse(remote)?;
        let version = local.origin.session_version;
        local.origin.session_version = 0;
        remote.origin.session_version = 0;
        let original_offer = (!offered).then(|| Zeroizing::new(remote.marshal()));
        if offered {
            negotiated_offer(&mut local, &remote)?;
        } else {
            negotiated_offer(&mut remote, &local)?;
        }
        let session = Self {
            local: Zeroizing::new(local.marshal()),
            remote: Zeroizing::new(remote.marshal()),
            original_offer,
            version,
            local_held: false,
            awaiting_ack: None,
            remote_held,
        };
        session.update_remote(direction != "sendrecv");
        Ok(session)
    }

    fn local_sdp(&mut self, inactive: bool) -> Result<String> {
        let (mut sdp, _) = parse(&self.local)?;
        self.version = self
            .version
            .checked_add(1)
            .context("SDP version exhausted")?;
        sdp.origin.session_version = self.version;
        let direction = if inactive { "inactive" } else { "sendrecv" };
        sdp.media_descriptions[0]
            .attributes
            .push(Attribute::new(direction.into(), None));
        Ok(sdp.marshal())
    }

    fn check_remote(&self, sdp: &str, is_offer: bool) -> Result<&'static str> {
        let (mut description, direction) = parse(sdp)?;
        description.origin.session_version = 0;
        let normalized = Zeroizing::new(description.marshal());
        ensure!(
            normalized == self.remote
                || (is_offer && self.original_offer.as_ref() == Some(&normalized)),
            "only direction changes are supported"
        );
        Ok(direction)
    }

    async fn answer(&mut self, request: Request, handle: TransactionHandle) {
        let result = sdp_text(&request.headers, request.body())
            .and_then(|sdp| self.check_remote(sdp, true))
            .and_then(|direction| {
                // Both sendonly and recvonly allow an inactive answer. We
                // deliberately send neither microphone audio nor hold music.
                let held = direction != "sendrecv";
                Ok((held, self.local_sdp(held || self.local_held)?))
            });
        let Ok((held, answer)) = result else {
            let _ = handle.reply(StatusCode::NotAcceptableHere).await;
            return;
        };
        if handle
            .respond(
                StatusCode::OK,
                Some(vec![Header::ContentType(SDP_CONTENT_TYPE.into())]),
                Some(answer.into_bytes()),
            )
            .await
            .is_ok()
        {
            if request.method == Method::Invite {
                self.awaiting_ack = Some(handle.finished());
            }
            self.update_remote(held);
        }
    }

    fn update_remote(&self, held: bool) {
        self.remote_held.send_if_modified(|value| {
            let changed = *value != held;
            *value = held;
            changed
        });
    }
}

/// Separate the effective audio direction from the transport and codec SDP.
/// Reject ambiguous directions or multiple streams instead of muting only one.
fn parse(sdp: &str) -> Result<(SessionDescription, &'static str)> {
    // The parser's original error may include SDES key material.
    let mut description = SessionDescription::unmarshal(&mut Cursor::new(sdp))
        .map_err(|_| anyhow::anyhow!("invalid hold SDP"))?;
    let [audio] = description.media_descriptions.as_mut_slice() else {
        bail!("hold requires one audio stream");
    };
    ensure!(
        audio.media_name.media == "audio" && audio.media_name.port.value != 0,
        "inactive audio port"
    );
    let session = take_direction(&mut description.attributes)?;
    let direction = take_direction(&mut audio.attributes)?
        .or(session)
        .unwrap_or("sendrecv");
    Ok((description, direction))
}

fn take_direction(attrs: &mut Vec<Attribute>) -> Result<Option<&'static str>> {
    let mut found = None;
    for (index, attr) in attrs.iter().enumerate() {
        let direction = match attr.key.as_str() {
            "sendrecv" => "sendrecv",
            "sendonly" => "sendonly",
            "recvonly" => "recvonly",
            "inactive" => "inactive",
            _ => continue,
        };
        ensure!(
            attr.value.is_none() && found.is_none(),
            "invalid SDP direction"
        );
        found = Some((index, direction));
    }
    Ok(found.map(|(index, direction)| {
        attrs.remove(index);
        direction
    }))
}

/// When roles reverse, the original offerer may answer only with formats
/// selected by the original answer, and with its established DTLS role.
fn negotiated_offer(offer: &mut SessionDescription, answer: &SessionDescription) -> Result<()> {
    let audio = &mut offer.media_descriptions[0];
    let accepted = &answer.media_descriptions[0];
    let formats = &accepted.media_name.formats;
    ensure!(
        formats
            .iter()
            .all(|pt| audio.media_name.formats.contains(pt)),
        "unknown audio format"
    );
    audio.media_name.formats.clone_from(formats);
    audio.attributes.retain(|attr| {
        !matches!(attr.key.as_str(), "rtpmap" | "fmtp" | "rtcp-fb")
            || attr
                .value
                .as_deref()
                .and_then(|value| value.split_ascii_whitespace().next())
                .is_some_and(|pt| pt == "*" || formats.iter().any(|format| format == pt))
    });
    let role = accepted
        .attributes
        .iter()
        .chain(&answer.attributes)
        .find(|attribute| attribute.key == "setup")
        .and_then(|attribute| attribute.value.as_deref());
    for attr in audio.attributes.iter_mut().chain(&mut offer.attributes) {
        if attr.key == "setup" && attr.value.as_deref() == Some("actpass") {
            attr.value = Some(match role {
                Some("active") => "passive".into(),
                Some("passive") => "active".into(),
                _ => bail!("unknown negotiated DTLS role"),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const OFFER: &str = "v=0\r\no=- 22 17 IN IP4 192.0.2.1\r\ns=-\r\nc=IN IP4 192.0.2.1\r\nt=0 0\r\n\
        m=audio 20000 RTP/SAVP 9 8\r\na=rtpmap:9 G722/8000\r\na=rtpmap:8 PCMA/8000\r\n\
        a=sendrecv\r\na=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:offer\r\n";
    const ANSWER: &str = "v=0\r\no=- 33 0 IN IP4 192.0.2.2\r\ns=-\r\nc=IN IP4 192.0.2.2\r\nt=0 0\r\n\
        m=audio 20002 RTP/SAVP 8\r\na=rtpmap:8 PCMA/8000\r\n\
        a=sendrecv\r\na=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:answer\r\n";

    #[test]
    fn hold_uses_negotiated_codec_and_preserves_each_legs_keys() -> Result<()> {
        let mut caller = Session::new(OFFER, ANSWER, true, watch::Sender::new(false))?;
        let mut callee = Session::new(ANSWER, OFFER, false, watch::Sender::new(false))?;
        for (held, version, direction) in [(true, 18, "inactive"), (false, 19, "sendrecv")] {
            let from_caller = caller.local_sdp(held)?;
            assert!(from_caller.contains(&format!("o=- 22 {version} IN IP4")));
            assert!(from_caller.contains("m=audio 20000 RTP/SAVP 8\r\n"));
            assert!(!from_caller.contains("G722"));
            assert!(from_caller.contains("inline:offer"));
            assert_eq!(callee.check_remote(&from_caller, true)?, direction);
            assert_eq!(callee.check_remote(&from_caller, false)?, direction);
            let from_callee = callee.local_sdp(held)?;
            assert!(from_callee.contains("inline:answer"));
            assert_eq!(caller.check_remote(&from_callee, true)?, direction);
            assert_eq!(caller.check_remote(&from_callee, false)?, direction);
        }
        Ok(())
    }

    #[test]
    fn hold_rejects_transport_key_codec_and_stream_changes() -> Result<()> {
        let session = Session::new(OFFER, ANSWER, true, watch::Sender::new(false))?;
        for changed in [
            ANSWER.replace("20002", "20004"),
            ANSWER.replace("192.0.2.2", "192.0.2.3"),
            ANSWER.replace("RTP/SAVP", "RTP/AVP"),
            ANSWER.replace("inline:answer", "inline:another"),
            ANSWER.replace("PCMA/8000", "G722/8000"),
            ANSWER.replace("a=sendrecv", "a=inactive\r\na=sendonly"),
            format!("{ANSWER}m=video 5000 RTP/SAVP 102\r\n"),
        ] {
            assert!(session.check_remote(&changed, true).is_err());
        }
        Ok(())
    }

    #[test]
    fn media_direction_overrides_session_and_defaults_to_sendrecv() -> Result<()> {
        let session = Session::new(OFFER, ANSWER, true, watch::Sender::new(false))?;
        let implicit = ANSWER.replace("a=sendrecv\r\n", "");
        assert_eq!(session.check_remote(&implicit, true)?, "sendrecv");
        let inherited = implicit.replace("m=audio", "a=sendonly\r\nm=audio");
        assert_eq!(session.check_remote(&inherited, true)?, "sendonly");
        let override_sdp = format!("{inherited}a=recvonly\r\n");
        assert_eq!(session.check_remote(&override_sdp, true)?, "recvonly");
        Ok(())
    }

    #[test]
    fn hold_reuses_the_negotiated_dtls_role_and_fingerprint() -> Result<()> {
        let offer = OFFER.replace("RTP/SAVP", "UDP/TLS/RTP/SAVPF").replace(
            "a=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:offer",
            "a=setup:actpass\r\na=fingerprint:sha-256 AA:BB",
        );
        let answer = ANSWER.replace("RTP/SAVP", "UDP/TLS/RTP/SAVPF").replace(
            "a=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:answer",
            "a=setup:active\r\na=fingerprint:sha-256 CC:DD",
        );
        let mut caller = Session::new(&offer, &answer, true, watch::Sender::new(false))?;
        let callee = Session::new(&answer, &offer, false, watch::Sender::new(false))?;
        let sdp = caller.local_sdp(true)?;
        assert!(sdp.contains("a=setup:passive"));
        assert_eq!(callee.check_remote(&sdp, false)?, "inactive");
        assert!(
            callee
                .check_remote(&sdp.replace("AA:BB", "CC:DD"), true)
                .is_err()
        );
        assert!(
            callee
                .check_remote(&sdp.replace("passive", "active"), true)
                .is_err()
        );
        Ok(())
    }
}
