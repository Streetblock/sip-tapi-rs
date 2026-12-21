//! Direct audio with separate RTP and RTCP sockets. The signaling profile fixes media security.

use std::collections::BTreeSet;
use std::io::{Cursor, ErrorKind};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail, ensure};
use ring::rand::{SecureRandom as _, SystemRandom};
use tokio::net::UdpSocket;
use tokio::time::{Instant, MissedTickBehavior, interval_at};
use tokio_util::sync::CancellationToken;
use webrtc::rtcp::{
    packet::{self, Packet as RtcpPacket},
    receiver_report::ReceiverReport,
    sender_report::SenderReport,
    source_description::{
        SdesType, SourceDescription, SourceDescriptionChunk, SourceDescriptionItem,
    },
};
use webrtc::rtp::extension::abs_send_time_extension::unix2ntp;
use webrtc::sdp::description::{common::ConnectionInformation, session::SessionDescription};
use webrtc::util::marshal::{Marshal, Unmarshal};

use super::{
    AudioNegotiation, AudioPayload, DTMF_8KHZ_PT, PHONE_RATE, RtpPacket, dtmf_event_mask,
    payload_codec, rtpmap, sdp_direction,
};
use crate::config::AudioCodec;
use crate::srtp::{MEDIA_PROFILE, SrtpDescription, SrtpSession};

const MAX_PACKET_SIZE: usize = 1500;
const MAX_SSRC_CANDIDATES: usize = 8;
const REPORT_PERIOD: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ClassicProfile {
    SdesSrtp,
    PlainRtp,
}

impl ClassicProfile {
    fn protocol(self) -> &'static str {
        match self {
            Self::SdesSrtp => MEDIA_PROFILE,
            Self::PlainRtp => "RTP/AVP",
        }
    }
}

pub(super) struct ClassicMedia {
    pub(super) profile: ClassicProfile,
    sockets: Arc<MediaSockets>,
    id: u64,
    ssrc: u32,
    voice: Vec<AudioPayload>,
    negotiation: Mutex<Negotiation>,
}

struct MediaSockets {
    rtp: UdpSocket,
    rtcp: UdpSocket,
    local_rtp: SocketAddr,
    local_rtcp: SocketAddr,
}

enum Negotiation {
    New,
    Offered(Option<SrtpDescription>),
    Complete,
}

pub(super) struct ClassicConnection {
    sockets: Arc<MediaSockets>,
    ssrc: u32,
    cname: bytes::Bytes,
    audio: AudioNegotiation,
    dtmf: Option<(u8, u16)>,
    crypto: Option<Mutex<Protection>>,
    sent: Mutex<Option<SentRtp>>,
}

struct Protection {
    session: SrtpSession,
    remote_rtp: RemoteSource,
    remote_rtcp: RemoteSource,
}

#[derive(Default)]
struct RemoteSource {
    candidates: BTreeSet<u32>,
    authenticated: Option<u32>,
}

struct SentRtp {
    packets: u32,
    octets: u32,
    timestamp: u32,
    sent_at: SystemTime,
}

struct RemoteMedia {
    rtp: SocketAddr,
    rtcp: SocketAddr,
    crypto: Option<SrtpDescription>,
    audio: AudioNegotiation,
    dtmf: Option<(u8, u16)>,
}

impl ClassicMedia {
    pub(super) async fn bind(
        ip: IpAddr,
        codecs: &[AudioCodec],
        profile: ClassicProfile,
    ) -> Result<Self> {
        ensure!(
            is_unicast(ip),
            "classic media needs a local unicast IP address"
        );
        let mut seen = BTreeSet::new();
        let voice: Vec<_> = codecs
            .iter()
            .copied()
            .filter(|codec| matches!(codec, AudioCodec::G722 | AudioCodec::Pcma))
            .map(|codec| AudioPayload {
                codec,
                payload_type: codec.payload_type(),
            })
            .filter(|payload| seen.insert(payload.payload_type))
            .collect();
        ensure!(
            !voice.is_empty(),
            "classic SIP requires G722 or PCMA in the codec preferences"
        );
        let mut random = [0; 12];
        SystemRandom::new()
            .fill(&mut random)
            .map_err(|_| anyhow::anyhow!("could not initialize classic media identifiers"))?;
        Ok(Self {
            profile,
            sockets: Arc::new(MediaSockets::bind(ip).await?),
            id: u64::from_be_bytes(random[..8].try_into()?),
            ssrc: u32::from_be_bytes(random[8..].try_into()?),
            voice,
            negotiation: Mutex::new(Negotiation::New),
        })
    }

    pub(super) fn offer(&self) -> Result<String> {
        let mut state = self
            .negotiation
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        ensure!(
            matches!(*state, Negotiation::New),
            "classic media has already negotiated SDP"
        );
        let crypto = match self.profile {
            ClassicProfile::SdesSrtp => Some(SrtpDescription::offer(1)?),
            ClassicProfile::PlainRtp => None,
        };
        let sdp = self.description(crypto.as_ref(), &self.voice, Some((DTMF_8KHZ_PT, u16::MAX)));
        *state = Negotiation::Offered(crypto);
        Ok(sdp)
    }

    pub(super) async fn answer(&self, sdp: &str) -> Result<(String, Arc<ClassicConnection>)> {
        let remote = self.profile.parse(sdp, &self.voice, false)?;
        {
            let mut state = self
                .negotiation
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            ensure!(
                matches!(*state, Negotiation::New),
                "classic media has already negotiated SDP"
            );
            *state = Negotiation::Complete;
        }
        let (local, protection) = match remote.crypto {
            Some(offer) => {
                let (local, session) = offer.answer_offer()?;
                (Some(local), Some(session))
            }
            None => (None, None),
        };
        let sdp = self.description(
            local.as_ref(),
            std::slice::from_ref(&remote.audio.primary),
            remote.dtmf,
        );
        let connection = self
            .connect(
                remote.rtp,
                remote.rtcp,
                remote.audio,
                remote.dtmf,
                protection,
            )
            .await?;
        Ok((sdp, connection))
    }

    pub(super) async fn apply_answer(&self, sdp: &str) -> Result<Arc<ClassicConnection>> {
        let remote = self.profile.parse(sdp, &self.voice, true)?;
        let offer = {
            let mut state = self
                .negotiation
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            ensure!(
                matches!(*state, Negotiation::Offered(_)),
                "missing classic SDP offer"
            );
            let Negotiation::Offered(offer) = std::mem::replace(&mut *state, Negotiation::Complete)
            else {
                unreachable!("checked classic SDP state")
            };
            offer
        };
        let protection = match (offer, remote.crypto) {
            (Some(offer), Some(answer)) => Some(offer.accept_answer(answer)?),
            (None, None) => None,
            _ => bail!("classic SDP answer changed the media security profile"),
        };
        self.connect(
            remote.rtp,
            remote.rtcp,
            remote.audio,
            remote.dtmf,
            protection,
        )
        .await
    }

    async fn connect(
        &self,
        rtp: SocketAddr,
        rtcp: SocketAddr,
        audio: AudioNegotiation,
        dtmf: Option<(u8, u16)>,
        session: Option<SrtpSession>,
    ) -> Result<Arc<ClassicConnection>> {
        ensure!(
            session.is_some() == (self.profile == ClassicProfile::SdesSrtp),
            "classic media protection does not match the signaling profile"
        );
        let local = self.sockets.local_rtp.ip();
        ensure!(
            rtp.is_ipv4() == local.is_ipv4() && rtcp.is_ipv4() == local.is_ipv4(),
            "classic media peer uses a different IP address family"
        );
        self.sockets
            .rtp
            .connect(rtp)
            .await
            .context("could not connect the RTP socket")?;
        self.sockets
            .rtcp
            .connect(rtcp)
            .await
            .context("could not connect the RTCP socket")?;
        Ok(Arc::new(ClassicConnection {
            sockets: Arc::clone(&self.sockets),
            ssrc: self.ssrc,
            cname: format!("{:016x}@sip-tapi.invalid", self.id).into(),
            audio,
            dtmf,
            crypto: session.map(|session| {
                Mutex::new(Protection {
                    session,
                    remote_rtp: RemoteSource::default(),
                    remote_rtcp: RemoteSource::default(),
                })
            }),
            sent: Mutex::new(None),
        }))
    }

    fn description(
        &self,
        crypto: Option<&SrtpDescription>,
        voice: &[AudioPayload],
        dtmf: Option<(u8, u16)>,
    ) -> String {
        let ip = self.sockets.local_rtp.ip();
        let network = if ip.is_ipv4() { "IP4" } else { "IP6" };
        let rtp = self.sockets.local_rtp.port();
        let rtcp = self.sockets.local_rtcp.port();
        let voice_formats = voice
            .iter()
            .map(|payload| payload.payload_type.to_string())
            .collect::<Vec<_>>()
            .join(" ");
        let dtmf_format = dtmf.map_or_else(String::new, |(payload, _)| format!(" {payload}"));
        let protocol = self.profile.protocol();
        let mut description = format!(
            "v=0\r\no=- {} 0 IN {network} {ip}\r\ns=-\r\nc=IN {network} {ip}\r\nt=0 0\r\n\
             m=audio {rtp} {protocol} {voice_formats}{dtmf_format}\r\n",
            self.id,
        );
        for payload in voice {
            description.push_str(&format!(
                "a=rtpmap:{} {}/{}\r\n",
                payload.payload_type,
                payload.codec.sdp_name(),
                payload.codec.rtp_rate(),
            ));
        }
        description.push_str(&format!("a=rtcp:{rtcp}\r\na=sendrecv\r\na=ptime:20\r\n"));
        if let Some((payload, events)) = dtmf {
            let events = (0..16)
                .filter(|event| events & (1 << event) != 0)
                .map(|event| event.to_string())
                .collect::<Vec<_>>()
                .join(",");
            description.push_str(&format!(
                "a=rtpmap:{payload} telephone-event/8000\r\na=fmtp:{payload} {events}\r\n"
            ));
        }
        if let Some(crypto) = crypto {
            description.push_str("a=crypto:");
            description.push_str(&crypto.attribute_value());
            description.push_str("\r\n");
        }
        description
    }
}

impl MediaSockets {
    async fn bind(ip: IpAddr) -> Result<Self> {
        // Use the conventional adjacent even/odd RTP/RTCP ports, as well as an explicit a=rtcp.
        for _ in 0..64 {
            let rtp = UdpSocket::bind((ip, 0))
                .await
                .context("could not bind a local RTP socket")?;
            let local_rtp = rtp.local_addr()?;
            if !local_rtp.port().is_multiple_of(2) {
                continue;
            }
            let local_rtcp = SocketAddr::new(ip, local_rtp.port() + 1);
            let rtcp = match UdpSocket::bind(local_rtcp).await {
                Ok(rtcp) => rtcp,
                Err(error) if error.kind() == ErrorKind::AddrInUse => continue,
                Err(error) => {
                    return Err(error).context("could not bind the companion RTCP socket");
                }
            };
            return Ok(Self {
                rtp,
                rtcp,
                local_rtp,
                local_rtcp,
            });
        }
        bail!("could not allocate adjacent RTP and RTCP ports")
    }
}

impl ClassicProfile {
    fn parse(self, sdp: &str, local_voice: &[AudioPayload], answer: bool) -> Result<RemoteMedia> {
        // An SDP parser error can include the original serialized (secret) field.
        let description = SessionDescription::unmarshal(&mut Cursor::new(sdp))
            .map_err(|_| anyhow::anyhow!("invalid classic SDP"))?;
        let [audio] = description.media_descriptions.as_slice() else {
            bail!("classic SDP needs exactly one media description");
        };
        let name = &audio.media_name;
        ensure!(
            name.media == "audio"
                && name.port.range.is_none()
                && name.protos.join("/") == self.protocol(),
            "classic SDP requires one {} audio stream",
            self.protocol()
        );
        if self == Self::PlainRtp {
            ensure!(
                !description
                    .attributes
                    .iter()
                    .chain(&audio.attributes)
                    .any(|a| matches!(a.key.as_str(), "crypto" | "fingerprint" | "key-mgmt")),
                "plain RTP does not accept keying material"
            );
        }
        let port = u16::try_from(name.port.value)
            .ok()
            .filter(|port| *port != 0)
            .context("invalid classic RTP port")?;
        let receive: Vec<_> = name
            .formats
            .iter()
            .filter_map(|format| {
                let payload_type = format.parse().ok()?;
                let codec = payload_codec(audio, payload_type)?;
                local_voice
                    .iter()
                    .any(|local| {
                        local.codec == codec && (!answer || local.payload_type == payload_type)
                    })
                    .then_some(AudioPayload {
                        codec,
                        payload_type,
                    })
            })
            .collect();
        let primary = if answer {
            receive.first().copied()
        } else {
            local_voice.iter().find_map(|local| {
                receive
                    .iter()
                    .copied()
                    .find(|peer| peer.codec == local.codec)
            })
        }
        .context("no mutually supported voice codec in the classic SIP SDP")?;
        ensure!(
            !audio.has_attribute("rtcp-mux-only") && !(answer && audio.has_attribute("rtcp-mux")),
            "classic media requires separate RTP and RTCP sockets"
        );
        let direction = audio
            .attributes
            .iter()
            .find_map(sdp_direction)
            .or_else(|| description.attributes.iter().find_map(sdp_direction));
        ensure!(
            direction.is_none_or(|direction| direction == "sendrecv"),
            "classic media requires sendrecv audio"
        );
        ensure!(
            description.encryption_key.is_none() && audio.encryption_key.is_none(),
            "legacy SDP key fields are unsupported"
        );

        let ip = connection_ip(
            audio
                .connection_information
                .as_ref()
                .or(description.connection_information.as_ref()),
        )?;
        let rtp = SocketAddr::new(ip, port);
        let rtcp = match audio.attribute("rtcp") {
            Some(value) => rtcp_endpoint(value.context("missing classic RTCP endpoint")?, ip)?,
            None => SocketAddr::new(
                ip,
                port.checked_add(1).context("invalid companion RTCP port")?,
            ),
        };
        ensure!(
            rtp != rtcp,
            "classic RTP and RTCP endpoints must be distinct"
        );

        let mut attrs = audio
            .attributes
            .iter()
            .filter(|attr| attr.key == "crypto")
            .peekable();
        let mut tags = BTreeSet::new();
        let mut crypto = None;
        while let Some(attr) = attrs.next() {
            ensure!(
                !answer || attrs.peek().is_none(),
                "classic SDP answer needs exactly one crypto attribute"
            );
            let value = attr.value.as_deref().context("missing SDES crypto value")?;
            let tag = value
                .split_ascii_whitespace()
                .next()
                .context("missing SDES tag")?;
            ensure!(tags.insert(tag), "duplicate SDES tag");
            if crypto.is_none()
                && let Ok(parsed) = SrtpDescription::parse(MEDIA_PROFILE, value)
            {
                crypto = Some(parsed);
            }
        }
        let dtmf = name
            .formats
            .iter()
            .filter_map(|pt| pt.parse::<u8>().ok())
            .find_map(|pt| {
                if !(96..=127).contains(&pt) {
                    return None;
                }
                let (encoding, rate, channels) = rtpmap(audio, pt)?;
                if !encoding.eq_ignore_ascii_case("telephone-event")
                    || rate != PHONE_RATE as u32
                    || channels.unwrap_or(1) != 1
                {
                    return None;
                }
                let format = audio
                    .attributes
                    .iter()
                    .filter(|attr| attr.key == "fmtp")
                    .find_map(|attr| {
                        let (payload, value) =
                            attr.value.as_deref()?.split_once(char::is_whitespace)?;
                        (payload.parse::<u8>().ok()? == pt).then_some(value)
                    });
                let mask = dtmf_event_mask(format.unwrap_or_default());
                (mask != 0).then_some((pt, mask))
            });
        ensure!(
            !answer
                || name.formats.iter().all(|format| {
                    format.parse::<u8>().is_ok_and(|pt| {
                        receive.iter().any(|payload| payload.payload_type == pt)
                            || dtmf
                                .is_some_and(|(event_pt, _)| pt == event_pt && pt == DTMF_8KHZ_PT)
                    })
                }),
            "classic SDP answer contains an unoffered payload"
        );
        ensure!(
            self == Self::PlainRtp || crypto.is_some(),
            "classic SDP has no compatible SDES crypto attribute"
        );
        Ok(RemoteMedia {
            rtp,
            rtcp,
            crypto,
            audio: AudioNegotiation {
                primary,
                receive: if answer { receive } else { vec![primary] },
            },
            dtmf,
        })
    }
}

fn connection_ip(info: Option<&ConnectionInformation>) -> Result<IpAddr> {
    let info = info.context("classic SDP needs a connection address")?;
    let address = info
        .address
        .as_ref()
        .context("classic SDP has an empty connection address")?;
    ensure!(
        address.ttl.is_none() && address.range.is_none(),
        "classic SDP needs a unicast connection address"
    );
    parse_ip(&info.network_type, &info.address_type, &address.address)
}

fn rtcp_endpoint(value: &str, rtp_ip: IpAddr) -> Result<SocketAddr> {
    let mut fields = value.split_ascii_whitespace();
    let port = fields
        .next()
        .and_then(|port| port.parse::<u16>().ok())
        .filter(|port| *port != 0)
        .context("invalid classic RTCP port")?;
    let ip = match (fields.next(), fields.next(), fields.next(), fields.next()) {
        (None, None, None, None) => rtp_ip,
        (Some(network), Some(kind), Some(host), None) => parse_ip(network, kind, host)?,
        _ => bail!("invalid classic RTCP address"),
    };
    Ok(SocketAddr::new(ip, port))
}

fn parse_ip(network: &str, family: &str, host: &str) -> Result<IpAddr> {
    let ip: IpAddr = host.parse().context("classic SDP requires an IP address")?;
    let expected_family = if ip.is_ipv4() { "IP4" } else { "IP6" };
    ensure!(
        network == "IN" && family == expected_family && is_unicast(ip),
        "classic SDP requires a valid unicast IP address"
    );
    Ok(ip)
}

fn is_unicast(ip: IpAddr) -> bool {
    !ip.is_unspecified() && !ip.is_multicast() && !matches!(ip, IpAddr::V4(ip) if ip.is_broadcast())
}

impl RemoteSource {
    fn allows(&mut self, ssrc: u32) -> bool {
        // The SRTP library allocates state before authenticating a new SSRC.
        match self.authenticated {
            Some(active) => ssrc == active,
            None if self.candidates.len() < MAX_SSRC_CANDIDATES => {
                self.candidates.insert(ssrc);
                true
            }
            None => self.candidates.contains(&ssrc),
        }
    }
}

impl ClassicConnection {
    pub(super) fn ssrc(&self) -> u32 {
        self.ssrc
    }

    pub(super) fn audio(&self) -> &AudioNegotiation {
        &self.audio
    }

    pub(super) fn dtmf(&self) -> Option<(u8, u16)> {
        self.dtmf
    }

    pub(super) async fn send_rtp(&self, packet: &mut RtpPacket) -> Result<usize> {
        ensure!(
            packet.header.ssrc == self.ssrc,
            "invalid SSRC for the classic RTP sender"
        );
        let mut wire = packet.marshal()?;
        if let Some(crypto) = &self.crypto {
            wire = crypto
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .session
                .protect_rtp(&wire)?;
        }
        let written = self.sockets.rtp.send(&wire).await?;
        let mut sent = self.sent.lock().unwrap_or_else(|error| error.into_inner());
        let (packets, octets) = sent
            .as_ref()
            .map_or((0, 0), |sent| (sent.packets, sent.octets));
        *sent = Some(SentRtp {
            packets: packets.wrapping_add(1),
            octets: octets.wrapping_add(packet.payload.len() as u32),
            timestamp: packet.header.timestamp,
            sent_at: SystemTime::now(),
        });
        Ok(written)
    }

    pub(super) async fn recv_rtp(&self) -> Result<RtpPacket> {
        let mut buffer = [0; MAX_PACKET_SIZE + 1];
        loop {
            let length = self.sockets.rtp.recv(&mut buffer).await?;
            let min_size = if self.crypto.is_some() { 22 } else { 12 };
            if !(min_size..=MAX_PACKET_SIZE).contains(&length) || buffer[0] >> 6 != 2 {
                continue;
            }
            let payload = buffer[1] & 0x7f;
            if !self
                .audio
                .receive
                .iter()
                .any(|voice| voice.payload_type == payload)
                && !self.dtmf.is_some_and(|(pt, _)| pt == payload)
            {
                continue;
            }
            let Some(crypto) = &self.crypto else {
                if let Ok(packet) = RtpPacket::unmarshal(&mut &buffer[..length]) {
                    return Ok(packet);
                }
                continue;
            };
            let ssrc = u32::from_be_bytes(buffer[8..12].try_into()?);
            let mut crypto = crypto.lock().unwrap_or_else(|error| error.into_inner());
            if crypto.remote_rtp.allows(ssrc)
                && let Ok(mut plaintext) = crypto.session.unprotect_rtp(&buffer[..length])
                && let Ok(packet) = RtpPacket::unmarshal(&mut plaintext)
            {
                crypto.remote_rtp.authenticated = Some(ssrc);
                return Ok(packet);
            }
        }
    }

    pub(super) async fn run_rtcp(&self, stop: &CancellationToken) {
        let mut buffer = [0; MAX_PACKET_SIZE + 1];
        let mut reports = interval_at(Instant::now() + REPORT_PERIOD, REPORT_PERIOD);
        reports.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = stop.cancelled() => return,
                _ = reports.tick() => {
                    // RTCP is optional for the local audio loop, and a report failure
                    // must not suppress working RTP on a separately negotiated socket.
                    let _ = self.send_report().await;
                }
                received = self.sockets.rtcp.recv(&mut buffer) => {
                    let Ok(length) = received else { return };
                    self.receive_report(&buffer[..length]);
                }
            }
        }
    }

    async fn send_report(&self) -> Result<()> {
        let cname = SourceDescription {
            chunks: vec![SourceDescriptionChunk {
                source: self.ssrc,
                items: vec![SourceDescriptionItem {
                    sdes_type: SdesType::SdesCname,
                    text: self.cname.clone(),
                }],
            }],
        };
        let report: Box<dyn RtcpPacket + Send + Sync> = match self
            .sent
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
        {
            Some(sent) => {
                let now = SystemTime::now();
                let elapsed = now.duration_since(sent.sent_at).unwrap_or_default();
                Box::new(SenderReport {
                    ssrc: self.ssrc,
                    ntp_time: unix2ntp(now),
                    rtp_time: sent.timestamp.wrapping_add(
                        (elapsed.as_secs_f64() * self.audio.primary.codec.rtp_rate() as f64) as u32,
                    ),
                    packet_count: sent.packets,
                    octet_count: sent.octets,
                    ..Default::default()
                })
            }
            None => Box::new(ReceiverReport {
                ssrc: self.ssrc,
                ..Default::default()
            }),
        };
        let mut wire = packet::marshal(&[report, Box::new(cname)])?;
        if let Some(crypto) = &self.crypto {
            wire = crypto
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .session
                .protect_rtcp(&wire)?;
        }
        self.sockets.rtcp.send(&wire).await?;
        Ok(())
    }

    fn receive_report(&self, packet: &[u8]) {
        // We only track the authenticated SRTCP source. Plain reports are drained.
        let Some(crypto) = &self.crypto else { return };
        if !(22..=MAX_PACKET_SIZE).contains(&packet.len()) || packet[0] >> 6 != 2 {
            return;
        }
        let Ok(ssrc) = packet[4..8].try_into().map(u32::from_be_bytes) else {
            return;
        };
        let mut crypto = crypto.lock().unwrap_or_else(|error| error.into_inner());
        if crypto.remote_rtcp.allows(ssrc) && crypto.session.unprotect_rtcp(packet).is_ok() {
            crypto.remote_rtcp.authenticated = Some(ssrc);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ClassicProfile::{PlainRtp, SdesSrtp};

    #[test]
    fn plain_sdp_is_explicit_and_never_accepts_keying_material() -> Result<()> {
        let voice = [AudioPayload {
            codec: AudioCodec::Pcma,
            payload_type: 8,
        }];
        let sdp = "v=0\r\no=- 1 0 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\n\
                   m=audio 20000 RTP/AVP 8 101\r\na=rtpmap:101 telephone-event/8000\r\n\
                   a=fmtp:101 0-11\r\n";
        let secure = sdp.replace("RTP/AVP", "RTP/SAVP");
        let crypto = SrtpDescription::offer(1)?;
        let mixed = format!("{sdp}a=crypto:{}\r\n", *crypto.attribute_value());
        for answer in [false, true] {
            let remote = PlainRtp.parse(sdp, &voice, answer)?;
            assert_eq!(remote.dtmf, Some((101, 0x0fff)));
            assert!(remote.crypto.is_none());
            assert!(SdesSrtp.parse(sdp, &voice, answer).is_err());
            assert!(SdesSrtp.parse(&secure, &voice, answer).is_err());
            assert!(PlainRtp.parse(&secure, &voice, answer).is_err());
            assert!(PlainRtp.parse(&mixed, &voice, answer).is_err());
            assert!(
                PlainRtp
                    .parse(
                        &sdp.replace("m=audio", "a=fingerprint:sha-256 00\r\nm=audio"),
                        &voice,
                        answer
                    )
                    .is_err()
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn plain_media_exchanges_rtp_dtmf_and_compound_rtcp_on_loopback() -> Result<()> {
        use tokio::time::timeout;
        use webrtc::rtp::header::Header;

        let ip = IpAddr::from([127, 0, 0, 1]);
        let caller = ClassicMedia::bind(ip, &[AudioCodec::Pcma], PlainRtp).await?;
        let callee = ClassicMedia::bind(ip, &[AudioCodec::Pcma], PlainRtp).await?;
        let offer = caller.offer()?;
        let (answer, bob) = callee.answer(&offer).await?;
        let alice = caller.apply_answer(&answer).await?;
        for sdp in [&offer, &answer] {
            assert!(sdp.contains(" RTP/AVP 8 101\r\n"));
            assert!(!sdp.contains("a=crypto:"));
        }

        let limit = Duration::from_secs(2);
        for (sender, receiver, pt, payload) in [
            (&alice, &bob, 8, vec![0xd5; 160]),
            (&bob, &alice, 101, vec![1, 0x80, 0, 160]),
        ] {
            let mut rtp = RtpPacket {
                header: Header {
                    version: 2,
                    payload_type: pt,
                    ssrc: sender.ssrc(),
                    ..Default::default()
                },
                payload: payload.into(),
            };
            assert_eq!(sender.send_rtp(&mut rtp).await?, 12 + rtp.payload.len());
            let received = timeout(limit, receiver.recv_rtp()).await??;
            assert_eq!(received.header.payload_type, pt);
            assert_eq!(received.payload, rtp.payload);

            sender.send_report().await?;
            let mut buffer = [0; MAX_PACKET_SIZE];
            let length = timeout(limit, receiver.sockets.rtcp.recv(&mut buffer)).await??;
            let compound = packet::unmarshal(&mut &buffer[..length])?;
            assert_eq!(compound.len(), 2);
            let report = compound[0].as_any().downcast_ref::<SenderReport>().unwrap();
            assert_eq!(report.ssrc, sender.ssrc());
            assert_eq!(report.packet_count, 1);
            assert_eq!(report.octet_count, rtp.payload.len() as u32);
            assert!(compound[1].as_any().is::<SourceDescription>());
        }
        Ok(())
    }

    #[test]
    fn classic_sdp_requires_secure_audio_and_does_not_remap_answer_payloads() -> Result<()> {
        let voice = [AudioPayload {
            codec: AudioCodec::Pcma,
            payload_type: 8,
        }];
        let crypto = SrtpDescription::offer(1)?;
        let sdp = format!(
            "v=0\r\no=- 1 0 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\n\
             m=audio 20000 RTP/SAVP 8 101\r\na=rtpmap:101 telephone-event/8000\r\n\
             a=fmtp:101 0-11\r\na=crypto:{}\r\n",
            *crypto.attribute_value(),
        );
        let remote = SdesSrtp.parse(&sdp, &voice, true)?;
        assert_eq!(remote.dtmf, Some((101, 0x0fff)));
        assert_eq!(remote.rtcp.port(), 20001);
        assert!(
            SdesSrtp
                .parse(&sdp.replace("RTP/SAVP", "RTP/AVP"), &voice, false)
                .is_err()
        );
        let changed_dtmf = sdp
            .replace(" 8 101\r\n", " 8 98\r\n")
            .replace("a=rtpmap:101 ", "a=rtpmap:98 ")
            .replace("a=fmtp:101 ", "a=fmtp:98 ");
        assert!(SdesSrtp.parse(&changed_dtmf, &voice, false).is_ok());
        assert!(SdesSrtp.parse(&changed_dtmf, &voice, true).is_err());
        Ok(())
    }

    #[test]
    fn classic_sdp_selects_configured_g722_and_checks_its_answer_mapping() -> Result<()> {
        let voice = [
            AudioPayload {
                codec: AudioCodec::G722,
                payload_type: 9,
            },
            AudioPayload {
                codec: AudioCodec::Pcma,
                payload_type: 8,
            },
        ];
        let crypto = SrtpDescription::offer(1)?;
        let sdp = format!(
            "v=0\r\no=- 1 0 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\n\
             m=audio 20000 RTP/SAVP 8 9\r\na=rtpmap:9 G722/8000\r\n\
             a=crypto:{}\r\n",
            *crypto.attribute_value(),
        );
        let incoming = SdesSrtp.parse(&sdp, &voice, false)?.audio;
        assert_eq!(incoming.primary.codec, AudioCodec::G722);
        assert_eq!(incoming.primary.payload_type, 9);
        assert_eq!(incoming.receive.len(), 1);
        let outgoing = SdesSrtp.parse(&sdp, &voice, true)?.audio;
        assert_eq!(outgoing.primary.codec, AudioCodec::Pcma);
        assert_eq!(outgoing.receive[1].codec, AudioCodec::G722);

        let remapped = sdp
            .replace(" 8 9\r\n", " 8 96\r\n")
            .replace("rtpmap:9 ", "rtpmap:96 ");
        let incoming = SdesSrtp.parse(&remapped, &voice, false)?.audio;
        assert_eq!(incoming.primary.payload_type, 96);
        assert!(SdesSrtp.parse(&remapped, &voice, true).is_err());
        assert!(SdesSrtp.parse(&sdp, &voice[1..], true).is_err());
        assert!(
            SdesSrtp
                .parse(&sdp.replace("G722/8000", "G722/16000"), &voice, true)
                .is_err()
        );
        Ok(())
    }
}
