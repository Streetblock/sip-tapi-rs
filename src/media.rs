use std::any::Any;
use std::collections::BTreeSet;
use std::net::IpAddr;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use audio_codec::opus::OpusApplication;
use audio_codec::{
    BoxedResampler, CodecType, Decoder, Encoder, create_decoder, create_encoder,
    create_opus_encoder,
};
use bytes::BytesMut;
use futures_util::{FutureExt, Stream, StreamExt, pin_mut, stream};
use ring::rand::{SecureRandom, SystemRandom};
use tokio::sync::{Mutex, broadcast, mpsc, watch};
use tokio::time::{Instant, timeout};
use tokio_util::sync::CancellationToken;
use webrtc::api::APIBuilder;
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::{MIME_TYPE_TELEPHONE_EVENT, MediaEngine};
use webrtc::api::setting_engine::SettingEngine;
use webrtc::dtls_transport::dtls_role::DTLSRole;
pub use webrtc::dtls_transport::dtls_transport_state::RTCDtlsTransportState as DtlsTransportState;
pub use webrtc::ice_transport::ice_connection_state::RTCIceConnectionState as IceConnectionState;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::interceptor::registry::Registry;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::configuration::RTCConfiguration;
pub use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState as PeerConnectionState;
use webrtc::peer_connection::sdp::sdp_type::RTCSdpType;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::rtp::header::Header;
pub use webrtc::rtp::packet::Packet as RtpPacket;
use webrtc::rtp_transceiver::rtp_codec::{
    RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType,
};
use webrtc::sdp::description::common::Attribute;
use webrtc::sdp::description::media::MediaDescription;
use webrtc::track::track_local::{TrackLocal, TrackLocalContext};
use webrtc::track::track_remote::TrackRemote;

use crate::config::{AudioCodec, IceServerConfig};

mod classic;
mod conference;
mod dtmf;
mod hold;

use classic::{ClassicConnection, ClassicMedia};
pub(crate) use conference::Conference;
use dtmf::DtmfReceiver;
use hold::HoldControl;
pub use hold::MediaHold;

pub const PHONE_RATE: usize = 8_000;

const WIDEBAND_PCM_RATE: u32 = 16_000;
const OPUS_RTP_RATE: u32 = 48_000;
const MAX_OPUS_PACKET_MS: usize = 120;
const MAX_FRAME_SAMPLES: usize = WIDEBAND_PCM_RATE as usize / 50;
const FRAME_DURATION: Duration = Duration::from_millis(20);
const MIN_FRAME_SPACING: Duration = Duration::from_millis(19);
const PCM_INPUT_QUEUE: usize = 6;
const PCM_RECEIVE_QUEUE: usize = 32;
const DTMF_RECEIVE_QUEUE: usize = 32;
const ICE_CONNECTION_TIMEOUT: Duration = Duration::from_secs(20);
const DTLS_CONNECTION_TIMEOUT: Duration = Duration::from_secs(35);
const DTMF_8KHZ_PT: u8 = 101;
const DTMF_48KHZ_PT: u8 = 126;
const DTMF_TONE_FRAMES: u8 = 5;
const DTMF_END_PACKETS: u8 = 3;

impl AudioCodec {
    fn payload_type(self) -> u8 {
        match self {
            Self::Pcmu => 0,
            Self::Pcma => 8,
            Self::G722 => 9,
            Self::Opus => 111,
        }
    }

    fn sdp_name(self) -> &'static str {
        match self {
            Self::Pcmu => "PCMU",
            Self::Pcma => "PCMA",
            Self::G722 => "G722",
            Self::Opus => "opus",
        }
    }

    fn pcm_rate(self) -> u32 {
        match self {
            Self::G722 | Self::Opus => WIDEBAND_PCM_RATE,
            Self::Pcmu | Self::Pcma => PHONE_RATE as u32,
        }
    }

    fn rtp_rate(self) -> u32 {
        match self {
            Self::Opus => OPUS_RTP_RATE,
            Self::Pcmu | Self::Pcma | Self::G722 => PHONE_RATE as u32,
        }
    }

    fn encoder(self) -> Box<dyn Encoder> {
        match self {
            Self::Pcmu => create_encoder(CodecType::PCMU),
            Self::Pcma => create_encoder(CodecType::PCMA),
            Self::G722 => create_encoder(CodecType::G722),
            Self::Opus => create_opus_encoder(WIDEBAND_PCM_RATE, 1, OpusApplication::Voip),
        }
    }

    fn capability(self) -> RTCRtpCodecCapability {
        RTCRtpCodecCapability {
            mime_type: format!("audio/{}", self.sdp_name()),
            clock_rate: self.rtp_rate(),
            channels: if self == Self::Opus { 2 } else { 0 },
            ..Default::default()
        }
    }
}

pub trait RtpObserver: Send + Sync {
    fn on_egress(&self, _packet: &RtpPacket) {}
    fn on_ingress(&self, _packet: &RtpPacket) {}
    fn on_send_complete(&self, _payload_type: u8) {}
}

type RtpObservers = Arc<RwLock<Vec<Arc<dyn RtpObserver>>>>;

pub struct Media {
    transport: MediaTransport,
    stop: CancellationToken,
    player: MediaPlayer,
    pcm: Option<mpsc::Receiver<Vec<i16>>>,
    dtmf: Option<broadcast::Receiver<char>>,
    receive: MediaSink,
    conference: Option<conference::Attachment>,
    states: MediaStates,
}

enum MediaTransport {
    WebRtc {
        peer: Arc<RTCPeerConnection>,
        codecs: Vec<AudioCodec>,
    },
    Classic {
        media: ClassicMedia,
        state: watch::Sender<PeerConnectionState>,
    },
}

struct MediaStates {
    peer: watch::Receiver<PeerConnectionState>,
    ice: watch::Receiver<IceConnectionState>,
    dtls: watch::Receiver<DtlsTransportState>,
}

#[derive(Clone)]
struct MediaSink {
    // The receive task can start before the application attaches its PCM
    // driver. The weak link must not keep the driver (or a bridge) alive.
    port: Arc<RwLock<std::sync::Weak<conference::Port>>>,
    hold: MediaHold,
    pcm: mpsc::Sender<Vec<i16>>,
    subscribers: broadcast::WeakSender<Arc<[i16]>>,
    dtmf: broadcast::WeakSender<char>,
    observers: RtpObservers,
}

enum RtpSource {
    WebRtc(Arc<TrackRemote>),
    Classic(Arc<ClassicConnection>),
}

/// Device-independent mono signed 16-bit PCM for one call.
pub struct PcmIo {
    pub sample_rate: u32,
    /// Samples to send at `sample_rate`. Use short chunks for live sources.
    /// The bounded queue applies backpressure to producers.
    pub input: mpsc::Sender<Vec<i16>>,
    /// Local playback. During a conference the active device receives both
    /// remote parties, while the other device stays silent. Use
    /// [Media::subscribe_pcm] for an individual participant's decoded audio.
    /// A slow receiver skips older chunks and is notified of lag.
    pub output: broadcast::Receiver<Arc<[i16]>>,
}

#[derive(Clone)]
pub struct MediaPlayer {
    track: Arc<AudioTrack>,
    observers: RtpObservers,
    stop: CancellationToken,
    clock: Arc<Mutex<RtpClock>>,
    hold: HoldControl,
    dtmf: mpsc::Sender<QueuedDigits>,
    lead_in_frames: usize,
}

struct RtpClock {
    epoch: Instant,
    next_send_at: Instant,
    sequence: u16,
    dtmf: mpsc::Receiver<QueuedDigits>,
    // Keep the predictor with the RTP stream even when an IVR prompt is interrupted.
    g722_encoder: Option<(u32, Box<dyn Encoder>)>,
}

#[derive(Default)]
struct AudioTrack {
    negotiation: RwLock<Option<AudioNegotiation>>,
    binding: RwLock<Option<Arc<AudioBinding>>>,
}

#[derive(Clone, Copy)]
struct AudioPayload {
    codec: AudioCodec,
    payload_type: u8,
}

#[derive(Clone)]
struct AudioNegotiation {
    primary: AudioPayload,
    receive: Vec<AudioPayload>,
}

struct AudioBinding {
    writer: RtpWriter,
    voice: AudioPayload,
    dtmf: Option<DtmfBinding>,
}

enum RtpWriter {
    WebRtc(TrackLocalContext),
    Classic(Arc<ClassicConnection>),
    #[cfg(test)]
    Test(mpsc::UnboundedSender<(Header, tokio::sync::oneshot::Sender<()>)>),
}

#[derive(Clone, Copy)]
struct DtmfBinding {
    payload_type: u8,
    events: u16,
}

// A digit can be queued before the sender starts, while an earlier prompt
// owns the clock or between two driver ticks. Never replay it across a hold.
struct QueuedDigits {
    hold: MediaHold,
    codes: Vec<u8>,
}

struct DtmfEvent {
    code: u8,
    timestamp: u32,
    index: u8,
}

impl Media {
    pub async fn new(servers: &[IceServerConfig], codec: AudioCodec) -> Result<Self> {
        Self::with_codecs(servers, &[codec]).await
    }

    /// Create a send/receive audio stream with the codecs listed in preference order.
    pub async fn with_codecs(servers: &[IceServerConfig], codecs: &[AudioCodec]) -> Result<Self> {
        ensure!(!codecs.is_empty(), "at least one audio codec is required");
        let mut config = RTCConfiguration::default();
        for spec in servers {
            ensure!(
                !spec.urls.is_empty(),
                "an ICE server needs at least one URL"
            );
            for url in &spec.urls {
                ensure!(
                    url.starts_with("stun:")
                        || url.strip_prefix("turn:").is_some_and(|rest| {
                            rest.split_once('?')
                                .is_none_or(|(_, query)| query == "transport=udp")
                        }),
                    "ICE servers must use stun: or turn: over UDP"
                );
            }
            let credential = if spec.username.is_empty() {
                String::new()
            } else {
                let password =
                    std::env::var("SIP_TURN_PASSWORD").context("set SIP_TURN_PASSWORD")?;
                ensure!(!password.is_empty(), "SIP_TURN_PASSWORD is empty");
                password
            };
            config.ice_servers.push(RTCIceServer {
                urls: spec.urls.clone(),
                username: spec.username.clone(),
                credential,
            });
        }

        let mut engine = MediaEngine::default();
        for &codec in codecs {
            engine.register_codec(
                RTCRtpCodecParameters {
                    capability: codec.capability(),
                    payload_type: codec.payload_type(),
                    ..Default::default()
                },
                RTPCodecType::Audio,
            )?;
        }
        for (rate, payload_type) in [
            (PHONE_RATE as u32, DTMF_8KHZ_PT),
            (OPUS_RTP_RATE, DTMF_48KHZ_PT),
        ] {
            if codecs.iter().any(|codec| codec.rtp_rate() == rate) {
                engine.register_codec(
                    RTCRtpCodecParameters {
                        capability: RTCRtpCodecCapability {
                            mime_type: MIME_TYPE_TELEPHONE_EVENT.into(),
                            clock_rate: rate,
                            sdp_fmtp_line: "0-15".into(),
                            ..Default::default()
                        },
                        payload_type,
                        ..Default::default()
                    },
                    RTPCodecType::Audio,
                )?;
            }
        }
        let registry = register_default_interceptors(Registry::new(), &mut engine)?;
        let mut settings = SettingEngine::default();
        settings.set_answering_dtls_role(DTLSRole::Server)?;
        let api = APIBuilder::new()
            .with_media_engine(engine)
            .with_setting_engine(settings)
            .with_interceptor_registry(registry)
            .build();
        let pc = Arc::new(api.new_peer_connection(config).await?);
        let track = Arc::new(AudioTrack::default());
        let rtc_sender = pc.add_track(track.clone()).await?;
        let ssrc = rtc_sender
            .get_parameters()
            .await
            .encodings
            .first()
            .context("outgoing WebRTC track has no RTP encoding")?
            .ssrc;

        let (peer_tx, peer_state) = watch::channel(pc.connection_state());
        pc.on_peer_connection_state_change(Box::new(move |state| {
            peer_tx.send_replace(state);
            Box::pin(async {})
        }));
        let (ice_tx, ice_state) = watch::channel(pc.ice_connection_state());
        pc.on_ice_connection_state_change(Box::new(move |state| {
            ice_tx.send_replace(state);
            Box::pin(async {})
        }));
        let dtls = pc.dtls_transport();
        let (dtls_tx, dtls_state) = watch::channel(dtls.state());
        dtls.on_state_change(Box::new(move |state| {
            dtls_tx.send_replace(state);
            Box::pin(async {})
        }));

        let media = Self::with_transport(
            MediaTransport::WebRtc {
                peer: pc.clone(),
                codecs: codecs.to_vec(),
            },
            MediaStates {
                peer: peer_state,
                ice: ice_state,
                dtls: dtls_state,
            },
            track.clone(),
            ssrc as u16,
        );
        let receive_stop = media.stop.clone();
        let receive_sink = media.receive.clone();
        let receive_audio = track;
        pc.on_track(Box::new(move |track, receiver, _| {
            let stop = receive_stop.clone();
            let sink = receive_sink.clone();
            let audio = receive_audio.clone();
            Box::pin(async move {
                if track.kind() == RTPCodecType::Audio
                    && let Some(negotiation) = audio.negotiation()
                {
                    let parameters = receiver.get_parameters().await;
                    let dtmf = telephone_event_binding(
                        &parameters.codecs,
                        negotiation.primary.codec.rtp_rate(),
                    );
                    tokio::spawn(receive_pcm(
                        RtpSource::WebRtc(track),
                        stop,
                        sink,
                        negotiation,
                        dtmf,
                    ));
                }
            })
        }));
        let rtcp_stop = media.stop.clone();
        tokio::spawn(async move {
            let mut buf = [0; 1500];
            tokio::select! {
                () = rtcp_stop.cancelled() => {}
                () = async { while rtc_sender.read(&mut buf).await.is_ok() {} } => {}
            }
        });
        let close_stop = media.stop.clone();
        tokio::spawn(async move {
            close_stop.cancelled().await;
            let _ = pc.close().await;
        });
        Ok(media)
    }

    pub(crate) async fn classic(ip: IpAddr, codecs: &[AudioCodec]) -> Result<Self> {
        let media = ClassicMedia::bind(ip, codecs).await?;
        let (state, peer) = watch::channel(PeerConnectionState::New);
        let (_, ice) = watch::channel(IceConnectionState::Unspecified);
        let (_, dtls) = watch::channel(DtlsTransportState::Unspecified);
        let mut sequence = [0; 2];
        SystemRandom::new()
            .fill(&mut sequence)
            .map_err(|_| anyhow::anyhow!("could not initialize RTP sequence number"))?;
        Ok(Self::with_transport(
            MediaTransport::Classic { media, state },
            MediaStates { peer, ice, dtls },
            Arc::new(AudioTrack::default()),
            u16::from_be_bytes(sequence),
        ))
    }

    pub(crate) fn is_classic(&self) -> bool {
        match &self.transport {
            MediaTransport::WebRtc { .. } => false,
            MediaTransport::Classic { .. } => true,
        }
    }

    fn with_transport(
        transport: MediaTransport,
        states: MediaStates,
        track: Arc<AudioTrack>,
        sequence: u16,
    ) -> Self {
        let stop = CancellationToken::new();
        let observers = RtpObservers::default();
        let (sender, pcm) = mpsc::channel(250);
        let (pcm_broadcast, _) = broadcast::channel(PCM_RECEIVE_QUEUE);
        let (dtmf_broadcast, remote_dtmf) = broadcast::channel(DTMF_RECEIVE_QUEUE);
        let hold = HoldControl::new();
        let receive = MediaSink {
            port: Arc::default(),
            hold: hold.subscribe(),
            pcm: sender,
            subscribers: pcm_broadcast.downgrade(),
            dtmf: dtmf_broadcast.downgrade(),
            observers: observers.clone(),
        };
        let close_stop = stop.clone();
        tokio::spawn(async move {
            close_stop.cancelled().await;
            drop(pcm_broadcast);
            drop(dtmf_broadcast);
        });
        let (dtmf, dtmf_receiver) = mpsc::channel(8);
        let epoch = Instant::now();
        Self {
            transport,
            player: MediaPlayer {
                hold,
                track,
                observers,
                stop: stop.clone(),
                clock: Arc::new(Mutex::new(RtpClock {
                    epoch,
                    next_send_at: epoch,
                    sequence,
                    dtmf: dtmf_receiver,
                    g722_encoder: None,
                })),
                dtmf,
                lead_in_frames: 0,
            },
            stop,
            pcm: Some(pcm),
            dtmf: Some(remote_dtmf),
            receive,
            conference: None,
            states,
        }
    }

    /// The primary voice codec selected for this call.
    pub fn audio_codec(&self) -> Result<AudioCodec> {
        self.player.audio_codec()
    }

    /// The mono PCM sample rate used by both application audio ports.
    pub fn pcm_sample_rate(&self) -> Result<u32> {
        Ok(self.audio_codec()?.pcm_rate())
    }

    pub fn player(&self) -> MediaPlayer {
        self.player.clone()
    }

    pub(crate) fn attach_conference(&mut self, id: u32, conference: Conference) {
        self.conference = Some(conference::Attachment::new(id, conference));
    }

    /// Observe whether this call should release its microphone and speaker.
    /// A conference uses one device for both remote participants, even when
    /// the device owner's SIP leg is placed on hold by its remote party.
    pub fn subscribe_device(&self) -> MediaHold {
        let hold = self.subscribe_hold();
        match self.conference.as_ref() {
            Some(attachment) => hold.with_role(attachment.role()),
            None => hold,
        }
    }

    /// Observe the aggregate local and peer hold state of this SIP dialog.
    pub fn subscribe_hold(&self) -> MediaHold {
        self.player.hold.subscribe()
    }

    pub(crate) fn remote_hold(&self) -> watch::Sender<bool> {
        self.player.hold.remote.clone()
    }

    pub(crate) fn set_local_held(&self, held: bool) {
        self.player.hold.local.send_if_modified(|current| {
            let changed = *current != held;
            *current = held;
            changed
        });
    }

    pub fn observe_rtp(&self, observer: Arc<dyn RtpObserver>) {
        self.player
            .observers
            .write()
            .unwrap_or_else(|error| error.into_inner())
            .push(observer);
    }

    pub fn take_pcm(&mut self) -> Result<mpsc::Receiver<Vec<i16>>> {
        self.pcm
            .take()
            .context("the incoming audio receiver was already taken")
    }

    /// Take the per-call queue of completed DTMF presses received over RTP.
    /// The receiver reports `Lagged` if the consumer falls behind and closes with the media.
    pub fn take_dtmf(&mut self) -> Result<broadcast::Receiver<char>> {
        self.dtmf
            .take()
            .context("the DTMF receiver was already taken")
    }

    /// Subscribe to decoded mono PCM at the rate returned by `pcm_sample_rate`.
    /// Slow subscribers receive `Lagged` without blocking the call or other listeners.
    /// Frame lengths follow the received audio packets and may vary.
    pub fn subscribe_pcm(&self) -> broadcast::Receiver<Arc<[i16]>> {
        match self.receive.subscribers.upgrade() {
            Some(sender) if !self.stop.is_cancelled() => sender.subscribe(),
            _ => broadcast::channel(1).1,
        }
    }

    /// Open PCM ports on a connected call and return their send driver alongside them.
    /// Poll the driver for the lifetime of the call. It supplies silence when the input
    /// is idle, including after the last input sender is dropped. Use the input port
    /// for all playback while this driver owns the call's sender. On hold the
    /// driver keeps ticking, discarding input and suppressing voice and keypad
    /// packets. Input pending at the first tick after a resume is discarded.
    pub fn open_pcm(&self) -> Result<(PcmIo, impl Future<Output = Result<()>> + use<>)> {
        ensure!(!self.stop.is_cancelled(), "the media connection is closed");
        let player = self.player();
        let sample_rate = self.pcm_sample_rate()?;
        let mut clock = player
            .clock
            .clone()
            .try_lock_owned()
            .context("there is already an audio sender for this call")?;
        let (input, pcm) = mpsc::channel(PCM_INPUT_QUEUE);
        let port = self
            .conference
            .as_ref()
            .map(|attachment| attachment.open(sample_rate, self.subscribe_hold()))
            .transpose()?;
        let output = if let Some(port) = &port {
            let output = port.speaker.subscribe();
            *self.receive.port.write().unwrap_or_else(|e| e.into_inner()) = Arc::downgrade(port);
            output
        } else {
            self.subscribe_pcm()
        };
        let ports = PcmIo {
            sample_rate,
            input,
            output,
        };
        let device = self.subscribe_device();
        let driver = async move {
            let frames = realtime_frames(pcm, sample_rate as usize / 50, device, port);
            tokio::select! {
                biased;
                () = player.stop.cancelled() => Ok(()),
                result = player.send_frames(&mut clock, frames, |_| {}) => result,
            }
        };
        Ok((ports, driver))
    }

    pub fn state(&self) -> watch::Receiver<PeerConnectionState> {
        self.states.peer.clone()
    }

    pub fn ice_state(&self) -> watch::Receiver<IceConnectionState> {
        self.states.ice.clone()
    }

    pub fn dtls_state(&self) -> watch::Receiver<DtlsTransportState> {
        self.states.dtls.clone()
    }

    pub fn close(&self) {
        self.stop.cancel();
        if let MediaTransport::Classic { state, .. } = &self.transport {
            let mut binding = self
                .player
                .track
                .binding
                .write()
                .unwrap_or_else(|error| error.into_inner());
            *binding = None;
            state.send_replace(PeerConnectionState::Closed);
        }
    }

    pub async fn offer(&self) -> Result<String> {
        ensure!(!self.stop.is_cancelled(), "the media connection is closed");
        match &self.transport {
            MediaTransport::WebRtc { peer, .. } => {
                Self::local_sdp(peer, peer.create_offer(None).await?, false).await
            }
            MediaTransport::Classic { media, .. } => media.offer(),
        }
    }

    pub async fn answer(&self, offer: &str) -> Result<String> {
        ensure!(!self.stop.is_cancelled(), "the media connection is closed");
        match &self.transport {
            MediaTransport::WebRtc { peer, codecs } => {
                let synthetic_bundle = self
                    .set_remote(peer, codecs, RTCSdpType::Offer, offer)
                    .await?;
                Self::local_sdp(peer, peer.create_answer(None).await?, synthetic_bundle).await
            }
            MediaTransport::Classic { media, state } => {
                let (answer, connection) = media.answer(offer).await?;
                self.start_classic(connection, state)?;
                Ok(answer)
            }
        }
    }

    pub async fn apply_answer(&self, answer: &str) -> Result<()> {
        ensure!(!self.stop.is_cancelled(), "the media connection is closed");
        match &self.transport {
            MediaTransport::WebRtc { peer, codecs } => {
                self.set_remote(peer, codecs, RTCSdpType::Answer, answer)
                    .await?;
                Ok(())
            }
            MediaTransport::Classic { media, state } => {
                let connection = media.apply_answer(answer).await?;
                self.start_classic(connection, state)
            }
        }
    }

    fn start_classic(
        &self,
        connection: Arc<ClassicConnection>,
        state: &watch::Sender<PeerConnectionState>,
    ) -> Result<()> {
        let track = &self.player.track;
        let mut binding = track
            .binding
            .write()
            .unwrap_or_else(|error| error.into_inner());
        ensure!(!self.stop.is_cancelled(), "the media connection is closed");
        ensure!(binding.is_none(), "classic media is already connected");
        let negotiation = connection.audio().clone();
        let dtmf = connection.dtmf().map(|(payload_type, events)| DtmfBinding {
            payload_type,
            events,
        });
        *binding = Some(Arc::new(AudioBinding {
            writer: RtpWriter::Classic(connection.clone()),
            voice: negotiation.primary,
            dtmf,
        }));
        track.set_negotiation(Some(negotiation.clone()));
        state.send_replace(PeerConnectionState::Connected);
        drop(binding);

        let sink = self.receive.clone();
        let media_stop = self.stop.clone();
        let media_state = state.clone();
        let rtp = RtpSource::Classic(connection.clone());
        tokio::spawn(async move {
            receive_pcm(rtp, media_stop.clone(), sink, negotiation, dtmf).await;
            if !media_stop.is_cancelled() {
                media_state.send_if_modified(|state| {
                    if *state != PeerConnectionState::Connected {
                        return false;
                    }
                    *state = PeerConnectionState::Failed;
                    true
                });
                media_stop.cancel();
            }
        });
        let rtcp_stop = self.stop.clone();
        tokio::spawn(async move { connection.run_rtcp(&rtcp_stop).await });
        Ok(())
    }

    async fn local_sdp(
        peer: &RTCPeerConnection,
        description: RTCSessionDescription,
        synthetic_bundle: bool,
    ) -> Result<String> {
        let mut gathering = peer.gathering_complete_promise().await;
        peer.set_local_description(description).await?;
        timeout(Duration::from_secs(12), gathering.recv())
            .await
            .context("ICE candidate gathering timed out")?;
        let local = peer
            .local_description()
            .await
            .context("local SDP missing")?;
        let mut sdp = local.unmarshal()?;
        if local.sdp_type == RTCSdpType::Answer {
            ensure!(
                sdp.media_descriptions.iter().any(active_audio),
                "the generated SDP answer rejected audio"
            );
        }
        if synthetic_bundle {
            sdp.attributes.retain(|attribute| !is_bundle(attribute));
        }
        for audio in sdp.media_descriptions.iter_mut().filter(|section| {
            section.media_name.media == "audio"
                && section.media_name.formats.iter().any(|pt| {
                    pt.parse::<u8>()
                        .ok()
                        .and_then(|pt| payload_codec(section, pt))
                        == Some(AudioCodec::Opus)
                })
        }) {
            audio
                .attributes
                .push(Attribute::new("ptime".into(), Some("20".into())));
        }
        Ok(sdp.marshal())
    }

    async fn set_remote(
        &self,
        peer: &RTCPeerConnection,
        codecs: &[AudioCodec],
        kind: RTCSdpType,
        sdp: &str,
    ) -> Result<bool> {
        let parse = match kind {
            RTCSdpType::Offer => RTCSessionDescription::offer,
            RTCSdpType::Answer => RTCSessionDescription::answer,
            _ => bail!("remote SDP must be an offer or answer"),
        };
        let description = parse(sdp.to_owned()).context("invalid remote SDP")?;
        let mut parsed = description.unmarshal().context("invalid remote SDP")?;
        let local_offer = if kind == RTCSdpType::Answer {
            let offer = peer
                .local_description()
                .await
                .context("missing local SIP SDP offer")?;
            ensure!(
                offer.sdp_type == RTCSdpType::Offer,
                "expected a local SIP SDP offer"
            );
            Some(offer.unmarshal().context("invalid local SIP SDP offer")?)
        } else {
            None
        };
        let offered_audio = local_offer
            .as_ref()
            .map(|offer| {
                offer
                    .media_descriptions
                    .iter()
                    .find(|section| active_audio(section))
                    .context("local SIP offer has no audio stream")
            })
            .transpose()?;
        let unbundled_audio =
            parsed.media_descriptions.len() == 1 && !parsed.attributes.iter().any(is_bundle);
        let mut audio_sections = parsed
            .media_descriptions
            .iter_mut()
            .filter(|section| active_audio(section));
        let audio = audio_sections.next().context("remote SDP rejected audio")?;
        ensure!(
            audio_sections.next().is_none(),
            "only one audio stream is supported"
        );
        ensure!(
            audio
                .media_name
                .protos
                .join("/")
                .eq_ignore_ascii_case("UDP/TLS/RTP/SAVPF"),
            "the SIP peer must offer WebRTC audio with DTLS-SRTP"
        );
        ensure!(
            audio
                .attributes
                .iter()
                .chain(&parsed.attributes)
                .any(|attr| {
                    attr.key == "fingerprint"
                        && attr.value.as_ref().is_some_and(|value| !value.is_empty())
                }),
            "remote SDP lacks a DTLS fingerprint"
        );
        let negotiation = Self::negotiate_audio(codecs, audio, offered_audio)?;

        // RFC 4145 permits the DTLS role at session level. webrtc-rs reads it
        // from the media section when selecting the active or passive side.
        let inherited_setup = parsed
            .attributes
            .iter()
            .find(|attr| attr.key == "setup")
            .filter(|_| !audio.attributes.iter().any(|attr| attr.key == "setup"));
        if let Some(setup) = inherited_setup {
            audio.attributes.push(setup.clone());
        }

        // webrtc-rs associates RTP receivers to SDP m-lines by MID. A
        // non-BUNDLE SIP peer can omit MID for a single audio stream.
        let assigned_mid = if unbundled_audio && !audio.attributes.iter().any(|a| a.key == "mid") {
            match kind {
                RTCSdpType::Offer => Some("0".into()),
                RTCSdpType::Answer => local_offer.as_ref().and_then(|offer| {
                    let [local_audio] = offer.media_descriptions.as_slice() else {
                        return None;
                    };
                    if local_audio.media_name.media != "audio"
                        || local_audio.media_name.port.value == 0
                    {
                        return None;
                    }
                    local_audio
                        .attributes
                        .iter()
                        .find_map(|attr| (attr.key == "mid").then(|| attr.value.clone()).flatten())
                }),
                _ => None,
            }
        } else {
            None
        };
        let assigned_mid = if let Some(mid) = assigned_mid {
            audio.attributes.push(Attribute {
                key: "mid".into(),
                value: Some(mid),
            });
            true
        } else {
            false
        };

        // SDP allows session directions and defaults an omitted direction
        // to sendrecv. WebRTC's transceiver code reads only media attributes.
        let assigned_direction = !audio
            .attributes
            .iter()
            .any(|attr| sdp_direction(attr).is_some());
        if assigned_direction {
            let direction = parsed
                .attributes
                .iter()
                .find_map(sdp_direction)
                .unwrap_or("sendrecv");
            audio.attributes.push(Attribute {
                key: direction.into(),
                value: None,
            });
        }

        // webrtc-rs rejects an answer m-line whose MID isn't in the offer's
        // BUNDLE group. For one unbundled stream, give it an internal group
        // and omit that group from the SDP sent back to the SIP peer.
        let synthetic_bundle = kind == RTCSdpType::Offer && unbundled_audio;
        if synthetic_bundle {
            let mid = audio
                .attributes
                .iter()
                .find(|attr| attr.key == "mid")
                .and_then(|attr| attr.value.as_deref())
                .filter(|mid| !mid.is_empty())
                .context("unbundled audio offer has no usable MID")?;
            parsed.attributes.push(Attribute::new(
                "group".into(),
                Some(format!("BUNDLE {mid}")),
            ));
        }

        let description = parse(parsed.marshal())?;
        self.player.track.set_negotiation(Some(negotiation));
        if let Err(error) = peer.set_remote_description(description).await {
            self.player.track.set_negotiation(None);
            return Err(error.into());
        }
        if assigned_mid {
            eprintln!("WebRTC normalisiert fehlende Audio-MID im SIP-SDP.");
        }
        if assigned_direction {
            eprintln!("WebRTC ergänzt die Audio-Richtung aus dem SIP-SDP.");
        }
        if synthetic_bundle {
            eprintln!("WebRTC verarbeitet das ungebündelte SIP-Audioangebot intern als BUNDLE.");
        }
        Ok(synthetic_bundle)
    }

    fn negotiate_audio(
        codecs: &[AudioCodec],
        audio: &mut MediaDescription,
        offered_audio: Option<&MediaDescription>,
    ) -> Result<AudioNegotiation> {
        let mut receive: Vec<AudioPayload> = audio
            .media_name
            .formats
            .iter()
            .filter_map(|pt| {
                let payload_type = pt.parse().ok()?;
                let codec = payload_codec(audio, payload_type)?;
                codecs.contains(&codec).then_some(AudioPayload {
                    codec,
                    payload_type,
                })
            })
            .collect();
        let primary = if let Some(offer) = offered_audio {
            for payload in &receive {
                let expected = offer.media_name.formats.iter().find_map(|format| {
                    let pt = format.parse().ok()?;
                    (payload_codec(offer, pt) == Some(payload.codec)).then_some(pt)
                }).with_context(|| format!("SIP answer selected unoffered voice codec {}", payload.codec.sdp_name()))?;
                ensure!(
                    payload.payload_type == expected,
                    "SIP answer remapped {} from RTP payload type {expected} to {}; asymmetric voice payload types are unsupported",
                    payload.codec.sdp_name(), payload.payload_type
                );
            }
            receive.first().copied()
        } else {
            codecs.iter().find_map(|codec| {
                receive.iter().copied().find(|payload| payload.codec == *codec)
            })
        }.context("no mutually supported voice codec in the SIP SDP")?;

        if offered_audio.is_none() {
            // The answer uses one voice codec and at most one telephone-event rate.
            let mut selected = vec![primary.payload_type];
            if let Some(payload_type) = audio.media_name.formats.iter().find_map(|format| {
                let pt = format.parse().ok()?;
                let (name, rate, _) = rtpmap(audio, pt)?;
                (name.eq_ignore_ascii_case("telephone-event") && rate == primary.codec.rtp_rate())
                    .then_some(pt)
            }) {
                selected.push(payload_type);
            }
            audio.media_name.formats = selected.iter().map(u8::to_string).collect();
            audio.attributes.retain(|attribute| {
                let payload_specific =
                    matches!(attribute.key.as_str(), "rtpmap" | "fmtp" | "rtcp-fb");
                !payload_specific
                    || attribute
                        .value
                        .as_deref()
                        .and_then(|value| value.split_ascii_whitespace().next())
                        .is_some_and(|pt| {
                            pt == "*" || pt.parse::<u8>().is_ok_and(|pt| selected.contains(&pt))
                        })
            });
            receive.retain(|payload| payload.payload_type == primary.payload_type);
        }

        // The WebRTC media engine needs explicit mappings for static voice payloads.
        for payload in &receive {
            if payload.payload_type == payload.codec.payload_type()
                && payload.codec != AudioCodec::Opus
                && rtpmap(audio, payload.payload_type).is_none()
            {
                audio.attributes.push(Attribute::new(
                    "rtpmap".into(),
                    Some(format!(
                        "{} {}/{}",
                        payload.payload_type,
                        payload.codec.sdp_name(),
                        payload.codec.rtp_rate()
                    )),
                ));
            }
        }
        Ok(AudioNegotiation { primary, receive })
    }

    pub async fn wait_connected(&self) -> Result<()> {
        if self.is_classic() {
            ensure!(
                !self.stop.is_cancelled()
                    && *self.states.peer.borrow() == PeerConnectionState::Connected,
                "the classic SRTP media has no negotiated transport"
            );
            return Ok(());
        }
        let mut peer = self.state();
        let mut ice = self.ice_state();
        let connection = async {
            peer.wait_for(|state| {
                matches!(
                    state,
                    PeerConnectionState::Connected
                        | PeerConnectionState::Failed
                        | PeerConnectionState::Closed
                )
            })
            .await
            .map(|state| *state)
        };
        let ice_ready = async {
            ice.wait_for(|state| {
                matches!(
                    state,
                    IceConnectionState::Connected | IceConnectionState::Completed
                )
            })
            .await
            .map(|_| ())
        };
        pin_mut!(connection);
        let (stage, result) = tokio::select! {
            status = &mut connection => ("dtls", Ok(status)),
            ready = timeout(ICE_CONNECTION_TIMEOUT, ice_ready) => match ready {
                Ok(Ok(())) => ("dtls", timeout(DTLS_CONNECTION_TIMEOUT, connection).await),
                Ok(Err(closed)) => ("ice", Ok(Err(closed))),
                Err(elapsed) => ("ice", Err(elapsed)),
            },
        };
        let state = match result {
            Ok(status) => status.context("WebRTC state channel closed")?,
            Err(elapsed) => {
                let diagnostics = self.connection_diagnostics().await;
                return Err(elapsed).with_context(|| {
                    format!("ICE/DTLS connection timed out (stage={stage}, {diagnostics})")
                });
            }
        };
        if state != PeerConnectionState::Connected {
            bail!(
                "ICE/DTLS connection failed ({})",
                self.connection_diagnostics().await
            );
        }
        Ok(())
    }

    pub async fn connection_diagnostics(&self) -> String {
        let peer = match &self.transport {
            MediaTransport::WebRtc { peer, .. } => peer,
            MediaTransport::Classic { .. } => {
                return format!("classic SDES-SRTP, peer={:?}", *self.states.peer.borrow());
            }
        };
        let local = peer.local_description().await;
        let remote = peer.remote_description().await;
        format!(
            "ICE={:?}, peer={:?}, DTLS={:?}, local SDP [{}], remote SDP [{}]",
            *self.states.ice.borrow(),
            *self.states.peer.borrow(),
            *self.states.dtls.borrow(),
            ice_sdp_summary(local),
            ice_sdp_summary(remote),
        )
    }
}

fn active_audio(section: &MediaDescription) -> bool {
    section.media_name.media == "audio" && section.media_name.port.value != 0
}

fn is_bundle(attribute: &Attribute) -> bool {
    attribute.key == "group"
        && attribute
            .value
            .as_deref()
            .and_then(|value| value.split_ascii_whitespace().next())
            .is_some_and(|group| group.eq_ignore_ascii_case("BUNDLE"))
}

fn sdp_direction(attr: &Attribute) -> Option<&'static str> {
    match attr.key.as_str() {
        "sendrecv" => Some("sendrecv"),
        "sendonly" => Some("sendonly"),
        "recvonly" => Some("recvonly"),
        "inactive" => Some("inactive"),
        _ => None,
    }
}

fn ice_sdp_summary(description: Option<RTCSessionDescription>) -> String {
    let Some(parsed) = description.and_then(|description| description.unmarshal().ok()) else {
        return "absent".into();
    };
    let active = parsed
        .media_descriptions
        .iter()
        .filter(|section| section.media_name.port.value != 0);
    let active_sections = active.clone().count();
    let media_sections = parsed.media_descriptions.len();
    let bundled = parsed.attributes.iter().any(is_bundle);
    let audio = active.clone().find(|section| active_audio(section));
    let audio_attributes = audio.into_iter().flat_map(|section| &section.attributes);
    let attributes = audio_attributes.clone().chain(&parsed.attributes);
    let candidate_count = attributes
        .clone()
        .filter(|attr| attr.key == "candidate")
        .count();
    let ice_lite = attributes.clone().any(|attr| attr.key == "ice-lite");
    let has_ice_attribute = |key: &str| {
        attributes.clone().any(|attr| {
            attr.key == key && attr.value.as_ref().is_some_and(|value| !value.is_empty())
        })
    };
    let ice_credentials = has_ice_attribute("ice-ufrag") && has_ice_attribute("ice-pwd");
    let setup = match attributes
        .clone()
        .find(|attr| attr.key == "setup")
        .and_then(|attr| attr.value.as_deref())
    {
        Some("active") => "active",
        Some("passive") => "passive",
        Some("actpass") => "actpass",
        Some(_) => "other",
        None => "absent",
    };
    let mid = match audio_attributes.clone().find(|attr| attr.key == "mid") {
        Some(attr) => match attr.value.as_deref() {
            Some(value)
                if !value.is_empty()
                    && value.len() <= 16
                    && value.bytes().all(|byte| byte.is_ascii_alphanumeric()) =>
            {
                value
            }
            _ => "redacted",
        },
        None => "absent",
    };
    let direction = audio_attributes.clone().find_map(sdp_direction);
    let session_direction = parsed.attributes.iter().find_map(sdp_direction);
    let (direction, direction_scope) = match (direction, session_direction) {
        (Some(direction), _) => (direction, "media"),
        (None, Some(direction)) => (direction, "session"),
        (None, None) => ("sendrecv", "default"),
    };
    let ssrcs = audio_attributes
        .clone()
        .filter(|attr| attr.key == "ssrc")
        .filter_map(|attr| {
            attr.value
                .as_deref()?
                .split_ascii_whitespace()
                .next()?
                .parse::<u32>()
                .ok()
        })
        .collect::<BTreeSet<_>>()
        .len();
    let payloads = audio
        .into_iter()
        .flat_map(|section| &section.media_name.formats)
        .filter_map(|text| text.parse::<u8>().ok())
        .filter(|&payload| payload < 128)
        .collect::<BTreeSet<_>>();
    let payloads = payloads.into_iter().collect::<Vec<_>>();
    let codec_mapping = |expected_pt, standard_name: &str, mono_name: &str| {
        let mapping = audio_attributes
            .clone()
            .filter_map(|attr| {
                if attr.key != "rtpmap" {
                    return None;
                }
                let mut tokens = attr.value.as_deref()?.split_ascii_whitespace();
                let pt = tokens.next()?.parse::<u8>().ok()?;
                (pt == expected_pt).then(|| tokens.next()).flatten()
            })
            .next();
        match mapping {
            Some(mapping) if mapping.eq_ignore_ascii_case(standard_name) => {
                standard_name.to_owned()
            }
            Some(mapping) if mapping.eq_ignore_ascii_case(mono_name) => mono_name.to_owned(),
            Some(_) => "other".into(),
            None => "absent".into(),
        }
    };
    let pcmu = codec_mapping(0, "PCMU/8000", "PCMU/8000/1");
    let pcma = codec_mapping(8, "PCMA/8000", "PCMA/8000/1");
    let rtcp_mux = audio_attributes.clone().any(|attr| attr.key == "rtcp-mux");
    format!(
        "candidates={candidate_count}, credentials={ice_credentials}, lite={ice_lite}, setup={setup}, \
         sections={active_sections}/{media_sections}, bundle={bundled}, mid={mid}, \
         direction={direction}({direction_scope}), ssrcs={ssrcs}, \
         payloads={payloads:?}, rtpmap0={pcmu}, rtpmap8={pcma}, rtcp-mux={rtcp_mux}"
    )
}

impl Drop for Media {
    fn drop(&mut self) {
        self.close();
    }
}

fn rtpmap(audio: &MediaDescription, payload_type: u8) -> Option<(&str, u32, Option<u16>)> {
    audio
        .attributes
        .iter()
        .filter(|attribute| attribute.key == "rtpmap")
        .find_map(|attribute| {
            let mut fields = attribute.value.as_deref()?.split_ascii_whitespace();
            if fields.next()?.parse::<u8>().ok()? != payload_type {
                return None;
            }
            let mut encoding = fields.next()?.split('/');
            let name = encoding.next()?;
            let clock = encoding.next()?.parse().ok()?;
            let channels = encoding.next().map(str::parse).transpose().ok()?;
            Some((name, clock, channels))
        })
}

fn payload_codec(audio: &MediaDescription, payload_type: u8) -> Option<AudioCodec> {
    let static_codec = match payload_type {
        0 => Some(AudioCodec::Pcmu),
        8 => Some(AudioCodec::Pcma),
        9 => Some(AudioCodec::G722),
        96..=127 => None,
        _ => return None,
    };
    let Some((name, rate, channels)) = rtpmap(audio, payload_type) else {
        return static_codec;
    };
    [
        AudioCodec::Opus,
        AudioCodec::G722,
        AudioCodec::Pcmu,
        AudioCodec::Pcma,
    ]
    .into_iter()
    .find(|&codec| {
        static_codec.is_none_or(|fixed| fixed == codec)
            && name.eq_ignore_ascii_case(codec.sdp_name())
            && rate == codec.rtp_rate()
            && channels.unwrap_or(1) == if codec == AudioCodec::Opus { 2 } else { 1 }
    })
}

impl AudioTrack {
    fn negotiation(&self) -> Option<AudioNegotiation> {
        self.negotiation
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn set_negotiation(&self, negotiation: Option<AudioNegotiation>) {
        *self
            .negotiation
            .write()
            .unwrap_or_else(|error| error.into_inner()) = negotiation;
    }

    fn binding(&self) -> Result<Arc<AudioBinding>> {
        self.binding
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .context("the audio track has no active transport")
    }
}

#[async_trait::async_trait]
impl TrackLocal for AudioTrack {
    async fn bind(
        &self,
        context: &TrackLocalContext,
    ) -> webrtc::error::Result<RTCRtpCodecParameters> {
        let voice = self
            .negotiation()
            .ok_or(webrtc::error::Error::ErrUnsupportedCodec)?
            .primary;
        let parameters = context
            .codec_parameters()
            .iter()
            .find(|parameters| {
                parameters.payload_type == voice.payload_type
                    && parameters
                        .capability
                        .mime_type
                        .eq_ignore_ascii_case(&voice.codec.capability().mime_type)
                    && parameters.capability.clock_rate == voice.codec.rtp_rate()
            })
            .ok_or(webrtc::error::Error::ErrUnsupportedCodec)?
            .clone();
        let dtmf = telephone_event_binding(context.codec_parameters(), voice.codec.rtp_rate());
        *self
            .binding
            .write()
            .unwrap_or_else(|error| error.into_inner()) = Some(Arc::new(AudioBinding {
            writer: RtpWriter::WebRtc(context.clone()),
            voice,
            dtmf,
        }));
        Ok(parameters)
    }

    async fn unbind(&self, context: &TrackLocalContext) -> webrtc::error::Result<()> {
        let mut binding = self
            .binding
            .write()
            .unwrap_or_else(|error| error.into_inner());
        if binding
            .as_ref()
            .is_some_and(|binding| matches!(&binding.writer, RtpWriter::WebRtc(writer) if writer.id() == context.id()))
        {
            *binding = None;
        }
        Ok(())
    }

    fn id(&self) -> &str {
        "audio"
    }

    fn rid(&self) -> Option<&str> {
        None
    }

    fn stream_id(&self) -> &str {
        "phone"
    }

    fn kind(&self) -> RTPCodecType {
        RTPCodecType::Audio
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

fn telephone_event_binding(
    codecs: &[RTCRtpCodecParameters],
    clock_rate: u32,
) -> Option<DtmfBinding> {
    codecs
        .iter()
        .find(|codec| {
            codec
                .capability
                .mime_type
                .eq_ignore_ascii_case(MIME_TYPE_TELEPHONE_EVENT)
                && codec.capability.clock_rate == clock_rate
        })
        .map(|codec| DtmfBinding {
            payload_type: codec.payload_type,
            events: dtmf_event_mask(&codec.capability.sdp_fmtp_line),
        })
}

fn dtmf_event_mask(fmtp: &str) -> u16 {
    if fmtp.trim().is_empty() {
        return u16::MAX;
    }
    let mut mask = 0;
    for range in fmtp.split(',') {
        let (first, last) = range.split_once('-').unwrap_or((range, range));
        if let (Ok(first), Ok(last)) = (first.trim().parse::<u8>(), last.trim().parse::<u8>()) {
            for event in first..=last.min(15) {
                mask |= 1 << event;
            }
        }
    }
    mask
}

impl DtmfEvent {
    fn packet(&self, binding: &AudioBinding, sequence_number: u16) -> Result<RtpPacket> {
        let dtmf = binding
            .dtmf
            .as_ref()
            .context("SIP peer did not negotiate a compatible telephone-event clock")?;
        let clock_step = (binding.voice.codec.rtp_rate() / 50) as u16;
        let duration = u16::from((self.index + 1).min(DTMF_TONE_FRAMES)) * clock_step;
        let end = if self.index + 1 >= DTMF_TONE_FRAMES {
            0x80
        } else {
            0
        };
        let [duration_hi, duration_lo] = duration.to_be_bytes();
        Ok(RtpPacket {
            header: Header {
                version: 2,
                marker: self.index == 0,
                payload_type: dtmf.payload_type,
                sequence_number,
                timestamp: self.timestamp,
                ssrc: binding.ssrc(),
                ..Default::default()
            },
            payload: bytes::Bytes::copy_from_slice(&[
                self.code,
                end | 10,
                duration_hi,
                duration_lo,
            ]),
        })
    }
}

impl AudioBinding {
    fn ssrc(&self) -> u32 {
        match &self.writer {
            RtpWriter::WebRtc(context) => context.ssrc(),
            RtpWriter::Classic(connection) => connection.ssrc(),
            #[cfg(test)]
            RtpWriter::Test(_) => 1,
        }
    }

    async fn write_rtp(&self, packet: &mut RtpPacket) -> Result<usize> {
        let context = match &self.writer {
            RtpWriter::WebRtc(context) => context,
            RtpWriter::Classic(connection) => return connection.send_rtp(packet).await,
            #[cfg(test)]
            RtpWriter::Test(packets) => {
                let (complete, wait_for_completion) = tokio::sync::oneshot::channel();
                packets.send((packet.header.clone(), complete))?;
                wait_for_completion.await?;
                return Ok(packet.payload.len());
            }
        };
        if let Some(mid) = context.mid()
            && let Some(extension) = context
                .header_extensions()
                .iter()
                .find(|extension| extension.uri == webrtc::sdp::extmap::SDES_MID_URI)
        {
            packet.header.set_extension(
                extension.id as u8,
                bytes::Bytes::copy_from_slice(mid.as_bytes()),
            )?;
        }
        Ok(context.write_stream().write_rtp(packet).await?)
    }
}

fn realtime_frames(
    mut pcm: mpsc::Receiver<Vec<i16>>,
    frame_samples: usize,
    mut device: MediaHold,
    port: Option<Arc<conference::Port>>,
) -> impl Stream<Item = [i16; MAX_FRAME_SAMPLES]> {
    let mut pending = Vec::new().into_iter();
    let mut capture = move || {
        let mut frame = [0; MAX_FRAME_SAMPLES];
        if device.discard_buffered() {
            pending = Vec::new().into_iter();
            // The input can contain more than a frame per chunk. Drop whole
            // chunks, bounded by the queue capacity even with a busy producer.
            for _ in 0..pcm.len() {
                let _ = pcm.try_recv();
            }
            return frame;
        }
        let mut filled = 0;
        // Bound the work per tick even if a producer fills the queue with empty chunks.
        for _ in 0..=PCM_INPUT_QUEUE {
            for sample in pending.by_ref().take(frame_samples - filled) {
                frame[filled] = sample;
                filled += 1;
            }
            if filled == frame_samples {
                break;
            }
            let Ok(chunk) = pcm.try_recv() else { break };
            pending = chunk.into_iter();
        }
        frame
    };
    stream::iter(std::iter::repeat_with(move || match &port {
        Some(port) => port.tick(&mut capture),
        None => capture(),
    }))
}

impl MediaPlayer {
    fn audio_codec(&self) -> Result<AudioCodec> {
        self.track
            .negotiation()
            .map(|negotiation| negotiation.primary.codec)
            .context("the audio codec has not been negotiated")
    }

    pub fn with_rtp_lead_in(mut self, frames: usize) -> Self {
        self.lead_in_frames = frames;
        self
    }

    /// Play a finite clip. Holding the call interrupts playback with an error.
    pub async fn play(&self, pcm: &[i16]) -> Result<()> {
        if pcm.is_empty() {
            return Ok(());
        }
        let frame_samples = self.audio_codec()?.pcm_rate() as usize / 50;
        self.play_frames(stream::iter(pcm.chunks(frame_samples)), |_| {})
            .await
    }

    /// Play a source until closed. Holding the call interrupts this source and
    /// drops its buffered audio. Use `Media::open_pcm` for a persistent port.
    pub async fn play_stream(&self, pcm: mpsc::Receiver<Vec<i16>>) -> Result<()> {
        self.play_stream_with_start(pcm, |_| {}).await
    }

    /// Queue a complete DTMF sequence for the active audio stream.
    pub fn queue_dtmf(&self, sequence: &str) -> Result<()> {
        ensure!(!self.stop.is_cancelled(), "the media connection is closed");
        let mut hold = self.hold.subscribe();
        ensure!(!hold.is_held(), "cannot send DTMF while on hold");
        ensure!(
            (1..=32).contains(&sequence.len()),
            "DTMF needs 1 to 32 digits"
        );
        let binding = self.track.binding()?;
        let dtmf = binding
            .dtmf
            .as_ref()
            .context("SIP peer did not negotiate a compatible telephone-event clock")?;
        let codes = sequence
            .chars()
            .map(|digit| {
                let mut text = [0; 4];
                let code =
                    rsipstack::sip::event_packages::dtmf_char_code(digit.encode_utf8(&mut text))
                        .context("DTMF accepts 0-9, *, # and A-D")?;
                ensure!(
                    dtmf.events & (1 << code) != 0,
                    "SIP peer does not support DTMF {digit}"
                );
                Ok(code)
            })
            .collect::<Result<Vec<_>>>()?;
        self.dtmf
            .try_send(QueuedDigits { hold, codes })
            .context("the DTMF queue is unavailable")
    }

    /// Like `play_stream`, reporting the number of lead-in frames immediately
    /// before queuing the first source frame.
    pub async fn play_stream_with_start(
        &self,
        pcm: mpsc::Receiver<Vec<i16>>,
        on_first_audio: impl FnOnce(usize),
    ) -> Result<()> {
        let frame_samples = self.audio_codec()?.pcm_rate() as usize / 50;
        let frames = stream::unfold(
            (pcm, Vec::new().into_iter()),
            move |(mut pcm, mut pending)| async move {
                let mut frame = [0; MAX_FRAME_SAMPLES];
                let mut filled = 0;
                while filled < frame_samples {
                    if pending.len() == 0 {
                        let Some(chunk) = pcm.recv().await else { break };
                        pending = chunk.into_iter();
                    }
                    for sample in pending.by_ref().take(frame_samples - filled) {
                        frame[filled] = sample;
                        filled += 1;
                    }
                }
                (filled > 0).then_some((frame, (pcm, pending)))
            },
        );
        self.play_frames(frames, on_first_audio).await
    }

    async fn play_frames<S>(&self, frames: S, on_first_audio: impl FnOnce(usize)) -> Result<()>
    where
        S: Stream,
        S::Item: AsRef<[i16]>,
    {
        // Finite playback and push streams may have unbounded prebuffered
        // samples. Interrupt them on hold. The live open_pcm driver has its
        // own bounded queues and stays attached for the lifetime of the call.
        let mut hold = self.hold.subscribe();
        ensure!(!hold.is_held(), "cannot start playback while on hold");
        tokio::select! {
            biased;
            () = self.stop.cancelled() => bail!("the media connection is closed"),
            _ = hold.changed() => bail!("playback interrupted by hold"),
            result = async {
                let mut clock = self.clock.lock().await;
                self.send_frames(&mut clock, frames, on_first_audio).await
            } => result,
        }
    }

    async fn send_frames<S>(
        &self,
        clock: &mut RtpClock,
        frames: S,
        on_first_audio: impl FnOnce(usize),
    ) -> Result<()>
    where
        S: Stream,
        S::Item: AsRef<[i16]>,
    {
        let binding = self.track.binding()?;
        let codec = binding.voice.codec;
        let ssrc = binding.ssrc();
        let frame_samples = codec.pcm_rate() as usize / 50;
        let rtp_ticks = codec.rtp_rate() / 50;
        let silence = [0; MAX_FRAME_SAMPLES];
        pin_mut!(frames);
        let mut first = if self.lead_in_frames == 0 {
            let Some(first) = self.next_frame(&mut frames).await? else {
                return Ok(());
            };
            Some(first)
        } else {
            None
        };
        let start = Instant::now().max(clock.next_send_at);
        let mut timestamp = ssrc.wrapping_add(
            (start.duration_since(clock.epoch).as_micros() * u128::from(codec.rtp_rate())
                / 1_000_000) as u32,
        );
        let payload_type = binding.voice.payload_type;
        let mut prompt_encoder;
        let encoder = if codec == AudioCodec::G722 {
            clock
                .g722_encoder
                .take_if(|(previous_ssrc, _)| *previous_ssrc != ssrc);
            let (_, encoder) = clock
                .g722_encoder
                .get_or_insert_with(|| (ssrc, codec.encoder()));
            encoder
        } else {
            clock.g722_encoder = None;
            prompt_encoder = codec.encoder();
            &mut prompt_encoder
        };
        let mut g722_buffer = (codec == AudioCodec::G722).then(BytesMut::new);
        let mut marker = true;
        let mut dtmf_sequence = Vec::new().into_iter();
        let mut dtmf_event = None;
        let mut dtmf_gap = false;
        let mut hold = self.hold.subscribe();
        let mut send = async |frame: &[i16], scheduled_at: Instant| -> Result<Instant> {
            if hold.discard_buffered() {
                // A silence period advances media time, not the RTP packet
                // sequence. Mark the first speech packet after the gap.
                marker = true;
                dtmf_event = None;
                dtmf_gap = false;
                dtmf_sequence = Vec::new().into_iter();
                timestamp = timestamp.wrapping_add(rtp_ticks);
                clock.next_send_at =
                    (scheduled_at + FRAME_DURATION).max(Instant::now() + MIN_FRAME_SPACING);
                return Ok(clock.next_send_at);
            }
            if dtmf_event.is_none() && !dtmf_gap {
                while dtmf_sequence.len() == 0
                    && let Ok(mut sequence) = clock.dtmf.try_recv()
                {
                    if !sequence.hold.discard_buffered() {
                        dtmf_sequence = sequence.codes.into_iter();
                    }
                }
                dtmf_event = dtmf_sequence.next().map(|code| DtmfEvent {
                    code,
                    timestamp,
                    index: 0,
                });
            }
            let mut packet = if let Some(event) = &mut dtmf_event {
                let packet = event.packet(&binding, clock.sequence)?;
                event.index += 1;
                if event.index == DTMF_TONE_FRAMES + DTMF_END_PACKETS - 1 {
                    dtmf_event = None;
                    dtmf_gap = true;
                }
                marker = true;
                packet
            } else {
                let payload = if let Some(buffer) = &mut g722_buffer {
                    // The 64 kbit/s G.722 mode emits one byte per sample pair.
                    buffer.resize(frame.len().div_ceil(2), 0);
                    let written = encoder
                        .encode_into(frame, buffer)
                        .context("could not encode an audio frame")?;
                    buffer.truncate(written);
                    std::mem::take(buffer).freeze()
                } else {
                    encoder.encode(frame).into()
                };
                let packet = RtpPacket {
                    header: Header {
                        version: 2,
                        marker,
                        payload_type,
                        sequence_number: clock.sequence,
                        timestamp,
                        ssrc,
                        ..Default::default()
                    },
                    payload,
                };
                marker = false;
                dtmf_gap = false;
                packet
            };
            ensure!(
                !packet.payload.is_empty(),
                "could not encode an audio frame"
            );
            // The write can protect or send the packet before it finishes. If
            // playback is dropped, the next prompt must start with a fresh slot.
            clock.sequence = clock.sequence.wrapping_add(1);
            clock.next_send_at =
                (scheduled_at + FRAME_DURATION).max(Instant::now() + MIN_FRAME_SPACING);
            let bytes = binding.write_rtp(&mut packet).await?;
            ensure!(bytes != 0, "the audio track has no active transport");
            for observer in self
                .observers
                .read()
                .unwrap_or_else(|error| error.into_inner())
                .iter()
            {
                observer.on_egress(&packet);
                observer.on_send_complete(packet.header.payload_type);
            }
            if packet.header.payload_type == payload_type
                && let Some(buffer) = &mut g722_buffer
            {
                // A transport or observer may still own a copy of the payload.
                *buffer = std::mem::take(&mut packet.payload)
                    .try_into_mut()
                    .unwrap_or_default();
            }
            timestamp = timestamp.wrapping_add(rtp_ticks);
            // Stay on the 20 ms grid while limiting catch-up after a late wake.
            clock.next_send_at = clock.next_send_at.max(Instant::now() + MIN_FRAME_SPACING);
            Ok(clock.next_send_at)
        };

        let mut send_at = start;
        let mut lead_sent = 0;
        if self.lead_in_frames != 0 {
            let next = frames.next();
            pin_mut!(next);
            loop {
                self.wait_tick(send_at).await?;
                if first.is_none() {
                    match next.as_mut().now_or_never() {
                        Some(Some(frame)) => first = Some(frame),
                        Some(None) => return Ok(()),
                        None => {}
                    }
                }
                if lead_sent >= self.lead_in_frames && first.is_some() {
                    break;
                }
                send_at = send(&silence[..frame_samples], send_at).await?;
                lead_sent += 1;
            }
        } else {
            self.wait_tick(send_at).await?;
        }

        on_first_audio(lead_sent);
        let mut chunk = first;
        while let Some(samples) = chunk {
            let mut frame = [0; MAX_FRAME_SAMPLES];
            let samples = samples.as_ref();
            let samples = &samples[..samples.len().min(frame_samples)];
            frame[..samples.len()].copy_from_slice(samples);
            send_at = send(&frame[..frame_samples], send_at).await?;
            self.wait_tick(send_at).await?;
            chunk = self.next_frame(&mut frames).await?;
        }
        Ok(())
    }

    async fn wait_tick(&self, deadline: Instant) -> Result<()> {
        tokio::select! {
            biased;
            () = self.stop.cancelled() => bail!("the media connection is closed"),
            result = wait_rtp_deadline(deadline) => result,
        }
    }

    async fn next_frame<S: Stream + Unpin>(&self, frames: &mut S) -> Result<Option<S::Item>> {
        tokio::select! {
            biased;
            () = self.stop.cancelled() => bail!("the media connection is closed"),
            frame = frames.next() => Ok(frame),
        }
    }
}

#[cfg(windows)]
async fn wait_rtp_deadline(deadline: Instant) -> Result<()> {
    if deadline > Instant::now() {
        // Rust's Windows sleep uses a high-resolution waitable timer when available.
        let deadline = deadline.into_std();
        tokio::task::spawn_blocking(move || {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if !remaining.is_zero() {
                std::thread::sleep(remaining);
            }
        })
        .await
        .context("RTP timer task failed")?;
    }
    Ok(())
}

#[cfg(not(windows))]
async fn wait_rtp_deadline(deadline: Instant) -> Result<()> {
    tokio::time::sleep_until(deadline).await;
    Ok(())
}

enum ReceiveDecoder {
    G711 {
        decoder: Box<dyn Decoder>,
        previous: Option<i16>,
    },
    G722 {
        decoder: Box<dyn Decoder>,
        downsample: Option<BoxedResampler>,
    },
    Opus {
        decoder: Box<opus_rs::OpusDecoder>,
        samples: Vec<f32>,
    },
}

impl ReceiveDecoder {
    fn new(codec: AudioCodec, pcm_rate: u32) -> Result<Self> {
        let decoder = match codec {
            AudioCodec::Pcmu => create_decoder(CodecType::PCMU),
            AudioCodec::Pcma => create_decoder(CodecType::PCMA),
            AudioCodec::G722 => {
                let decoder = create_decoder(CodecType::G722);
                let rate = decoder.sample_rate();
                let downsample = (rate != pcm_rate)
                    .then(|| BoxedResampler::new(rate as usize, pcm_rate as usize))
                    .transpose()?;
                return Ok(Self::G722 {
                    decoder,
                    downsample,
                });
            }
            AudioCodec::Opus => {
                let decoder =
                    opus_rs::OpusDecoder::new(pcm_rate as i32, 1).map_err(anyhow::Error::msg)?;
                let sample_capacity = pcm_rate as usize * MAX_OPUS_PACKET_MS / 1_000;
                return Ok(Self::Opus {
                    decoder: Box::new(decoder),
                    samples: vec![0.0; sample_capacity],
                });
            }
        };
        Ok(Self::G711 {
            decoder,
            previous: None,
        })
    }

    fn decode(&mut self, payload: &[u8], pcm_rate: u32) -> Option<Vec<i16>> {
        match self {
            Self::G722 {
                decoder,
                downsample,
            } => {
                let decoded = decoder.decode(payload);
                Some(match downsample {
                    Some(resampler) => resampler.resample(&decoded),
                    None => decoded,
                })
            }
            Self::Opus { decoder, samples } => {
                // A mono decoder handles both mono and stereo Opus packets.
                let count = decoder.decode(payload, samples.len(), samples).ok()?;
                Some(
                    samples[..count]
                        .iter()
                        .map(|sample| (sample * 32_768.0).round() as i16)
                        .collect(),
                )
            }
            Self::G711 { decoder, previous } => {
                let decoded = decoder.decode(payload);
                if decoder.sample_rate() == pcm_rate {
                    return Some(decoded);
                }
                // Normalize alternate G.711 to the selected 16 kHz PCM port,
                // preserving the interpolation state across packets.
                let mut wideband = Vec::with_capacity(decoded.len() * 2);
                for sample in decoded {
                    let before = previous.replace(sample).unwrap_or(sample);
                    wideband.push(((i32::from(before) + i32::from(sample)) / 2) as i16);
                    wideband.push(sample);
                }
                Some(wideband)
            }
        }
    }
}

impl RtpSource {
    async fn read(&self, buffer: &mut [u8]) -> Result<RtpPacket> {
        match self {
            Self::WebRtc(track) => Ok(track.read(buffer).await?.0),
            Self::Classic(connection) => connection.recv_rtp().await,
        }
    }
}

async fn receive_pcm(
    source: RtpSource,
    stop: CancellationToken,
    mut sink: MediaSink,
    negotiation: AudioNegotiation,
    dtmf_binding: Option<DtmfBinding>,
) {
    let pcm_rate = negotiation.primary.codec.pcm_rate();
    let decoders = negotiation
        .receive
        .into_iter()
        .map(|payload| {
            Ok((
                payload.payload_type,
                ReceiveDecoder::new(payload.codec, pcm_rate)?,
            ))
        })
        .collect::<Result<Vec<_>>>();
    let mut decoders = match decoders {
        Ok(decoders) => decoders,
        Err(error) => {
            log::error!("could not initialize audio decoder: {error:#}");
            return;
        }
    };
    let mut buffer = [0; 1500];
    let mut dtmf = DtmfReceiver::default();
    loop {
        let packet = tokio::select! {
            packet = source.read(&mut buffer) => packet,
            () = stop.cancelled() => return,
        };
        let Ok(packet) = packet else {
            return;
        };
        // A slow observer or decoder may span a join or split. Never
        // deliver a private packet to a different set of listeners.
        let route = sink
            .port
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .upgrade()
            .map(|port| (port.revision(), port));
        if sink.hold.is_held() {
            // Keep consuming SRTP, including duplicate event end packets.
            // Remember held digits so a retransmission cannot surface later.
            if let Some(binding) = dtmf_binding
                && binding.payload_type == packet.header.payload_type
            {
                dtmf.receive(&packet, binding.events).for_each(drop);
            }
            continue;
        }
        for observer in sink
            .observers
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
        {
            observer.on_ingress(&packet);
        }
        if let Some(binding) = dtmf_binding
            && binding.payload_type == packet.header.payload_type
        {
            if let Some(sender) = sink.dtmf.upgrade() {
                for digit in dtmf.receive(&packet, binding.events) {
                    let _ = sender.send(digit);
                }
            }
            continue;
        }
        if !packet.payload.is_empty()
            && let Some((_, decoder)) = decoders
                .iter_mut()
                .find(|(pt, _)| *pt == packet.header.payload_type)
            && let Some(decoded) = decoder.decode(&packet.payload, pcm_rate)
            && !decoded.is_empty()
        {
            if let Some((revision, port)) = route {
                port.receive_at(revision, &decoded);
            }
            if let Some(subscribers) = sink.subscribers.upgrade()
                && subscribers.receiver_count() != 0
            {
                let _ = subscribers.send(Arc::from(decoded.as_slice()));
            }
            let _ = sink.pcm.try_send(decoded);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestPackets = mpsc::UnboundedReceiver<(Header, tokio::sync::oneshot::Sender<()>)>;

    fn test_player() -> (MediaPlayer, TestPackets) {
        let (send_packet, packets) = mpsc::unbounded_channel();
        let voice = AudioPayload {
            codec: AudioCodec::Pcma,
            payload_type: AudioCodec::Pcma.payload_type(),
        };
        let track = Arc::new(AudioTrack {
            negotiation: RwLock::new(Some(AudioNegotiation {
                primary: voice,
                receive: vec![voice],
            })),
            binding: RwLock::new(Some(Arc::new(AudioBinding {
                writer: RtpWriter::Test(send_packet),
                voice,
                dtmf: Some(DtmfBinding {
                    payload_type: DTMF_8KHZ_PT,
                    events: u16::MAX,
                }),
            }))),
        });
        let (dtmf, digits) = mpsc::channel(1);
        let epoch = Instant::now();
        let player = MediaPlayer {
            hold: HoldControl::new(),
            track,
            observers: RtpObservers::default(),
            stop: CancellationToken::new(),
            clock: Arc::new(Mutex::new(RtpClock {
                epoch,
                next_send_at: epoch,
                sequence: u16::MAX,
                dtmf: digits,
                g722_encoder: None,
            })),
            dtmf,
            lead_in_frames: 0,
        };
        (player, packets)
    }

    #[tokio::test]
    async fn hold_discards_partial_chunks_and_queued_microphone_frames() -> Result<()> {
        let control = HoldControl::new();
        let (input, pcm) = mpsc::channel(PCM_INPUT_QUEUE);
        let mut frames = realtime_frames(pcm, 160, control.subscribe(), None);
        input.send(vec![100; 960]).await?;
        assert_eq!(frames.next().await.unwrap()[0], 100);
        control.local.send_replace(true);
        input.send(vec![200; 960]).await?;
        // Simulate a quick hold and resume between two 20 ms ticks.
        control.local.send_replace(false);
        assert_eq!(frames.next().await.unwrap(), [0; MAX_FRAME_SAMPLES]);
        input.send(vec![300; 160]).await?;
        assert_eq!(&frames.next().await.unwrap()[..160], &[300; 160]);
        assert_eq!(frames.next().await.unwrap(), [0; MAX_FRAME_SAMPLES]);
        Ok(())
    }

    #[tokio::test]
    async fn hold_interrupts_prebuffered_streams_and_releases_the_sender() -> Result<()> {
        let (player, _packets) = test_player();
        let (input, pcm) = mpsc::channel(1);
        input.send(vec![1_000; 40]).await?;
        let mut prompt = std::pin::pin!(player.play_stream(pcm));
        assert!(prompt.as_mut().now_or_never().is_none());
        player.hold.local.send_replace(true);
        assert!(prompt.await.is_err());
        assert!(input.is_closed());
        assert!(player.clock.try_lock().is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn hold_cancels_running_and_queued_digits_without_resetting_rtp() -> Result<()> {
        let (player, mut packets) = test_player();
        player.queue_dtmf("12")?;
        let drive = async {
            let mut clock = player.clock.lock().await;
            let frames = stream::repeat([0_i16; PHONE_RATE / 50]);
            player.send_frames(&mut clock, frames, |_| {}).await
        };
        let check = async {
            let (first, complete) = packets.recv().await.context("missing first digit")?;
            assert_eq!(first.payload_type, DTMF_8KHZ_PT);
            player.queue_dtmf("34")?;
            player.hold.remote.send_replace(true);
            assert!(player.queue_dtmf("5").is_err());
            complete.send(()).unwrap();
            assert!(timeout(FRAME_DURATION * 3, packets.recv()).await.is_err());
            player.hold.remote.send_replace(false);
            let (next, _complete) = packets.recv().await.context("missing resumed voice")?;
            assert_eq!(next.payload_type, AudioCodec::Pcma.payload_type());
            assert_eq!(next.sequence_number, first.sequence_number.wrapping_add(1));
            assert!(next.marker);
            assert!(next.timestamp.wrapping_sub(first.timestamp) >= 2 * 160);
            Ok::<_, anyhow::Error>(())
        };
        tokio::select! {
            result = drive => bail!("RTP driver ended while held: {result:?}"),
            result = timeout(Duration::from_secs(2), check) => result?,
        }
    }

    #[tokio::test]
    async fn resumed_playback_uses_a_fresh_rtp_slot_after_a_cancelled_write() -> Result<()> {
        tokio::time::timeout(Duration::from_secs(2), async {
            let (player, mut packets) = test_player();
            let frame = [2_000; PHONE_RATE / 50];
            let mut interrupted = Box::pin(player.play(&frame));
            let (first, complete_first) = tokio::select! {
                packet = packets.recv() => packet.context("missing first RTP packet")?,
                result = &mut interrupted => bail!("first write completed before cancellation: {result:?}"),
            };
            // The packet has reached the transport, but the write is still waiting for completion.
            drop(interrupted);
            assert!(complete_first.is_closed());

            let receive_next = async {
                let (next, complete_next) = packets.recv().await.context("missing resumed RTP packet")?;
                complete_next.send(()).map_err(|_| anyhow::anyhow!("resumed write was cancelled"))?;
                Ok::<_, anyhow::Error>(next)
            };
            let ((), next) = tokio::try_join!(player.play(&frame), receive_next)?;
            assert_eq!(next.sequence_number, first.sequence_number.wrapping_add(1));
            let elapsed_ticks = next.timestamp.wrapping_sub(first.timestamp);
            assert!(
                (AudioCodec::Pcma.rtp_rate() / 50..u32::MAX / 2).contains(&elapsed_ticks),
                "the resumed packet reused the previous RTP time slot"
            );
            Ok(())
        })
        .await
        .context("cancelled RTP write regression test timed out")?
    }

    #[test]
    fn g722_receive_matches_a_narrowband_pcm_port() -> Result<()> {
        let mut encoder = AudioCodec::G722.encoder();
        let mut decoder = ReceiveDecoder::new(AudioCodec::G722, PHONE_RATE as u32)?;
        let frame = [2_000; MAX_FRAME_SAMPLES];

        for _ in 0..3 {
            let packet = encoder.encode(&frame);
            let decoded = decoder
                .decode(&packet, PHONE_RATE as u32)
                .context("no decoded G.722 audio")?;
            assert_eq!(decoded.len(), PHONE_RATE / 50);
            assert!(decoded.iter().any(|&sample| sample > 1_000));
        }
        Ok(())
    }
}
