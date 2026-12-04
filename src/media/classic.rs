//! One direct PCMA stream over SDES-SRTP with separate RTP and RTCP sockets.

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
    DTMF_8KHZ_PT, PHONE_RATE, RtpPacket, dtmf_event_mask, payload_codec, rtpmap, sdp_direction,
};
use crate::config::AudioCodec;
use crate::srtp::{MEDIA_PROFILE, SrtpDescription, SrtpSession};

const PCMA_PT: u8 = 8;
const MAX_PACKET_SIZE: usize = 1500;
const MAX_SSRC_CANDIDATES: usize = 8;
const REPORT_PERIOD: Duration = Duration::from_secs(5);

pub(super) struct ClassicMedia {
    sockets: Arc<MediaSockets>,
    id: u64,
    ssrc: u32,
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
    Offered(SrtpDescription),
    Complete,
}

pub(super) struct ClassicConnection {
    sockets: Arc<MediaSockets>,
    ssrc: u32,
    cname: bytes::Bytes,
    dtmf: Option<(u8, u16)>,
    crypto: Mutex<Protection>,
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
    crypto: SrtpDescription,
    dtmf: Option<(u8, u16)>,
}

impl ClassicMedia {
    pub(super) async fn bind(ip: IpAddr) -> Result<Self> {
        ensure!(
            is_unicast(ip),
            "classic media needs a local unicast IP address"
        );
        let mut random = [0; 12];
        SystemRandom::new()
            .fill(&mut random)
            .map_err(|_| anyhow::anyhow!("could not initialize classic media identifiers"))?;
        Ok(Self {
            sockets: Arc::new(MediaSockets::bind(ip).await?),
            id: u64::from_be_bytes(random[..8].try_into()?),
            ssrc: u32::from_be_bytes(random[8..].try_into()?),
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
        let crypto = SrtpDescription::offer(1)?;
        let sdp = self.description(&crypto, Some((DTMF_8KHZ_PT, u16::MAX)));
        *state = Negotiation::Offered(crypto);
        Ok(sdp)
    }

    pub(super) async fn answer(&self, sdp: &str) -> Result<(String, Arc<ClassicConnection>)> {
        let remote = RemoteMedia::parse(sdp, false)?;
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
        let (rtp, rtcp, dtmf) = (remote.rtp, remote.rtcp, remote.dtmf);
        let (local, protection) = remote.crypto.answer_offer()?;
        let sdp = self.description(&local, dtmf);
        let connection = self.connect(rtp, rtcp, dtmf, protection).await?;
        Ok((sdp, connection))
    }

    pub(super) async fn apply_answer(&self, sdp: &str) -> Result<Arc<ClassicConnection>> {
        let remote = RemoteMedia::parse(sdp, true)?;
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
        let protection = offer.accept_answer(remote.crypto)?;
        self.connect(remote.rtp, remote.rtcp, remote.dtmf, protection)
            .await
    }

    async fn connect(
        &self,
        rtp: SocketAddr,
        rtcp: SocketAddr,
        dtmf: Option<(u8, u16)>,
        session: SrtpSession,
    ) -> Result<Arc<ClassicConnection>> {
        let local = self.sockets.local_rtp.ip();
        ensure!(
            rtp.is_ipv4() == local.is_ipv4() && rtcp.is_ipv4() == local.is_ipv4(),
            "classic media peer uses a different IP address family"
        );
        self.sockets
            .rtp
            .connect(rtp)
            .await
            .context("could not connect the SRTP socket")?;
        self.sockets
            .rtcp
            .connect(rtcp)
            .await
            .context("could not connect the SRTCP socket")?;
        Ok(Arc::new(ClassicConnection {
            sockets: Arc::clone(&self.sockets),
            ssrc: self.ssrc,
            cname: format!("{:016x}@sip-tapi.invalid", self.id).into(),
            dtmf,
            crypto: Mutex::new(Protection {
                session,
                remote_rtp: RemoteSource::default(),
                remote_rtcp: RemoteSource::default(),
            }),
            sent: Mutex::new(None),
        }))
    }

    fn description(&self, crypto: &SrtpDescription, dtmf: Option<(u8, u16)>) -> String {
        let ip = self.sockets.local_rtp.ip();
        let network = if ip.is_ipv4() { "IP4" } else { "IP6" };
        let rtp = self.sockets.local_rtp.port();
        let rtcp = self.sockets.local_rtcp.port();
        let dtmf_format = dtmf.map_or_else(String::new, |(payload, _)| format!(" {payload}"));
        let mut description = format!(
            "v=0\r\no=- {} 0 IN {network} {ip}\r\ns=-\r\nc=IN {network} {ip}\r\nt=0 0\r\n\
             m=audio {rtp} {MEDIA_PROFILE} {PCMA_PT}{dtmf_format}\r\n\
             a=rtpmap:{PCMA_PT} PCMA/8000\r\na=rtcp:{rtcp}\r\na=sendrecv\r\na=ptime:20\r\n",
            self.id,
        );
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
        description.push_str("a=crypto:");
        description.push_str(&crypto.attribute_value());
        description.push_str("\r\n");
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

impl RemoteMedia {
    fn parse(sdp: &str, answer: bool) -> Result<Self> {
        // An SDP parser error can include the original serialized (secret) field.
        let description = SessionDescription::unmarshal(&mut Cursor::new(sdp))
            .map_err(|_| anyhow::anyhow!("invalid classic SDP"))?;
        let [audio] = description.media_descriptions.as_slice() else {
            bail!("classic SDP needs exactly one media description");
        };
        let name = &audio.media_name;
        ensure!(
            name.media == "audio" && name.port.range.is_none() && name.protos == ["RTP", "SAVP"],
            "classic SDP requires one RTP/SAVP audio stream"
        );
        let port = u16::try_from(name.port.value)
            .ok()
            .filter(|port| *port != 0)
            .context("invalid classic RTP port")?;
        ensure!(
            name.formats.iter().any(|pt| pt == "8")
                && payload_codec(audio, PCMA_PT) == Some(AudioCodec::Pcma),
            "classic SDP must offer PCMA/8000 payload 8"
        );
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
                    format == "8"
                        || dtmf.is_some_and(|(pt, _)| {
                            pt == DTMF_8KHZ_PT && format.parse::<u8>().ok() == Some(pt)
                        })
                }),
            "classic SDP answer contains an unoffered payload"
        );
        Ok(Self {
            rtp,
            rtcp,
            crypto: crypto.context("classic SDP has no compatible SDES crypto attribute")?,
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

    pub(super) fn dtmf(&self) -> Option<(u8, u16)> {
        self.dtmf
    }

    pub(super) async fn send_rtp(&self, packet: &mut RtpPacket) -> Result<usize> {
        ensure!(
            packet.header.ssrc == self.ssrc,
            "invalid SSRC for the classic RTP sender"
        );
        let wire = self
            .crypto
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .session
            .protect_rtp(&packet.marshal()?)?;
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
            if !(22..=MAX_PACKET_SIZE).contains(&length) || buffer[0] >> 6 != 2 {
                continue;
            }
            let payload = buffer[1] & 0x7f;
            if payload != PCMA_PT && !self.dtmf.is_some_and(|(pt, _)| pt == payload) {
                continue;
            }
            let ssrc = u32::from_be_bytes(buffer[8..12].try_into()?);
            let mut crypto = self
                .crypto
                .lock()
                .unwrap_or_else(|error| error.into_inner());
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
                    rtp_time: sent
                        .timestamp
                        .wrapping_add((elapsed.as_secs_f64() * PHONE_RATE as f64) as u32),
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
        let report = packet::marshal(&[report, Box::new(cname)])?;
        let wire = self
            .crypto
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .session
            .protect_rtcp(&report)?;
        self.sockets.rtcp.send(&wire).await?;
        Ok(())
    }

    fn receive_report(&self, packet: &[u8]) {
        if !(22..=MAX_PACKET_SIZE).contains(&packet.len()) || packet[0] >> 6 != 2 {
            return;
        }
        let Ok(ssrc) = packet[4..8].try_into().map(u32::from_be_bytes) else {
            return;
        };
        let mut crypto = self
            .crypto
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if crypto.remote_rtcp.allows(ssrc) && crypto.session.unprotect_rtcp(packet).is_ok() {
            crypto.remote_rtcp.authenticated = Some(ssrc);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classic_sdp_requires_secure_audio_and_does_not_remap_answer_payloads() -> Result<()> {
        let crypto = SrtpDescription::offer(1)?;
        let sdp = format!(
            "v=0\r\no=- 1 0 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\n\
             m=audio 20000 RTP/SAVP 8 101\r\na=rtpmap:101 telephone-event/8000\r\n\
             a=fmtp:101 0-11\r\na=crypto:{}\r\n",
            *crypto.attribute_value(),
        );
        let remote = RemoteMedia::parse(&sdp, true)?;
        assert_eq!(remote.dtmf, Some((101, 0x0fff)));
        assert_eq!(remote.rtcp.port(), 20001);
        assert!(RemoteMedia::parse(&sdp.replace("RTP/SAVP", "RTP/AVP"), false).is_err());
        let changed_dtmf = sdp
            .replace(" 8 101\r\n", " 8 98\r\n")
            .replace("a=rtpmap:101 ", "a=rtpmap:98 ")
            .replace("a=fmtp:101 ", "a=fmtp:98 ");
        assert!(RemoteMedia::parse(&changed_dtmf, false).is_ok());
        assert!(RemoteMedia::parse(&changed_dtmf, true).is_err());
        Ok(())
    }
}
