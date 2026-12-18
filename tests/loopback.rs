use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use futures_util::{SinkExt, StreamExt};
use rsipstack::dialog::authenticate::verify_digest;
use rsipstack::sip::{Header, Headers, Method, Request, Response, SipMessage, StatusCode, typed};
#[cfg(feature = "classic-sip")]
use rsipstack::transport::connection::KEEPALIVE_RESPONSE;
use rsipstack::transport::stream::{SipCodec, SipCodecType};
use rustls::pki_types::PrivatePkcs8KeyDer;
use sip_tapi_rs::call_service::{CallService, Command, Event, LocalCommand, Notification, State};
use sip_tapi_rs::config::{AudioCodec, Config, SipConfig};
use sip_tapi_rs::media::{Media, MediaPlayer, PcmIo, PeerConnectionState, RtpObserver, RtpPacket};
use sip_tapi_rs::sip::{Call, SipClient, TlsRegistration};
use tempfile::TempDir;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{Request as Upgrade, Response as Upgraded};
use tokio_tungstenite::tungstenite::http::header::{ORIGIN, SEC_WEBSOCKET_PROTOCOL};
use tokio_util::codec::FramedRead;
use tokio_util::sync::CancellationToken;
use webrtc::api::APIBuilder;
use webrtc::api::media_engine::MediaEngine;
use webrtc::api::setting_engine::SettingEngine;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::rtp::header::Header as RtpHeader;
use webrtc::rtp_transceiver::RTCRtpTransceiverInit;
use webrtc::rtp_transceiver::rtp_codec::{
    RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType,
};
use webrtc::rtp_transceiver::rtp_transceiver_direction::RTCRtpTransceiverDirection;
use webrtc::track::track_local::TrackLocalWriter;
use webrtc::track::track_local::track_local_static_rtp::TrackLocalStaticRTP;

const PASSWORD: &str = "loopback-secret";
const NONCE: &str = "local-loopback-nonce";
const REALM: &str = "example.invalid";
const TEST_DEADLINE: Duration = Duration::from_secs(45);
const LEAD_IN_FRAMES: usize = 4;

struct Pair {
    alice: SipClient,
    bob: SipClient,
    alice_call: Call,
    bob_call: Call,
    proxy: JoinHandle<Result<[u32; 2]>>,
    guest_caller: bool,
    _cert_files: TempDir,
}

impl Pair {
    async fn connect(codec: AudioCodec, guest_caller: bool) -> Result<Self> {
        Self::connect_media(
            Media::new(&[], codec).await?,
            Media::new(&[], codec).await?,
            guest_caller,
        )
        .await
    }

    async fn connect_with_codecs(alice: &[AudioCodec], bob: &[AudioCodec]) -> Result<Self> {
        Self::connect_media(
            Media::with_codecs(&[], alice).await?,
            Media::with_codecs(&[], bob).await?,
            false,
        )
        .await
    }

    async fn connect_media(
        alice_media: Media,
        bob_media: Media,
        guest_caller: bool,
    ) -> Result<Self> {
        let (config, cert_files, proxy) = proxy().await?;
        let bob_config = SipConfig {
            address: "sip:bob@example.invalid".into(),
            auth_user: Some("bob-auth".into()),
            ..config.clone()
        };
        let connect_alice = async {
            if guest_caller {
                SipClient::connect_guest(&config).await
            } else {
                SipClient::connect(&config, PASSWORD.into(), false).await
            }
        };
        let (alice, mut bob) = tokio::try_join!(
            connect_alice,
            SipClient::connect(&bob_config, PASSWORD.into(), true),
        )?;
        let (alice_call, bob_call) = tokio::try_join!(
            alice.dial("sip:bob@example.invalid", alice_media),
            bob.answer_next(bob_media),
        )?;
        Ok(Self {
            alice,
            bob,
            alice_call,
            bob_call,
            proxy,
            guest_caller,
            _cert_files: cert_files,
        })
    }

    #[cfg(feature = "classic-sip")]
    async fn connect_classic(
        alice_codecs: &[AudioCodec],
        bob_codecs: &[AudioCodec],
    ) -> Result<Self> {
        let (listener, acceptor, config, cert_files) = local_registrar().await?;
        let port = listener.local_addr()?.port();
        let proxy = tokio::spawn(classic_proxy(listener, acceptor));
        let bob_config = SipConfig {
            address: "sip:bob@example.invalid".into(),
            auth_user: Some("bob-auth".into()),
            ..config.clone()
        };
        let (alice, mut bob) = tokio::try_join!(
            SipClient::connect_tls(&config, "127.0.0.1", port, PASSWORD.into(), false),
            SipClient::connect_tls(&bob_config, "127.0.0.1", port, PASSWORD.into(), true),
        )?;
        let (alice_media, bob_media) = tokio::try_join!(
            alice.create_media(&[], alice_codecs),
            bob.create_media(&[], bob_codecs),
        )?;
        let (alice_call, bob_call) = tokio::try_join!(
            alice.dial("sip:bob@example.invalid", alice_media),
            bob.answer_next(bob_media),
        )?;
        Ok(Self {
            alice,
            bob,
            alice_call,
            bob_call,
            proxy,
            guest_caller: false,
            _cert_files: cert_files,
        })
    }

    async fn finish(mut self) -> Result<()> {
        let frame_size = self.alice_call.media.pcm_sample_rate()? as usize / 50;
        self.bob_call.hangup().await?;
        timeout(Duration::from_secs(5), self.alice_call.ended())
            .await
            .context("remote BYE did not end the call")?;
        ensure!(
            self.alice_call.has_ended(),
            "caller stayed in the dialog after BYE"
        );
        let silence = vec![0; frame_size];
        ensure!(
            self.alice_call.media.player().play(&silence).await.is_err(),
            "audio stayed open after remote hangup"
        );
        tokio::try_join!(self.alice.close(), self.bob.close())?;
        let mut registered = self.proxy.await??;
        registered.sort_unstable();
        assert_eq!(registered, [if self.guest_caller { 0 } else { 2 }, 2]);
        Ok(())
    }
}

#[tokio::test]
async fn call_service_routes_addressed_and_local_commands_without_headset() -> Result<()> {
    timeout(TEST_DEADLINE, async {
        let (sip, _cert_files, proxy) = proxy().await?;
        let bob_config = SipConfig {
            address: "sip:bob@example.invalid".into(),
            auth_user: Some("bob-auth".into()),
            ..sip.clone()
        };
        let config = Config {
            sip,
            audio_codecs: None,
            audio_codec: Some(AudioCodec::Pcmu),
            ice_servers: Vec::new(),
        };
        let (alice, mut bob) = tokio::try_join!(
            SipClient::connect(&config.sip, PASSWORD.into(), true),
            SipClient::connect(&bob_config, PASSWORD.into(), true),
        )?;

        let (addressed, addressed_rx) = mpsc::channel(4);
        let (local, local_rx) = mpsc::channel(4);
        let (events, mut observed) = broadcast::channel(8);
        let (pcm_ready, mut pcm_ports) = mpsc::unbounded_channel();
        let service = CallService::new(addressed_rx, local_rx, events, CancellationToken::new());
        let run = service.run(
            alice,
            &config,
            |media| {
                let (ports, driver) = media.open_pcm()?;
                pcm_ready
                    .send(ports)
                    .context("test no longer accepts audio ports")?;
                Ok(driver)
            },
            |_| {},
        );

        let drive = async {
            addressed
                .send(Command::Dial {
                    id: 23,
                    number: "200".into(),
                })
                .await?;
            let bob_media = Media::new(&[], AudioCodec::Pcmu).await?;
            let (rtp_sender, mut rtp_packets) = mpsc::unbounded_channel();
            bob_media.observe_rtp(Arc::new(IncomingRtp(rtp_sender)));
            let mut call = bob.answer_next(bob_media).await?;
            for state in [State::Dialing, State::Ringback, State::Connected] {
                assert_eq!(
                    observed.recv().await?,
                    Event {
                        id: 23,
                        state,
                        number: "200".into()
                    }
                );
            }
            let mut alice_pcm = pcm_ports.recv().await.context("missing Alice PCM ports")?;
            let mut bob_tap = call.media.subscribe_pcm();
            let (mut bob_pcm, bob_driver) = call.media.open_pcm()?;
            assert!(call.media.open_pcm().is_err(), "opened a second PCM sender");
            let exchange = async {
                assert_eq!(alice_pcm.sample_rate, 8_000);
                assert_eq!(bob_pcm.sample_rate, 8_000);
                check_samples(alice_pcm.output.recv().await?, 0);
                check_samples(bob_pcm.output.recv().await?, 0);

                alice_pcm.input.send(vec![3_000; 160]).await?;
                bob_pcm.input.send(vec![-5_000; 160]).await?;
                tokio::try_join!(
                    check_pcm_signal(&mut alice_pcm.output, -5_000),
                    check_pcm_signal(&mut bob_pcm.output, 3_000),
                )?;
                check_pcm_signal(&mut bob_tap, 3_000).await?;

                // Let the idle subscriber fall behind without blocking the main receiver.
                for _ in 0..40 {
                    check_samples(bob_pcm.output.recv().await?, 0);
                }
                assert!(matches!(
                    bob_tap.try_recv(),
                    Err(broadcast::error::TryRecvError::Lagged(_))
                ));

                // Continue sending timed silence and DTMF after the source disconnects.
                drop(alice_pcm.input);
                local.send(LocalCommand::Dtmf("#".into())).await?;
                loop {
                    let packet = rtp_packets.recv().await.context("missing idle RTP")?;
                    if packet.header.payload_type == 101 {
                        assert_eq!(packet.payload.len(), 4);
                        assert_eq!(packet.payload[0], 11, "expected the # event");
                        break;
                    }
                }
                Ok::<_, anyhow::Error>(())
            };
            timeout(Duration::from_secs(5), async {
                tokio::select! {
                    result = exchange => result,
                    result = bob_driver => {
                        result?;
                        anyhow::bail!("Bob's PCM driver ended during the call")
                    }
                }
            })
            .await
            .context("headless PCM exchange timed out")??;

            // Both dialogs are routed to Bob by this two-endpoint proxy.
            // A second outbound call must park the first, not replace it.
            addressed
                .send(Command::Dial {
                    id: 24,
                    number: "201".into(),
                })
                .await?;
            expect_state(&mut observed, 23, State::Held).await?;
            let mut consultation = bob
                .answer_next(Media::new(&[], AudioCodec::Pcmu).await?)
                .await?;
            for state in [State::Dialing, State::Ringback, State::Connected] {
                expect_state(&mut observed, 24, state).await?;
            }
            let _consultation_pcm = pcm_ports
                .recv()
                .await
                .context("missing consultation ports")?;
            assert!(call.media.subscribe_hold().is_held());
            addressed
                .send(Command::Dial {
                    id: 25,
                    number: "202".into(),
                })
                .await?;
            expect_state(&mut observed, 25, State::Disconnected).await?;
            assert!(!call.has_ended() && !consultation.has_ended());

            addressed.send(Command::Drop { id: 24 }).await?;
            expect_state(&mut observed, 24, State::Disconnected).await?;
            consultation.ended().await;
            drop(consultation);
            addressed.send(Command::Resume { id: 23 }).await?;
            expect_state(&mut observed, 23, State::Connected).await?;
            assert!(!call.media.subscribe_hold().is_held());

            // A declined consultation must restore the original conversation
            // without a manual resume and without allocating new audio ports.
            addressed
                .send(Command::Dial {
                    id: 26,
                    number: "203".into(),
                })
                .await?;
            expect_state(&mut observed, 23, State::Held).await?;
            expect_state(&mut observed, 26, State::Dialing).await?;
            let pending = bob.next_offer().await?;
            expect_state(&mut observed, 26, State::Ringback).await?;
            pending.reject()?;
            expect_state(&mut observed, 26, State::Disconnected).await?;
            expect_state(&mut observed, 23, State::Connected).await?;
            assert!(!call.media.subscribe_hold().is_held());
            assert!(matches!(
                pcm_ports.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));

            local.send(LocalCommand::Hangup).await?;
            timeout(Duration::from_secs(5), call.ended())
                .await
                .context("local hangup did not reach Bob")?;
            assert!(call.has_ended());
            timeout(Duration::from_secs(5), async {
                while !matches!(
                    bob_tap.recv().await,
                    Err(broadcast::error::RecvError::Closed)
                ) {}
            })
            .await
            .context("PCM subscription stayed open after hangup")?;
            assert_eq!(
                observed.recv().await?,
                Event {
                    id: 23,
                    state: State::Disconnected,
                    number: "200".into(),
                }
            );
            drop(call);

            let reply_to_offer = async {
                let offer = observed.recv().await?;
                assert_eq!(offer.state, State::Offering);
                assert!(offer.id >= (1 << 31));
                addressed.send(Command::Answer { id: offer.id }).await?;
                assert_eq!(
                    observed.recv().await?,
                    Event {
                        state: State::Connected,
                        ..offer.clone()
                    },
                );
                Ok::<_, anyhow::Error>(offer)
            };
            let dial_back = bob.dial(
                "sip:alice@example.invalid",
                Media::new(&[], AudioCodec::Pcmu).await?,
            );
            let (mut incoming, offer) = tokio::try_join!(dial_back, reply_to_offer)?;
            incoming.hangup().await?;
            assert_eq!(
                observed.recv().await?,
                Event {
                    state: State::Disconnected,
                    ..offer
                },
            );

            local.send(LocalCommand::Quit).await?;
            bob.close().await
        };

        tokio::try_join!(run, drive)?;
        assert_eq!(proxy.await??, [2, 2]);
        Ok(())
    })
    .await
    .context("headset-free call service loopback timed out")?
}

async fn expect_state(
    events: &mut broadcast::Receiver<Event>,
    id: u32,
    state: State,
) -> Result<()> {
    let event = timeout(Duration::from_secs(8), events.recv())
        .await
        .with_context(|| format!("no {state:?} event for call {id}"))??;
    assert_eq!((event.id, event.state), (id, state));
    Ok(())
}

#[tokio::test]
async fn single_call_controller_returns_busy_while_the_first_call_stays_connected() -> Result<()> {
    timeout(TEST_DEADLINE, async {
        let (sip, _cert_files, proxy) = proxy().await?;
        let bob_config = SipConfig {
            address: "sip:bob@example.invalid".into(),
            auth_user: Some("bob-auth".into()),
            ..sip.clone()
        };
        let config = Config {
            sip,
            audio_codecs: None,
            audio_codec: Some(AudioCodec::Pcmu),
            ice_servers: Vec::new(),
        };
        let (alice, mut bob) = tokio::try_join!(
            SipClient::connect(&config.sip, PASSWORD.into(), true),
            SipClient::connect(&bob_config, PASSWORD.into(), true),
        )?;
        let (commands, requests) = mpsc::channel(4);
        let (local, console) = mpsc::channel(4);
        let (events, mut observed) = broadcast::channel(8);
        let service =
            CallService::new(requests, console, events, CancellationToken::new()).single_call();
        let run = service.run(alice, &config, |media| Ok(media.open_pcm()?.1), |_| {});
        let drive = async {
            commands
                .send(Command::Dial {
                    id: 1,
                    number: "200".into(),
                })
                .await?;
            let mut first = bob
                .answer_next(Media::new(&[], AudioCodec::Pcmu).await?)
                .await?;
            for state in [State::Dialing, State::Ringback, State::Connected] {
                expect_state(&mut observed, 1, state).await?;
            }
            expect_busy(&bob, AudioCodec::Pcmu).await?;
            commands
                .send(Command::Dial {
                    id: 2,
                    number: "201".into(),
                })
                .await?;
            expect_state(&mut observed, 2, State::Disconnected).await?;
            assert!(!first.has_ended() && !first.media.subscribe_hold().is_held());
            first.hangup().await?;
            expect_state(&mut observed, 1, State::Disconnected).await?;
            local.send(LocalCommand::Quit).await?;
            bob.close().await
        };
        tokio::try_join!(run, drive)?;
        assert_eq!(proxy.await??, [2, 2]);
        Ok(())
    })
    .await
    .context("single-call busy test timed out")?
}

async fn expect_busy(caller: &SipClient, codec: AudioCodec) -> Result<()> {
    let media = caller.create_media(&[], &[codec]).await?;
    let Err(error) = caller.dial("sip:alice@example.invalid", media).await else {
        anyhow::bail!("incoming call connected despite the receiving side being full")
    };
    ensure!(
        error.to_string().contains("486"),
        "expected SIP 486, got {error:#}"
    );
    Ok(())
}

#[tokio::test]
async fn either_endpoint_can_keep_a_web_rtc_call_held() -> Result<()> {
    timeout(TEST_DEADLINE, async {
        let mut pair =
            Pair::connect_with_codecs(&[AudioCodec::Opus, AudioCodec::Pcma], &[AudioCodec::Pcma])
                .await?;
        let mut alice = pair.alice_call.media.subscribe_hold();
        let mut bob = pair.bob_call.media.subscribe_hold();

        pair.alice_call.set_held(true).await?;
        assert!(alice.is_held() && bob.is_held());
        pair.bob_call.set_held(true).await?;
        pair.alice_call.set_held(false).await?;
        assert!(alice.is_held() && bob.is_held());
        assert!(pair.alice_call.media.player().queue_dtmf("#").is_err());
        pair.bob_call.set_held(false).await?;
        assert!(!alice.is_held() && !bob.is_held());

        let mut output = pair.alice_call.media.subscribe_pcm();
        pair.bob_call.media.player().play(&[3_000; 320]).await?;
        check_pcm_signal(&mut output, 3_000).await?;
        pair.finish().await
    })
    .await
    .context("independent local and remote holds timed out")?
}

#[tokio::test]
async fn overlapping_reinvites_retry_without_abandoning_the_dialog() -> Result<()> {
    timeout(TEST_DEADLINE, async {
        let mut pair = Pair::connect(AudioCodec::Pcmu, false).await?;
        tokio::try_join!(pair.alice_call.set_held(true), pair.bob_call.set_held(true),)?;
        pair.bob_call.set_held(false).await?;
        assert!(pair.bob_call.media.subscribe_hold().is_held());
        pair.alice_call.set_held(false).await?;
        assert!(!pair.alice_call.media.subscribe_hold().is_held());
        assert!(!pair.bob_call.media.subscribe_hold().is_held());
        pair.finish().await
    })
    .await
    .context("overlapping re-INVITEs timed out")?
}

#[tokio::test]
async fn manual_incoming_offer_can_be_answered_or_declined() -> Result<()> {
    timeout(TEST_DEADLINE, async {
        let (config, _cert_files, proxy) = proxy().await?;
        let bob_config = SipConfig {
            address: "sip:bob@example.invalid".into(),
            auth_user: Some("bob-auth".into()),
            ..config.clone()
        };
        let (alice, bob) = tokio::try_join!(
            SipClient::connect(&config, PASSWORD.into(), false),
            SipClient::connect(&bob_config, PASSWORD.into(), true),
        )
        .context("initial manual test registration")?;

        let (ringing, ringback) = tokio::sync::oneshot::channel();
        let media = Media::new(&[], AudioCodec::Pcmu).await?;
        let dial = alice.dial_with_ringback("sip:bob@example.invalid", media, || {
            let _ = ringing.send(());
        });
        let answer = async {
            let offer = bob.next_offer().await?;
            assert_eq!(offer.caller(), "alice");
            timeout(Duration::from_secs(3), ringback)
                .await
                .context("caller didn't see SIP ringing before manual answer")??;
            offer.answer(Media::new(&[], AudioCodec::Pcmu).await?).await
        };
        let (mut alice_call, mut bob_call) = tokio::try_join!(dial, answer)?;
        bob_call.hangup().await?;
        timeout(Duration::from_secs(3), alice_call.ended()).await?;
        drop((alice_call, bob_call));

        let decline = async { bob.next_offer().await?.reject() };
        let (caller, callee) = tokio::join!(
            alice.dial(
                "sip:bob@example.invalid",
                Media::new(&[], AudioCodec::Pcmu).await?
            ),
            decline,
        );
        callee?;
        let Err(error) = caller else {
            anyhow::bail!("declined call was connected")
        };
        ensure!(
            error.to_string().contains("603"),
            "unexpected decline response: {error:#}"
        );

        let (ringing, ringback) = tokio::sync::oneshot::channel();
        let cancel = async {
            let media = Media::new(&[], AudioCodec::Pcmu).await?;
            let dial = alice.dial_with_ringback("sip:bob@example.invalid", media, || {
                let _ = ringing.send(());
            });
            tokio::select! {
                result = ringback => result.context("missing ringing before cancellation"),
                _ = dial => anyhow::bail!("call completed before cancellation"),
            }
        };
        let watch_cancel = async {
            let mut offer = bob.next_offer().await?;
            timeout(Duration::from_secs(3), offer.ended())
                .await
                .context("caller cancellation didn't end the offer")
        };
        tokio::try_join!(cancel, watch_cancel)?;

        let unregister = tokio::try_join!(alice.close(), bob.close());
        let registrations = proxy
            .await
            .context("manual test proxy task")?
            .context("manual test proxy")?;
        unregister.context("manual test unregistration")?;
        assert_eq!(registrations, [2, 2]);
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn wss_digest_calls_and_two_way_g711() -> Result<()> {
    for codec in [AudioCodec::Pcmu, AudioCodec::Pcma] {
        timeout(TEST_DEADLINE, async {
            let mut pair = Pair::connect(codec, false).await?;
            let alice_player = pair.alice_call.media.player();
            let bob_player = pair.bob_call.media.player();
            let mut alice_audio = pair.alice_call.media.take_pcm()?;
            let mut bob_audio = pair.bob_call.media.take_pcm()?;
            let from_alice = [3_000_i16; 640];
            let from_bob = [-5_000_i16; 640];
            let (played_a, played_b, heard_a, heard_b) = tokio::join!(
                alice_player.play(&from_alice),
                bob_player.play(&from_bob),
                alice_audio.recv(),
                bob_audio.recv(),
            );
            played_a?;
            played_b?;
            check_samples(heard_a.context("no audio from Bob")?, from_bob[0]);
            check_samples(heard_b.context("no audio from Alice")?, from_alice[0]);
            pair.finish().await
        })
        .await
        .with_context(|| format!("{codec:?} loopback timed out"))??;
    }
    Ok(())
}

#[tokio::test]
async fn wss_prefers_opus_and_passes_two_way_16khz_pcm() -> Result<()> {
    timeout(TEST_DEADLINE, async {
        let codecs = [AudioCodec::Opus, AudioCodec::Pcma, AudioCodec::Pcmu];
        let mut pair = Pair::connect_with_codecs(&codecs, &codecs).await?;
        for media in [&pair.alice_call.media, &pair.bob_call.media] {
            assert!(matches!(media.audio_codec()?, AudioCodec::Opus));
            assert_eq!(media.pcm_sample_rate()?, 16_000);
        }

        let alice_player = pair.alice_call.media.player();
        let bob_player = pair.bob_call.media.player();
        let mut alice_audio = pair.alice_call.media.take_pcm()?;
        let mut bob_audio = pair.bob_call.media.take_pcm()?;
        let from_alice = wideband_test_tone(300.0);
        let from_bob = wideband_test_tone(700.0);
        tokio::try_join!(
            alice_player.play(&from_alice),
            bob_player.play(&from_bob),
            check_wideband_tone(&mut alice_audio, 700.0, 300.0),
            check_wideband_tone(&mut bob_audio, 300.0, 700.0),
        )?;
        pair.finish().await
    })
    .await
    .context("Opus WSS loopback timed out")?
}

#[tokio::test]
async fn wss_prefers_g722_over_g711_when_opus_is_unavailable() -> Result<()> {
    timeout(TEST_DEADLINE, async {
        let alice_codecs = [AudioCodec::Opus, AudioCodec::G722, AudioCodec::Pcma];
        let bob_codecs = [AudioCodec::G722, AudioCodec::Pcma];
        let mut pair = Pair::connect_with_codecs(&alice_codecs, &bob_codecs).await?;
        for media in [&pair.alice_call.media, &pair.bob_call.media] {
            assert_eq!(media.audio_codec()?, AudioCodec::G722);
            assert_eq!(media.pcm_sample_rate()?, 16_000);
        }

        let alice_player = pair.alice_call.media.player();
        let bob_player = pair.bob_call.media.player();
        let mut alice_audio = pair.alice_call.media.take_pcm()?;
        let mut bob_audio = pair.bob_call.media.take_pcm()?;
        let from_alice = wideband_test_tone(1_000.0);
        let from_bob = wideband_test_tone(5_000.0);
        tokio::try_join!(
            alice_player.play(&from_alice),
            bob_player.play(&from_bob),
            check_wideband_tone(&mut alice_audio, 5_000.0, 3_000.0),
            check_wideband_tone(&mut bob_audio, 1_000.0, 5_000.0),
        )?;
        pair.finish().await
    })
    .await
    .context("G.722 WSS loopback timed out")?
}

#[tokio::test]
async fn wss_uses_g711_when_the_answerer_only_offers_or_prefers_it() -> Result<()> {
    let codecs = [AudioCodec::Opus, AudioCodec::Pcma, AudioCodec::Pcmu];
    for bob_codecs in [&codecs[1..2], &[AudioCodec::Pcma, AudioCodec::Opus]] {
        timeout(TEST_DEADLINE, async {
            let mut pair = Pair::connect_with_codecs(&codecs, bob_codecs).await?;
            for media in [&pair.alice_call.media, &pair.bob_call.media] {
                assert!(matches!(media.audio_codec()?, AudioCodec::Pcma));
                assert_eq!(media.pcm_sample_rate()?, 8_000);
            }

            let alice_player = pair.alice_call.media.player();
            let bob_player = pair.bob_call.media.player();
            let mut alice_audio = pair.alice_call.media.take_pcm()?;
            let mut bob_audio = pair.bob_call.media.take_pcm()?;
            let (played_a, played_b, heard_a, heard_b) = tokio::join!(
                alice_player.play(&[3_000; 640]),
                bob_player.play(&[-5_000; 640]),
                alice_audio.recv(),
                bob_audio.recv(),
            );
            played_a?;
            played_b?;
            check_samples(heard_a.context("no fallback audio from Bob")?, -5_000);
            check_samples(heard_b.context("no fallback audio from Alice")?, 3_000);
            pair.finish().await
        })
        .await
        .with_context(|| format!("G.711 fallback WSS timed out for {bob_codecs:?}"))??;
    }
    Ok(())
}

#[tokio::test]
async fn external_answer_prefers_its_first_codec_and_cannot_remap_voice() -> Result<()> {
    timeout(TEST_DEADLINE, async {
        let caller = Media::with_codecs(&[], &[AudioCodec::Opus, AudioCodec::Pcma]).await?;
        let offer = caller.offer().await?;
        let mut engine = MediaEngine::default();
        engine.register_default_codecs()?;
        let answerer = APIBuilder::new()
            .with_media_engine(engine)
            .build()
            .new_peer_connection(RTCConfiguration::default())
            .await?;
        answerer
            .set_remote_description(RTCSessionDescription::offer(offer)?)
            .await?;
        let answer = answerer.create_answer(None).await?;
        let mut gathered = answerer.gathering_complete_promise().await;
        answerer.set_local_description(answer).await?;
        gathered.recv().await;
        let mut answer = answerer
            .local_description()
            .await
            .context("missing external SDP answer")?
            .unmarshal()?;
        let audio = answer
            .media_descriptions
            .first_mut()
            .context("missing audio")?;
        assert!(audio.media_name.formats.iter().any(|pt| pt == "8"));
        assert!(audio.media_name.formats.iter().any(|pt| pt == "111"));
        audio.media_name.formats.sort_by_key(|pt| pt != "8");

        let mut remapped = answer.clone();
        let audio = &mut remapped.media_descriptions[0];
        for pt in &mut audio.media_name.formats {
            if pt == "111" {
                *pt = "110".into();
            }
        }
        for parameter in audio
            .attributes
            .iter_mut()
            .filter_map(|attr| attr.value.as_mut())
        {
            if let Some(value) = parameter.strip_prefix("111 ") {
                *parameter = format!("110 {value}");
            }
        }
        let error = caller
            .apply_answer(&remapped.marshal())
            .await
            .expect_err("accepted an asymmetric voice payload type");
        assert!(format!("{error:#}").contains("remapped opus from RTP payload type 111 to 110"));

        caller.apply_answer(&answer.marshal()).await?;
        assert_eq!(caller.audio_codec()?, AudioCodec::Pcma);
        assert_eq!(caller.pcm_sample_rate()?, 8_000);
        answerer.close().await?;
        Ok(())
    })
    .await
    .context("external codec negotiation test timed out")?
}

fn wideband_test_tone(hertz: f64) -> Vec<i16> {
    (0..320 * 12)
        .map(|index| (7_000.0 * tone_phase(index, hertz).sin()) as i16)
        .collect()
}

fn tone_phase(index: usize, hertz: f64) -> f64 {
    std::f64::consts::TAU * hertz * index as f64 / 16_000.0
}

async fn check_wideband_tone(
    audio: &mut mpsc::Receiver<Vec<i16>>,
    expected: f64,
    other: f64,
) -> Result<()> {
    for _ in 0..3 {
        assert_eq!(
            audio
                .recv()
                .await
                .context("missing wideband PCM frame")?
                .len(),
            320
        );
    }
    let frame = audio.recv().await.context("missing wideband tone frame")?;
    assert_eq!(frame.len(), 320);

    // Test the tone without imposing an exact phase or G.711-style sample error bound.
    let tone_power = |hertz| {
        let (in_phase, quadrature) =
            frame
                .iter()
                .enumerate()
                .fold((0.0, 0.0), |(i, q), (index, sample)| {
                    let phase = tone_phase(index, hertz);
                    let sample = f64::from(*sample);
                    (i + sample * phase.cos(), q + sample * phase.sin())
                });
        in_phase.powi(2) + quadrature.powi(2)
    };
    let wanted = tone_power(expected);
    assert!(
        wanted > 1e10 && wanted > 4.0 * tone_power(other),
        "missing {expected} Hz tone"
    );
    Ok(())
}

#[tokio::test]
async fn unbundled_sip_answer_connects_two_way_pcma() -> Result<()> {
    timeout(TEST_DEADLINE, async {
        let mut caller = Media::new(&[], AudioCodec::Pcma).await?;
        let mut callee = Media::new(&[], AudioCodec::Pcma).await?;
        let offer = caller.offer().await?;
        let answer = callee.answer(&offer).await?;
        let audio_start = answer.find("m=audio ").context("missing audio in answer")?;
        let (session, audio) = answer.split_at(audio_start);
        assert!(audio.lines().any(|line| line == "a=setup:passive"));
        assert!(audio.lines().any(|line| line.starts_with("a=ssrc:")));
        let mut sip_answer = session
            .lines()
            .filter(|line| !line.starts_with("a=group:BUNDLE"))
            .collect::<Vec<_>>();
        sip_answer.extend(["a=setup:passive", "a=sendrecv"]);
        sip_answer.extend(audio.lines().filter(|line| {
            !matches!(*line, "a=setup:passive" | "a=sendrecv")
                && !line.starts_with("a=mid:")
                && !line.starts_with("a=rtpmap:8 ")
        }));
        let answer = format!("{}\r\n", sip_answer.join("\r\n"));

        caller.apply_answer(&answer).await?;
        tokio::try_join!(caller.wait_connected(), callee.wait_connected())?;
        let callee_player = callee.player();
        let mut caller_audio = caller.take_pcm()?;
        let (sent, greeting) = tokio::join!(callee_player.play(&[3_000; 160]), caller_audio.recv());
        sent?;
        check_samples(
            greeting.context("no PCMA greeting from the SIP answerer")?,
            3_000,
        );

        let caller_player = caller.player();
        let mut callee_audio = callee.take_pcm()?;
        let (sent, reply) = tokio::join!(caller_player.play(&[-5_000; 160]), callee_audio.recv());
        sent?;
        check_samples(reply.context("no PCMA reply from the caller")?, -5_000);
        Ok(())
    })
    .await
    .context("unbundled SIP answer loopback timed out")?
}

#[tokio::test]
async fn unbundled_sip_offer_keeps_mid_and_carries_opus() -> Result<()> {
    timeout(TEST_DEADLINE, async {
        const OPUS_PAYLOAD: u8 = 110;
        let mut settings = SettingEngine::default();
        settings.set_mid_generator(|_| "1".into());
        let (peer, mut packets) = opus_offerer(OPUS_PAYLOAD, 117, 48_000, settings).await?;
        let mut offer = gather_peer_offer(&peer).await?.unmarshal()?;
        offer
            .attributes
            .retain(|attribute| attribute.key != "group");
        assert_eq!(offer.media_descriptions.len(), 1);
        assert_eq!(
            offer.media_descriptions[0].attribute("mid"),
            Some(Some("1"))
        );

        let media = Media::new(&[], AudioCodec::Opus).await?;
        let answer = RTCSessionDescription::answer(media.answer(&offer.marshal()).await?)?;
        let description = answer.unmarshal()?;
        assert!(
            !description
                .attributes
                .iter()
                .any(|attribute| attribute.key == "group")
        );
        let [audio] = description.media_descriptions.as_slice() else {
            anyhow::bail!("expected a single audio section in the answer");
        };
        assert_eq!(audio.media_name.media, "audio");
        assert_ne!(audio.media_name.port.value, 0, "the answer rejected audio");
        assert_eq!(audio.attribute("mid"), Some(Some("1")));
        assert!(
            audio
                .media_name
                .formats
                .iter()
                .any(|format| format == "110")
        );

        peer.set_remote_description(answer).await?;
        media.wait_connected().await?;
        let voice = wideband_test_tone(300.0);
        let player = media.player();
        let (sent, received) = tokio::join!(player.play(&voice), packets.recv());
        sent?;
        let received = received.context("no Opus RTP received for the unbundled offer")?;
        assert_eq!(received.header.payload_type, OPUS_PAYLOAD);
        assert!(!received.payload.is_empty());
        peer.close().await?;
        Ok(())
    })
    .await
    .context("unbundled SIP offer loopback timed out")?
}

#[tokio::test]
async fn dtls_rejects_wrong_remote_fingerprint_in_both_roles() -> Result<()> {
    for corrupt_offer in [true, false] {
        timeout(TEST_DEADLINE, async {
            let caller = Media::new(&[], AudioCodec::Pcma).await?;
            let callee = Media::new(&[], AudioCodec::Pcma).await?;
            let mut offer = caller.offer().await?;
            if corrupt_offer {
                offer = wrong_fingerprint(&offer)?;
            }
            let mut answer = callee.answer(&offer).await?;
            if !corrupt_offer {
                answer = wrong_fingerprint(&answer)?;
            }
            caller.apply_answer(&answer).await?;

            let rejecting_peer = if corrupt_offer { &callee } else { &caller };
            let error = rejecting_peer
                .wait_connected()
                .await
                .expect_err("the peer accepted a certificate with the wrong fingerprint");
            let diagnostic = format!("{error:#}");
            assert!(diagnostic.contains("peer=Failed"), "{diagnostic}");
            assert!(
                diagnostic.contains("ICE=Connected") || diagnostic.contains("ICE=Completed"),
                "the connection must reach DTLS: {diagnostic}"
            );
            Ok::<_, anyhow::Error>(())
        })
        .await
        .with_context(|| {
            format!("DTLS fingerprint rejection timed out (offer={corrupt_offer})")
        })??;
    }
    Ok(())
}

fn wrong_fingerprint(sdp: &str) -> Result<String> {
    let (attribute, digest) = sdp
        .lines()
        .filter_map(|line| {
            line.strip_prefix("a=fingerprint:sha-256 ")
                .map(|hash| (line, hash))
        })
        .next()
        .context("missing SHA-256 fingerprint in SDP")?;
    let (first_digit, remaining) = digest.split_at_checked(1).context("empty fingerprint")?;
    let changed_digit = if first_digit == "0" { "1" } else { "0" };
    Ok(sdp.replace(
        attribute,
        &format!("a=fingerprint:sha-256 {changed_digit}{remaining}"),
    ))
}

#[tokio::test]
async fn audio_sends_rtp_lead_in_and_streams_before_source_closes() -> Result<()> {
    timeout(TEST_DEADLINE, async {
        let mut pair = Pair::connect(AudioCodec::Pcmu, false).await?;
        let player = pair
            .alice_call
            .media
            .player()
            .with_rtp_lead_in(LEAD_IN_FRAMES);
        let mut bob_audio = pair.bob_call.media.take_pcm()?;
        let (chunks, source) = mpsc::channel(2);

        let feed_and_listen = async {
            let receive_speech = async {
                check_rtp_lead_in(&mut bob_audio, LEAD_IN_FRAMES + 1).await?;
                chunks.send(vec![3_000; 67]).await?;
                check_rtp_lead_in(&mut bob_audio, 1).await?;
                chunks.send(vec![3_000; 93]).await?;
                loop {
                    let frame = bob_audio
                        .recv()
                        .await
                        .context("missing first speech frame")?;
                    if frame != [0; 160] {
                        break Ok::<_, anyhow::Error>(frame);
                    }
                }
            };
            let first = timeout(Duration::from_secs(5), receive_speech)
                .await
                .context("streaming RTP made no progress while the source stayed open")??;
            check_samples(first, 3_000);

            chunks.send(vec![-5_000; 37]).await?;
            chunks.send(vec![-5_000; 163]).await?;
            drop(chunks);

            let second = bob_audio.recv().await.context("missing second RTP frame")?;
            let negative = second.first().copied().context("empty second RTP frame")?;
            check_samples(second, -5_000);
            let tail = bob_audio.recv().await.context("missing final RTP frame")?;
            assert_eq!(tail.len(), 160);
            assert_eq!(&tail[..40], &[negative; 40]);
            assert_eq!(&tail[40..], &[0; 120]);
            Ok::<_, anyhow::Error>(())
        };
        tokio::try_join!(player.play_stream(source), feed_and_listen)?;

        let listen_to_buffered_audio = async {
            check_rtp_lead_in(&mut bob_audio, LEAD_IN_FRAMES).await?;
            let first = bob_audio
                .recv()
                .await
                .context("missing buffered speech frame")?;
            check_samples(first, 7_000);
            Ok::<_, anyhow::Error>(())
        };
        tokio::try_join!(player.play(&[7_000; 160]), listen_to_buffered_audio)?;
        pair.finish().await
    })
    .await
    .context("streaming loopback timed out")?
}

#[tokio::test]
async fn guest_invite_skips_registration() -> Result<()> {
    timeout(TEST_DEADLINE, async {
        Pair::connect(AudioCodec::Pcmu, true).await?.finish().await
    })
    .await?
}

struct IncomingRtp(mpsc::UnboundedSender<RtpPacket>);

impl RtpObserver for IncomingRtp {
    fn on_ingress(&self, packet: &RtpPacket) {
        let _ = self.0.send(packet.clone());
    }
}

#[cfg(feature = "classic-sip")]
#[derive(Default)]
struct FirstOutgoingRtp(std::sync::OnceLock<RtpPacket>);

#[cfg(feature = "classic-sip")]
impl RtpObserver for FirstOutgoingRtp {
    fn on_egress(&self, packet: &RtpPacket) {
        self.0.get_or_init(|| packet.clone());
    }
}

#[tokio::test]
async fn in_call_dtmf_preserves_the_audio_rtp_stream() -> Result<()> {
    timeout(TEST_DEADLINE, async {
        let mut pair = Pair::connect(AudioCodec::Pcmu, false).await?;
        let (sender, mut packets) = mpsc::unbounded_channel();
        pair.bob_call
            .media
            .observe_rtp(Arc::new(IncomingRtp(sender)));
        let player = pair.alice_call.media.player();
        let audio = vec![2_000; 160 * 30];
        let send = player.play(&audio);
        let observe = async {
            let first = packets.recv().await.context("missing voice RTP")?;
            assert_eq!(first.header.payload_type, 0);
            player.queue_dtmf("1#")?;

            let mut last_sequence = first.header.sequence_number;
            let mut events: Vec<(u8, u32)> = Vec::new();
            let mut end_packets = 0;
            loop {
                let packet = packets.recv().await.context("missing DTMF or voice RTP")?;
                assert_eq!(packet.header.ssrc, first.header.ssrc);
                assert_eq!(packet.header.sequence_number, last_sequence.wrapping_add(1));
                last_sequence = packet.header.sequence_number;
                if packet.header.payload_type == 0 {
                    if end_packets == 6 {
                        assert_ne!(packet.header.timestamp, events.last().unwrap().1);
                        break;
                    }
                    continue;
                }

                assert!(packet.header.payload_type >= 96);
                assert_eq!(packet.payload.len(), 4);
                let event = packet.payload[0];
                let duration = u16::from_be_bytes([packet.payload[2], packet.payload[3]]);
                let end = packet.payload[1] & 0x80 != 0;
                assert!(duration > 0);
                if packet.header.marker {
                    events.push((event, packet.header.timestamp));
                }
                assert_eq!(events.last(), Some(&(event, packet.header.timestamp)));
                if end {
                    end_packets += 1;
                }
            }
            assert_eq!(
                events.iter().map(|&(event, _)| event).collect::<Vec<_>>(),
                [1, 11]
            );
            Ok::<_, anyhow::Error>(())
        };
        tokio::try_join!(send, observe)?;
        let mut received_audio = pair.bob_call.media.take_pcm()?;
        check_samples(
            received_audio
                .recv()
                .await
                .context("missing decoded voice")?,
            2_000,
        );
        pair.finish().await
    })
    .await
    .context("in-call DTMF loopback timed out")?
}

#[tokio::test]
async fn call_service_receives_dtmf_once_per_press_over_wss() -> Result<()> {
    timeout(TEST_DEADLINE, async {
        let (sip, _cert_files, proxy) = proxy().await?;
        let bob_sip = SipConfig {
            address: "sip:bob@example.invalid".into(),
            auth_user: Some("bob-auth".into()),
            ..sip.clone()
        };
        let (alice, bob) = tokio::try_join!(
            SipClient::connect(&sip, PASSWORD.into(), true),
            SipClient::connect(&bob_sip, PASSWORD.into(), true),
        )?;
        check_call_service_dtmf(alice, bob, sip, AudioCodec::Opus).await?;
        assert_eq!(proxy.await??, [2, 2]);
        Ok(())
    })
    .await
    .context("WSS DTMF receive loopback timed out")?
}

#[cfg(feature = "classic-sip")]
#[tokio::test]
async fn call_service_receives_dtmf_once_per_press_over_tls() -> Result<()> {
    timeout(TEST_DEADLINE, async {
        let (listener, acceptor, sip, _cert_files) = local_registrar().await?;
        let port = listener.local_addr()?.port();
        let proxy = tokio::spawn(classic_proxy(listener, acceptor));
        let bob_sip = SipConfig {
            address: "sip:bob@example.invalid".into(),
            auth_user: Some("bob-auth".into()),
            ..sip.clone()
        };
        let (alice, bob) = tokio::try_join!(
            SipClient::connect_tls(&sip, "127.0.0.1", port, PASSWORD.into(), true),
            SipClient::connect_tls(&bob_sip, "127.0.0.1", port, PASSWORD.into(), true),
        )?;
        check_call_service_dtmf(alice, bob, sip, AudioCodec::Pcma).await?;
        assert_eq!(proxy.await??, [2, 2]);
        Ok(())
    })
    .await
    .context("TLS DTMF receive loopback timed out")?
}

async fn check_call_service_dtmf(
    alice: SipClient,
    mut bob: SipClient,
    sip: SipConfig,
    codec: AudioCodec,
) -> Result<()> {
    const CALL_ID: u32 = 23;
    let config = Config {
        sip,
        audio_codecs: None,
        audio_codec: Some(codec),
        ice_servers: Vec::new(),
    };
    let (addressed, addressed_rx) = mpsc::channel(4);
    let (local, local_rx) = mpsc::channel(4);
    let (events, _) = broadcast::channel(8);
    let (pcm_ready, mut pcm_ports) = mpsc::unbounded_channel();
    let (digit_sender, mut digits) = mpsc::unbounded_channel();
    let service = CallService::new(addressed_rx, local_rx, events, CancellationToken::new());
    let run = service.run(
        alice,
        &config,
        |media| {
            pcm_ready
                .send(media.subscribe_pcm())
                .context("DTMF test no longer accepts audio ports")?;
            Ok(std::future::pending::<Result<()>>())
        },
        |notification| {
            if let Notification::DtmfReceived { id, digit } = notification {
                let _ = digit_sender.send((id, digit));
            }
        },
    );

    let drive = async {
        addressed
            .send(Command::Dial {
                id: CALL_ID,
                number: "200".into(),
            })
            .await?;
        let media = bob.create_media(&[], &[codec]).await?;
        let mut call = bob.answer_next(media).await?;
        assert_eq!(call.media.audio_codec()?, codec);
        let mut pcm = pcm_ports
            .recv()
            .await
            .context("missing audio subscription")?;
        let player = call.media.player();
        let samples = call.media.pcm_sample_rate()? as usize / 50;
        let voice = vec![2_000; samples * 40];
        let expect_digits = async {
            pcm.recv().await.context("missing audio before DTMF")?;
            // A different trailing digit detects extra end reports after the second #.
            player.queue_dtmf("##1")?;
            for digit in ['#', '#', '1'] {
                assert_eq!(digits.recv().await, Some((CALL_ID, digit)));
            }
            Ok::<_, anyhow::Error>(())
        };
        tokio::try_join!(player.play(&voice), expect_digits)?;
        assert!(matches!(
            digits.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        call.hangup().await?;
        local.send(LocalCommand::Quit).await?;
        bob.close().await
    };
    tokio::try_join!(run, drive)?;
    Ok(())
}

#[tokio::test]
async fn g722_prompt_continuity_over_wss() -> Result<()> {
    timeout(TEST_DEADLINE, async {
        check_g722_prompt_continuity(Pair::connect(AudioCodec::G722, false).await?).await
    })
    .await?
}

#[cfg(feature = "classic-sip")]
#[tokio::test]
async fn g722_prompt_continuity_over_tls() -> Result<()> {
    timeout(TEST_DEADLINE, async {
        let pair = Pair::connect_classic(&[AudioCodec::G722], &[AudioCodec::G722]).await?;
        check_g722_prompt_continuity(pair).await
    })
    .await?
}

async fn check_g722_prompt_continuity(pair: Pair) -> Result<()> {
    // Both directions start with fresh encoders. Alice changes prompts at a
    // packet boundary while Bob plays the same samples in one call to play().
    let first = wideband_test_tone(700.0);
    let second = wideband_test_tone(2_300.0);
    let second = &second[..second.len() - 1];
    let continuous = [first.as_slice(), second].concat();
    let (to_bob, mut split_packets) = mpsc::unbounded_channel();
    let (to_alice, mut continuous_packets) = mpsc::unbounded_channel();
    pair.bob_call
        .media
        .observe_rtp(Arc::new(IncomingRtp(to_bob)));
    pair.alice_call
        .media
        .observe_rtp(Arc::new(IncomingRtp(to_alice)));
    let alice = pair.alice_call.media.player();
    let bob = pair.bob_call.media.player();
    let split = async {
        alice.play(&first).await?;
        alice.play(second).await
    };
    tokio::try_join!(split, bob.play(&continuous))?;
    for frame in 0..continuous.len().div_ceil(320) {
        let split = split_packets
            .recv()
            .await
            .context("missing split-prompt packet")?;
        let reference = continuous_packets
            .recv()
            .await
            .context("missing continuous packet")?;
        assert_eq!(
            (split.header.payload_type, reference.header.payload_type),
            (9, 9)
        );
        assert_eq!(reference.payload.len(), 160);
        ensure!(
            split.payload == reference.payload,
            "G.722 payload differs at frame {frame}"
        );
    }
    pair.finish().await
}

#[tokio::test]
async fn g722_barge_in_keeps_the_encoder_state_of_sent_frames() -> Result<()> {
    timeout(TEST_DEADLINE, async {
        let pair = Pair::connect(AudioCodec::G722, false).await?;
        let (sender, mut packets) = mpsc::unbounded_channel();
        pair.bob_call.media.observe_rtp(Arc::new(IncomingRtp(sender)));
        let player = pair.alice_call.media.player();
        let welcome = wideband_test_tone(700.0);
        let replacement = wideband_test_tone(2_300.0);
        let replacement = &replacement[..320];

        tokio::select! {
            done = player.play(&welcome) => anyhow::bail!("welcome ended before barge-in: {done:?}"),
            packet = packets.recv() => assert!(packet.context("missing welcome")?.header.marker),
        }
        player.play(replacement).await?;
        // Packets already in flight at interruption still belong to the welcome.
        let mut sent_frames = 1;
        let first_replacement = loop {
            let packet = packets.recv().await.context("missing replacement prompt")?;
            if packet.header.marker {
                break packet;
            }
            sent_frames += 1;
        };
        assert!(sent_frames * 320 < welcome.len());
        let mut reference = audio_codec::create_encoder(audio_codec::CodecType::G722);
        reference.encode(&welcome[..sent_frames * 320]);
        assert_eq!(first_replacement.payload.as_ref(), reference.encode(replacement));
        pair.finish().await
    })
    .await?
}

#[tokio::test]
async fn g722_dtmf_uses_payload_9_voice_and_8khz_timing() -> Result<()> {
    timeout(TEST_DEADLINE, async {
        let pair = Pair::connect(AudioCodec::G722, false).await?;
        let (sender, mut packets) = mpsc::unbounded_channel();
        pair.bob_call
            .media
            .observe_rtp(Arc::new(IncomingRtp(sender)));
        let player = pair.alice_call.media.player();
        let voice = vec![2_000; 320 * 30];
        tokio::try_join!(
            player.play(&voice),
            check_dtmf_timing(&player, &mut packets, 9, 101, 160),
        )?;
        pair.finish().await
    })
    .await
    .context("G.722 DTMF loopback timed out")?
}

#[tokio::test]
async fn opus_dtmf_uses_the_peer_payload_and_48khz_timing() -> Result<()> {
    timeout(TEST_DEADLINE, async {
        const OPUS_PAYLOAD: u8 = 110;
        const EVENT_PAYLOAD: u8 = 117;
        let (peer, mut packets) = opus_offerer(
            OPUS_PAYLOAD,
            EVENT_PAYLOAD,
            48_000,
            SettingEngine::default(),
        )
        .await?;
        let media = answer_opus_peer(&peer).await?;
        let player = media.player();
        let voice = vec![2_000; 320 * 30];
        tokio::try_join!(
            player.play(&voice),
            check_dtmf_timing(&player, &mut packets, OPUS_PAYLOAD, EVENT_PAYLOAD, 960),
        )?;
        peer.close().await?;
        Ok(())
    })
    .await
    .context("Opus DTMF peer test timed out")?
}

async fn check_dtmf_timing(
    player: &MediaPlayer,
    packets: &mut mpsc::UnboundedReceiver<RtpPacket>,
    voice_payload: u8,
    event_payload: u8,
    frame_ticks: u16,
) -> Result<()> {
    let first = packets.recv().await.context("missing first voice packet")?;
    let mut last_voice = packets.recv().await.context("missing next voice packet")?;
    assert_eq!(first.header.payload_type, voice_payload);
    assert_eq!(last_voice.header.payload_type, voice_payload);
    assert_eq!(
        last_voice
            .header
            .timestamp
            .wrapping_sub(first.header.timestamp),
        u32::from(frame_ticks),
    );
    player.queue_dtmf("#")?;

    let mut last_sequence = last_voice.header.sequence_number;
    let mut durations = Vec::new();
    let mut end_packets = 0;
    let mut event_timestamp = None;
    loop {
        let packet = packets.recv().await.context("missing voice or DTMF RTP")?;
        assert_eq!(packet.header.ssrc, first.header.ssrc);
        assert_eq!(packet.header.sequence_number, last_sequence.wrapping_add(1));
        last_sequence = packet.header.sequence_number;
        if packet.header.payload_type == voice_payload {
            if let Some(timestamp) = event_timestamp {
                assert_eq!(
                    packet.header.timestamp.wrapping_sub(timestamp),
                    u32::from(frame_ticks) * durations.len() as u32,
                );
                break;
            }
            last_voice = packet;
            continue;
        }

        assert_eq!(packet.header.payload_type, event_payload);
        assert_eq!(packet.payload.len(), 4);
        assert_eq!(packet.payload[0], 11, "expected the # event");
        assert_eq!(packet.header.marker, event_timestamp.is_none());
        let timestamp = event_timestamp.get_or_insert(
            last_voice
                .header
                .timestamp
                .wrapping_add(u32::from(frame_ticks)),
        );
        assert_eq!(packet.header.timestamp, *timestamp);
        let duration = u16::from_be_bytes([packet.payload[2], packet.payload[3]]);
        durations.push(duration);
        if packet.payload[1] & 0x80 != 0 {
            assert_eq!(duration, 5 * frame_ticks);
            end_packets += 1;
        }
    }
    assert_eq!(
        durations,
        [1, 2, 3, 4, 5, 5, 5].map(|count| count * frame_ticks)
    );
    assert_eq!(end_packets, 3);
    Ok(())
}

#[tokio::test]
async fn opus_rejects_dtmf_if_only_8khz_events_were_offered() -> Result<()> {
    timeout(TEST_DEADLINE, async {
        let (peer, _packets) = opus_offerer(110, 117, 8_000, SettingEngine::default()).await?;
        let media = answer_opus_peer(&peer).await?;
        assert!(media.player().queue_dtmf("#").is_err());
        peer.close().await?;
        Ok(())
    })
    .await
    .context("Opus DTMF 8-kHz negotiation test timed out")?
}

#[tokio::test]
async fn opus_receives_40_and_60ms_packets_from_an_external_peer() -> Result<()> {
    timeout(TEST_DEADLINE, async {
        let capability = RTCRtpCodecCapability {
            mime_type: "audio/opus".into(),
            clock_rate: 48_000,
            channels: 2,
            ..Default::default()
        };
        let mut engine = MediaEngine::default();
        engine.register_codec(
            RTCRtpCodecParameters {
                capability: capability.clone(),
                payload_type: 110,
                ..Default::default()
            },
            RTPCodecType::Audio,
        )?;
        let peer = APIBuilder::new()
            .with_media_engine(engine)
            .build()
            .new_peer_connection(RTCConfiguration::default())
            .await?;
        let track = Arc::new(TrackLocalStaticRTP::new(
            capability,
            "long-opus".into(),
            "phone".into(),
        ));
        peer.add_track(track.clone()).await?;
        let mut media = answer_opus_peer(&peer).await?;
        let mut pcm = media.take_pcm()?;

        let mut encoder = opus_rs::OpusEncoder::new(16_000, 1, opus_rs::Application::Voip)
            .map_err(anyhow::Error::msg)?;
        let source = wideband_test_tone(300.0);
        let mut timestamp = 10_000;
        for (index, duration_ms) in [40, 60].into_iter().enumerate() {
            let samples = 16 * duration_ms;
            let mut encoded = vec![0; 1_275];
            let count = encoder
                .encode_i16(&source[..samples], samples, &mut encoded)
                .map_err(anyhow::Error::msg)?;
            encoded.truncate(count);
            assert!(!encoded.is_empty());
            let written = track
                .write_rtp(&RtpPacket {
                    header: RtpHeader {
                        version: 2,
                        marker: index == 0,
                        payload_type: 110,
                        sequence_number: 300 + index as u16,
                        timestamp,
                        ..Default::default()
                    },
                    payload: encoded.into(),
                })
                .await?;
            assert_ne!(written, 0);

            let decoded = timeout(Duration::from_secs(3), pcm.recv())
                .await
                .with_context(|| format!("no decoded PCM for {duration_ms}-ms Opus RTP"))?
                .context("receiver ended instead of decoding Opus")?;
            assert_eq!(decoded.len(), samples);
            assert!(decoded.iter().any(|sample| sample.unsigned_abs() > 500));
            timestamp += 48 * duration_ms as u32;
        }
        peer.close().await?;
        Ok(())
    })
    .await
    .context("long Opus packet test timed out")?
}

async fn opus_offerer(
    opus_payload: u8,
    event_payload: u8,
    event_rate: u32,
    settings: SettingEngine,
) -> Result<(RTCPeerConnection, mpsc::UnboundedReceiver<RtpPacket>)> {
    let mut engine = MediaEngine::default();
    for (name, payload_type, clock_rate, channels, fmtp) in [
        ("audio/opus", opus_payload, 48_000, 2, ""),
        (
            "audio/telephone-event",
            event_payload,
            event_rate,
            0,
            "0-15",
        ),
    ] {
        engine.register_codec(
            RTCRtpCodecParameters {
                capability: RTCRtpCodecCapability {
                    mime_type: name.into(),
                    clock_rate,
                    channels,
                    sdp_fmtp_line: fmtp.into(),
                    ..Default::default()
                },
                payload_type,
                ..Default::default()
            },
            RTPCodecType::Audio,
        )?;
    }

    let peer = APIBuilder::new()
        .with_media_engine(engine)
        .with_setting_engine(settings)
        .build()
        .new_peer_connection(RTCConfiguration::default())
        .await?;
    peer.add_transceiver_from_kind(
        RTPCodecType::Audio,
        Some(RTCRtpTransceiverInit {
            direction: RTCRtpTransceiverDirection::Recvonly,
            send_encodings: vec![],
        }),
    )
    .await?;

    let (sender, packets) = mpsc::unbounded_channel();
    peer.on_track(Box::new(move |track, _, _| {
        let sender = sender.clone();
        tokio::spawn(async move {
            while let Ok((packet, _)) = track.read_rtp().await {
                if sender.send(packet).is_err() {
                    break;
                }
            }
        });
        Box::pin(async {})
    }));
    Ok((peer, packets))
}

async fn gather_peer_offer(offerer: &RTCPeerConnection) -> Result<RTCSessionDescription> {
    let offer = offerer.create_offer(None).await?;
    let mut gathered = offerer.gathering_complete_promise().await;
    offerer.set_local_description(offer).await?;
    gathered.recv().await;
    offerer
        .local_description()
        .await
        .context("missing peer offer")
}

async fn answer_opus_peer(offerer: &RTCPeerConnection) -> Result<Media> {
    let (state_tx, mut state) = watch::channel(offerer.connection_state());
    offerer.on_peer_connection_state_change(Box::new(move |state| {
        state_tx.send_replace(state);
        Box::pin(async {})
    }));
    let offer = gather_peer_offer(offerer).await?;
    let media = Media::with_codecs(&[], &[AudioCodec::Opus]).await?;
    let answer = media.answer(&offer.sdp).await?;
    offerer
        .set_remote_description(RTCSessionDescription::answer(answer)?)
        .await?;
    media.wait_connected().await?;
    state
        .wait_for(|state| *state == PeerConnectionState::Connected)
        .await?;
    Ok(media)
}

async fn check_rtp_lead_in(audio: &mut mpsc::Receiver<Vec<i16>>, frames: usize) -> Result<()> {
    for index in 0..frames {
        let frame = audio.recv().await.context("missing RTP lead-in frame")?;
        assert_eq!(
            frame, [0; 160],
            "unexpected samples in lead-in frame {index}"
        );
    }
    Ok(())
}

async fn check_pcm_signal(
    audio: &mut broadcast::Receiver<Arc<[i16]>>,
    expected: i16,
) -> Result<()> {
    loop {
        let frame = audio.recv().await?;
        if frame.iter().any(|&sample| sample.unsigned_abs() >= 256) {
            check_samples(frame, expected);
            return Ok(());
        }
    }
}

fn check_samples(samples: impl AsRef<[i16]>, expected: i16) {
    let samples = samples.as_ref();
    assert_eq!(samples.len(), 160);
    assert!(
        samples
            .iter()
            .all(|&sample| (i32::from(sample) - i32::from(expected)).abs() < 256),
        "unexpected G.711 decoded samples: first={:?}, expected={expected}",
        samples.first(),
    );
}

async fn local_registrar() -> Result<(TcpListener, TlsAcceptor, SipConfig, TempDir)> {
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()])?;
    let cert_files = tempfile::tempdir()?;
    let ca = cert_files.path().join("ca.pem");
    std::fs::write(&ca, cert.pem())?;
    let tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_no_client_auth()
    .with_single_cert(
        vec![cert.der().clone()],
        PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into(),
    )?;
    let acceptor = TlsAcceptor::from(Arc::new(tls));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let config = SipConfig {
        wss_url: format!("wss://{}/sip", listener.local_addr()?),
        address: "sip:alice@example.invalid".into(),
        registrar: Some("sip:registrar.example.invalid".into()),
        auth_user: Some("alice-auth".into()),
        origin: Some("https://test.example.invalid".into()),
        ca_pem: Some(ca),
        system_tls: false,
    };
    Ok((listener, acceptor, config, cert_files))
}

#[tokio::test]
async fn classic_tls_authenticates_and_unregisters_on_one_verified_connection() -> Result<()> {
    timeout(TEST_DEADLINE, async {
        let (listener, acceptor, config, _cert_files) = local_registrar().await?;
        let port = listener.local_addr()?.port();
        let (client_finished, wait_for_client) = oneshot::channel();
        let register = async {
            let untrusted = SipConfig {
                ca_pem: None,
                ..config.clone()
            };
            assert!(
                TlsRegistration::connect(&untrusted, "127.0.0.1", port, PASSWORD.into())
                    .await
                    .is_err(),
                "TLS registration accepted an untrusted certificate"
            );
            let registration =
                TlsRegistration::connect(&config, "127.0.0.1", port, PASSWORD.into()).await?;
            registration.close().await?;
            let _ = client_finished.send(());
            Ok::<_, anyhow::Error>(())
        };
        let serve = async {
            let (untrusted, _) = listener.accept().await?;
            ensure!(
                acceptor.accept(untrusted).await.is_err(),
                "TLS client did not reject certificate"
            );
            let (trusted, _) = listener.accept().await?;
            let (reader, mut writer) = tokio::io::split(acceptor.accept(trusted).await?);
            let mut reader = FramedRead::new(reader, SipCodec::new());
            let mut authenticated_expirations = Vec::new();
            while let Some(frame) = reader.next().await.transpose()? {
                let SipCodecType::Message(SipMessage::Request(request)) = frame else {
                    anyhow::bail!("expected a bare SIP request over TLS");
                };
                assert_eq!(request.method, Method::Register);
                let response = registration_response(&request, "TLS")?;
                if response.status_code == StatusCode::OK {
                    let expires = request
                        .headers
                        .iter()
                        .find_map(|header| match header {
                            Header::Expires(value) => Some(value.value().parse::<u32>()),
                            _ => None,
                        })
                        .context("missing REGISTER expiration")??;
                    authenticated_expirations.push(expires);
                }
                let wire = response.to_string();
                let (head, tail) = wire.as_bytes().split_at(wire.len() / 2);
                writer.write_all(head).await?;
                writer.flush().await?;
                writer.write_all(tail).await?;
                writer.flush().await?;
                if authenticated_expirations.len() == 2 {
                    break;
                }
            }
            assert_eq!(authenticated_expirations.as_slice(), [600, 0]);
            wait_for_client
                .await
                .context("client did not receive unregister response")?;
            Ok(())
        };
        tokio::try_join!(register, serve)?;
        Ok(())
    })
    .await
    .context("classic SIP/TLS registration loopback timed out")?
}

#[cfg(feature = "classic-sip")]
type TestLeg = (Call, u32, PcmIo);

// Two independent callers, the softphone under test and a routing-only proxy.
// Each leg has its own SRTP keys, negotiated codec and media clock.
#[cfg(feature = "classic-sip")]
async fn classic_two_calls(
    first_codec: AudioCodec,
    expected_changes: &'static [(usize, bool)],
    exercise: impl AsyncFnOnce(
        &SipClient,
        &mpsc::Sender<Command>,
        &mut broadcast::Receiver<Event>,
        TestLeg,
        TestLeg,
    ) -> Result<()>,
) -> Result<()> {
    timeout(TEST_DEADLINE, async {
        let (listener, acceptor, sip, _cert_files) = local_registrar().await?;
        let port = listener.local_addr()?.port();
        let proxy = tokio::spawn(call_waiting_proxy(listener, acceptor, expected_changes));
        let config = Config {
            sip,
            audio_codecs: Some(vec![AudioCodec::Pcma, AudioCodec::G722]),
            audio_codec: None,
            ice_servers: Vec::new(),
        };
        // The proxy accepts the three authenticated TLS flows in registration order.
        let alice =
            SipClient::connect_tls(&config.sip, "127.0.0.1", port, PASSWORD.into(), true).await?;
        let caller = async |number: &str| {
            let sip = SipConfig {
                address: format!("sip:{number}@example.invalid"),
                auth_user: Some(format!("{number}-auth")),
                ..config.sip.clone()
            };
            SipClient::connect_tls(&sip, "127.0.0.1", port, PASSWORD.into(), false).await
        };
        let bob = caller("200").await?;
        let carol = caller("300").await?;

        let (commands, requests) = mpsc::channel(4);
        let (local, console) = mpsc::channel(4);
        let (events, mut observed) = broadcast::channel(16);
        let (audio_tx, mut audio_rx) = mpsc::unbounded_channel();
        let service = CallService::new(requests, console, events, CancellationToken::new());
        let run = service.run(
            alice,
            &config,
            |media| {
                let (ports, driver) = media.open_pcm()?;
                audio_tx.send(ports).context("missing audio receiver")?;
                Ok(driver)
            },
            |_| {},
        );
        let drive = async {
            let (first, a) =
                answer_call(&bob, "200", first_codec, &commands, &mut observed, None).await?;
            let pcm_a = audio_rx.recv().await.context("missing first audio ports")?;
            let (second, b) = answer_call(
                &carol,
                "300",
                AudioCodec::Pcma,
                &commands,
                &mut observed,
                Some(a),
            )
            .await?;
            let pcm_b = audio_rx
                .recv()
                .await
                .context("missing second audio ports")?;
            assert_ne!(a, b);
            exercise(
                &bob,
                &commands,
                &mut observed,
                (first, a, pcm_a),
                (second, b, pcm_b),
            )
            .await?;
            local.send(LocalCommand::Quit).await?;
            tokio::try_join!(bob.close(), carol.close())?;
            Ok::<_, anyhow::Error>(())
        };
        tokio::try_join!(run, drive)?;
        assert_eq!(proxy.await??, [2, 2, 2]);
        Ok(())
    })
    .await
    .context("two-call SIP/TLS test timed out")?
}

#[tokio::test]
#[cfg(feature = "classic-sip")]
async fn classic_call_waiting_swaps_audio_and_releases_only_the_ended_dialog() -> Result<()> {
    classic_two_calls(
        AudioCodec::Pcma,
        // Auto-hold Bob, swap from Carol to Bob, then hold and retrieve Bob.
        &[(0, true), (1, true), (0, false), (0, true), (0, false)],
        async |bob, commands, observed, (mut first, a, mut pcm_a), (mut second, b, mut pcm_b)| {
            check_audio_focus(&second, &mut pcm_b, &first, &pcm_a).await?;

            // Bob has a free slot, but Alice now has a held and an active call.
            expect_busy(bob, AudioCodec::Pcma).await?;

            commands.send(Command::Swap { id: a }).await?;
            expect_state(observed, b, State::Held).await?;
            expect_state(observed, a, State::Connected).await?;
            check_audio_focus(&first, &mut pcm_a, &second, &pcm_b).await?;

            second.hangup().await?;
            expect_state(observed, b, State::Disconnected).await?;
            assert!(!first.has_ended());
            commands.send(Command::Hold { id: a }).await?;
            expect_state(observed, a, State::Held).await?;
            commands.send(Command::Resume { id: a }).await?;
            expect_state(observed, a, State::Connected).await?;
            commands.send(Command::Drop { id: a }).await?;
            expect_state(observed, a, State::Disconnected).await?;
            first.ended().await;
            Ok(())
        },
    )
    .await
}

mod conference {
    use super::*;

    // Integral periods per 20 ms frame, below both codecs' Nyquist frequencies.
    // The fourth tone is sent to the unused device port to catch a second mic.
    const TONES: [f64; 4] = [500.0, 1150.0, 1750.0, 2450.0];

    fn tone(rate: u32, source: usize) -> Vec<i16> {
        wideband_test_tone(TONES[source])
            .into_iter()
            .step_by((16_000 / rate) as usize)
            .collect()
    }

    // Decode the amplitude of each source independently. Phase varies with
    // the G.722 filter delay. Both wanted signals must overlap in each mix.
    async fn hear(mut output: broadcast::Receiver<Arc<[i16]>>, expected: &[usize]) -> Result<()> {
        let mut matches = 0;
        for _ in 0..10 {
            let frame = output.recv().await?;
            assert!(matches!(frame.len(), 160 | 320));
            let levels = TONES.map(|frequency| {
                let mut i = 0.0;
                let mut q = 0.0;
                for (n, &sample) in frame.iter().enumerate() {
                    let phase = tone_phase(n, frequency * 320.0 / frame.len() as f64);
                    i += f64::from(sample) * phase.cos();
                    q += f64::from(sample) * phase.sin();
                }
                2.0 * i.hypot(q) / frame.len() as f64
            });
            for (source, level) in levels.iter().enumerate() {
                assert!(
                    expected.contains(&source) || *level < 1_000.0,
                    "unexpected source {source}, wanted {expected:?}, levels {levels:?}"
                );
            }
            if expected.iter().all(|&source| levels[source] > 2_000.0) {
                matches += 1;
            }
        }
        ensure!(matches >= 4, "only {matches} frames contained {expected:?}");
        Ok(())
    }

    async fn check_mix(bob: &Call, carol: &Call, device: &PcmIo, suppressed: &PcmIo) -> Result<()> {
        assert!(!bob.media.subscribe_hold().is_held());
        assert!(!carol.media.subscribe_hold().is_held());
        // Drive the test from actual RTP ticks after the resume rather than
        // sleeping. The first tick discards pre-conference microphone input.
        let mut from_bob = bob.media.subscribe_pcm();
        let mut from_carol = carol.media.subscribe_pcm();
        for _ in 0..3 {
            tokio::try_join!(from_bob.recv(), from_carol.recv())?;
        }
        let speaker = device.output.resubscribe();
        let muted = suppressed.output.resubscribe();
        device.input.send(tone(device.sample_rate, 0)).await?;
        suppressed
            .input
            .send(tone(suppressed.sample_rate, 3))
            .await?;
        let (one, two) = (bob.media.player(), carol.media.player());
        let bob_voice = tone(16_000, 1);
        let carol_voice = tone(8_000, 2);
        tokio::try_join!(
            one.play(&bob_voice),
            two.play(&carol_voice),
            hear(speaker, &[1, 2]),
            hear(from_bob, &[0, 2]),
            hear(from_carol, &[0, 1]),
        )?;
        assert!(muted.is_empty(), "second speaker was active");
        Ok(())
    }

    #[cfg(feature = "classic-sip")]
    async fn check_private(remote: &Call, device: &PcmIo, source: usize) -> Result<()> {
        let mut audible = remote.media.subscribe_pcm();
        for _ in 0..3 {
            audible.recv().await?;
        }
        device.input.send(tone(device.sample_rate, 0)).await?;
        let player = remote.media.player();
        let voice = tone(remote.media.pcm_sample_rate()?, source);
        let expected = [source];
        tokio::try_join!(
            player.play(&voice),
            hear(device.output.resubscribe(), &expected),
            hear(audible, &[0]),
        )?;
        Ok(())
    }

    #[tokio::test]
    async fn wss_conference_joins_and_ends_both_webrtc_dialogs() -> Result<()> {
        timeout(TEST_DEADLINE, async {
            // The WSS fixture routes two independent dialogs to one registered
            // peer. Different codecs and tones distinguish their media paths.
            let (sip, _cert_files, proxy) = proxy().await?;
            let caller = SipConfig {
                address: "sip:200@example.invalid".into(),
                auth_user: Some("200-auth".into()),
                ..sip.clone()
            };
            let config = Config {
                sip,
                audio_codecs: Some(vec![AudioCodec::Opus, AudioCodec::Pcma]),
                audio_codec: None,
                ice_servers: Vec::new(),
            };
            let (alice, bob) = tokio::try_join!(
                SipClient::connect(&config.sip, PASSWORD.into(), true),
                SipClient::connect(&caller, PASSWORD.into(), false),
            )?;
            let (commands, requests) = mpsc::channel(4);
            let (local, console) = mpsc::channel(4);
            let (events, mut observed) = broadcast::channel(16);
            let (audio_tx, mut audio_rx) = mpsc::unbounded_channel();
            let service = CallService::new(requests, console, events, CancellationToken::new());
            let run = service.run(
                alice,
                &config,
                |media| {
                    let (ports, driver) = media.open_pcm()?;
                    audio_tx.send(ports).context("missing audio receiver")?;
                    Ok(driver)
                },
                |_| {},
            );
            let drive = async {
                let (mut first, a) = answer_call(
                    &bob,
                    "200",
                    AudioCodec::Opus,
                    &commands,
                    &mut observed,
                    None,
                )
                .await?;
                let (mut second, b) = answer_call(
                    &bob,
                    "200",
                    AudioCodec::Pcma,
                    &commands,
                    &mut observed,
                    Some(a),
                )
                .await?;
                let pcm_a = audio_rx.recv().await.context("missing first audio ports")?;
                let pcm_b = audio_rx
                    .recv()
                    .await
                    .context("missing second audio ports")?;
                assert_eq!((pcm_a.sample_rate, pcm_b.sample_rate), (16_000, 8_000));
                local.send(LocalCommand::Conference).await?;
                expect_state(&mut observed, b, State::Conferenced).await?;
                expect_state(&mut observed, a, State::Conferenced).await?;
                check_mix(&first, &second, &pcm_b, &pcm_a).await?;

                local.send(LocalCommand::HangupConference).await?;
                let first_end = observed.recv().await?;
                let second_end = observed.recv().await?;
                assert_eq!(first_end.state, State::Disconnected);
                assert_eq!(second_end.state, State::Disconnected);
                assert_eq!(
                    [first_end.id, second_end.id].map(|id| id == a || id == b),
                    [true; 2]
                );
                assert_ne!(first_end.id, second_end.id);
                tokio::join!(first.ended(), second.ended());
                local.send(LocalCommand::Quit).await?;
                bob.close().await
            };
            tokio::try_join!(run, drive)?;
            assert_eq!(proxy.await??, [2, 2]);
            Ok(())
        })
        .await
        .context("WSS conference timed out")?
    }

    #[tokio::test]
    #[cfg(feature = "classic-sip")]
    async fn classic_conference_mixes_two_codecs_splits_rejoins_and_survives_owner_bye()
    -> Result<()> {
        classic_two_calls(
            AudioCodec::G722,
            // Only ordinary hold and resume requests reach the test proxy.
            &[
                (0, true),
                (0, false),
                (1, true),
                (1, false),
                (1, true),
                (1, false),
            ],
            async |_, commands, events, (mut bob, a, pcm_a), (mut carol, b, pcm_b)| {
                assert_eq!((pcm_a.sample_rate, pcm_b.sample_rate), (16_000, 8_000));
                commands
                    .send(Command::Conference { id: a, other: b })
                    .await?;
                expect_state(events, b, State::Conferenced).await?;
                expect_state(events, a, State::Conferenced).await?;
                check_mix(&bob, &carol, &pcm_b, &pcm_a).await?;

                // Carol independently holds her dialog. Alice must still
                // hear Bob, even though Carol's leg owns Alice's device.
                carol.set_held(true).await?;
                check_private(&bob, &pcm_b, 1).await?;
                carol.set_held(false).await?;
                check_mix(&bob, &carol, &pcm_b, &pcm_a).await?;

                // Split off the original device owner. Only Bob and Alice
                // can hear each other until the next successful join.
                commands.send(Command::Split { id: b }).await?;
                expect_state(events, b, State::Held).await?;
                expect_state(events, a, State::Connected).await?;
                assert!(carol.media.subscribe_hold().is_held());
                let held = carol.media.subscribe_pcm();
                pcm_b.input.send(tone(pcm_b.sample_rate, 3)).await?;
                check_private(&bob, &pcm_a, 1).await?;
                assert!(held.is_empty(), "parked caller received private speech");

                commands
                    .send(Command::Conference { id: a, other: b })
                    .await?;
                expect_state(events, a, State::Conferenced).await?;
                expect_state(events, b, State::Conferenced).await?;
                check_mix(&bob, &carol, &pcm_a, &pcm_b).await?;

                bob.hangup().await?;
                expect_state(events, a, State::Disconnected).await?;
                expect_state(events, b, State::Connected).await?;
                check_private(&carol, &pcm_b, 2).await?;
                commands.send(Command::Drop { id: b }).await?;
                expect_state(events, b, State::Disconnected).await?;
                carol.ended().await;
                Ok(())
            },
        )
        .await
    }
}

async fn answer_call(
    caller: &SipClient,
    number: &str,
    codec: AudioCodec,
    commands: &mpsc::Sender<Command>,
    observed: &mut broadcast::Receiver<Event>,
    previous: Option<u32>,
) -> Result<(Call, u32)> {
    let media = caller.create_media(&[], &[codec]).await?;
    let answer = async {
        let offer = observed.recv().await?;
        assert_eq!(offer.state, State::Offering);
        assert_eq!(offer.number, number);
        commands.send(Command::Answer { id: offer.id }).await?;
        if let Some(id) = previous {
            expect_state(observed, id, State::Held).await?;
        }
        expect_state(observed, offer.id, State::Connected).await?;
        Ok::<_, anyhow::Error>(offer.id)
    };
    tokio::try_join!(caller.dial("sip:alice@example.invalid", media), answer)
}

#[cfg(feature = "classic-sip")]
async fn check_audio_focus(
    active: &Call,
    active_pcm: &mut PcmIo,
    held: &Call,
    held_pcm: &PcmIo,
) -> Result<()> {
    assert!(!active.media.subscribe_hold().is_held());
    assert!(held.media.subscribe_hold().is_held());
    assert!(held.media.player().queue_dtmf("#").is_err());
    let mut audible = active.media.subscribe_pcm();
    let mut parked = held.media.subscribe_pcm();
    // Wait for the first post-resume tick. Audio submitted while held must
    // never spill into a resumed call, even if its input is still open.
    check_samples(audible.recv().await?, 0);
    held_pcm.input.send(vec![-5_000; 160 * 3]).await?;
    active_pcm.input.send(vec![3_000; 160]).await?;
    check_pcm_signal(&mut audible, 3_000).await?;
    active.media.player().play(&[7_000; 160]).await?;
    check_pcm_signal(&mut active_pcm.output, 7_000).await?;
    // Drive the test from real 20 ms frames, not a wall-clock sleep.
    for _ in 0..8 {
        check_samples(audible.recv().await?, 0);
    }
    loop {
        match parked.try_recv() {
            Ok(frame) => check_samples(frame, 0),
            Err(broadcast::error::TryRecvError::Empty) => return Ok(()),
            Err(error) => return Err(error.into()),
        }
    }
}

#[tokio::test]
#[cfg(feature = "classic-sip")]
async fn classic_sip_tls_call_carries_pcma_and_dtmf_over_srtp() -> Result<()> {
    timeout(TEST_DEADLINE, async {
        let pair =
            Pair::connect_classic(&[AudioCodec::G722, AudioCodec::Pcma], &[AudioCodec::Pcma])
                .await?;
        let (rtp_sender, mut rtp_packets) = mpsc::unbounded_channel();
        pair.bob_call
            .media
            .observe_rtp(Arc::new(IncomingRtp(rtp_sender)));
        assert_eq!(pair.alice_call.media.audio_codec()?, AudioCodec::Pcma);
        assert_eq!(pair.bob_call.media.audio_codec()?, AudioCodec::Pcma);
        let (mut alice_pcm, alice_driver) = pair.alice_call.media.open_pcm()?;
        let (mut bob_pcm, bob_driver) = pair.bob_call.media.open_pcm()?;
        assert_eq!(alice_pcm.sample_rate, 8_000);
        assert_eq!(bob_pcm.sample_rate, 8_000);
        let exchange = async {
            alice_pcm.input.send(vec![3_000; 160 * 3]).await?;
            bob_pcm.input.send(vec![-5_000; 160 * 3]).await?;
            tokio::try_join!(
                check_pcm_signal(&mut alice_pcm.output, -5_000),
                check_pcm_signal(&mut bob_pcm.output, 3_000),
            )?;

            pair.alice_call.media.player().queue_dtmf("#")?;
            loop {
                let packet = rtp_packets.recv().await.context("missing classic RTP")?;
                if packet.header.payload_type != 101 {
                    continue;
                }
                assert_eq!(packet.payload.len(), 4);
                assert_eq!(packet.payload[0], 11, "expected the # event");
                if packet.payload[1] & 0x80 != 0 {
                    break;
                }
            }
            Ok::<_, anyhow::Error>(())
        };
        timeout(Duration::from_secs(5), async {
            tokio::select! {
                result = exchange => result,
                result = alice_driver => {
                    result?;
                    anyhow::bail!("Alice's classic audio driver terminated during the call")
                }
                result = bob_driver => {
                    result?;
                    anyhow::bail!("Bob's classic audio driver terminated during the call")
                }
            }
        })
        .await
        .context("classic SRTP audio and DTMF exchange timed out")??;
        pair.finish().await
    })
    .await
    .context("classic SIP/TLS call loopback timed out")?
}

#[tokio::test]
#[cfg(feature = "classic-sip")]
async fn classic_sip_tls_call_carries_g722_and_dtmf_over_srtp() -> Result<()> {
    timeout(TEST_DEADLINE, async {
        let mut pair =
            Pair::connect_classic(&[AudioCodec::G722], &[AudioCodec::Pcma, AudioCodec::G722])
                .await?;
        for media in [&pair.alice_call.media, &pair.bob_call.media] {
            assert_eq!(media.audio_codec()?, AudioCodec::G722);
            assert_eq!(media.pcm_sample_rate()?, 16_000);
        }

        let retained = Arc::new(FirstOutgoingRtp::default());
        pair.alice_call.media.observe_rtp(retained.clone());
        let (sender, mut packets) = mpsc::unbounded_channel();
        pair.bob_call
            .media
            .observe_rtp(Arc::new(IncomingRtp(sender)));
        let alice_player = pair.alice_call.media.player();
        let bob_player = pair.bob_call.media.player();
        let mut alice_audio = pair.alice_call.media.take_pcm()?;
        let mut bob_audio = pair.bob_call.media.take_pcm()?;
        let from_alice = wideband_test_tone(1_000.0).repeat(3);
        let from_bob = wideband_test_tone(5_000.0);
        let check_rtp = async {
            let first = packets
                .recv()
                .await
                .context("missing first G.722 RTP packet")?;
            assert_eq!(first.header.payload_type, 9);
            assert_eq!(first.payload.len(), 160);
            check_dtmf_timing(&alice_player, &mut packets, 9, 101, 160).await
        };
        tokio::try_join!(
            alice_player.play(&from_alice),
            bob_player.play(&from_bob),
            check_wideband_tone(&mut alice_audio, 5_000.0, 3_000.0),
            check_wideband_tone(&mut bob_audio, 1_000.0, 5_000.0),
            check_rtp,
        )?;
        let first = retained
            .0
            .get()
            .context("missing retained outbound G.722 RTP")?;
        assert_eq!(first.header.payload_type, 9);
        let expected =
            audio_codec::create_encoder(audio_codec::CodecType::G722).encode(&from_alice[..320]);
        assert_eq!(first.payload.as_ref(), expected.as_slice());
        pair.finish().await
    })
    .await
    .context("classic SIP/TLS G.722 loopback timed out")?
}

#[cfg(feature = "classic-sip")]
async fn call_waiting_proxy(
    listener: TcpListener,
    acceptor: TlsAcceptor,
    expected_changes: &'static [(usize, bool)],
) -> Result<[u32; 3]> {
    let (to_alice, alice_rx) = mpsc::channel(16);
    let (from_alice, mut outgoing) = mpsc::channel(16);
    let (to_bob, bob_rx) = mpsc::channel(16);
    let (to_carol, carol_rx) = mpsc::channel(16);
    let mut peers = Vec::new();
    for (forward, inbox) in [
        (from_alice, alice_rx),
        (to_alice.clone(), bob_rx),
        (to_alice, carol_rx),
    ] {
        let (stream, _) = listener.accept().await?;
        peers.push(tokio::spawn(classic_proxy_endpoint(
            stream,
            acceptor.clone(),
            forward,
            inbox,
        )));
    }

    // Both callers always dial Alice. In the reverse direction, match the
    // remote identity even for BYE or re-INVITE initiated by Alice.
    let mut previous = [None, None];
    let mut changes = Vec::new();
    while let Some(message) = outgoing.recv().await {
        let remote = match &message {
            SipMessage::Request(request) => {
                request.headers.iter().find(|h| matches!(h, Header::To(_)))
            }
            SipMessage::Response(response) => response
                .headers
                .iter()
                .find(|h| matches!(h, Header::From(_))),
        }
        .context("missing remote identity in SIP message")?;
        let (target, index) = if remote.value().contains("sip:200@") {
            (&to_bob, 0)
        } else {
            ensure!(remote.value().contains("sip:300@"), "unexpected SIP peer");
            (&to_carol, 1)
        };
        let body = match &message {
            SipMessage::Response(response) => response.body(),
            SipMessage::Request(request) => request.body(),
        };
        if !body.is_empty() {
            let sdp = std::str::from_utf8(body)?;
            let (version, stable) = stable_classic_sdp(sdp)?;
            if let Some((old_version, original)) = &previous[index] {
                ensure!(version > *old_version, "SDP version did not advance");
                ensure!(
                    &stable == original,
                    "hold changed the negotiated SRTP session"
                );
                let held = sdp.lines().any(|line| line == "a=inactive");
                ensure!(
                    held || sdp.lines().any(|line| line == "a=sendrecv"),
                    "missing hold direction"
                );
                changes.push((index, held));
            }
            previous[index] = Some((version, stable));
        }
        let _ = target.send(message).await;
    }
    assert_eq!(changes, expected_changes);
    let mut registrations = [0; 3];
    for (count, peer) in registrations.iter_mut().zip(peers) {
        *count = peer.await??;
    }
    Ok(registrations)
}

#[cfg(feature = "classic-sip")]
fn stable_classic_sdp(sdp: &str) -> Result<(u64, Vec<String>)> {
    // Compare every line other than the media direction and origin version.
    // Never print the SDP in an assertion, since it includes SDES keys.
    let mut version = None;
    let mut stable = Vec::new();
    for line in sdp.lines() {
        if line.starts_with("o=") {
            let mut fields: Vec<_> = line.split_ascii_whitespace().collect();
            let field = fields.get_mut(2).context("missing SDP origin version")?;
            version = Some(field.parse()?);
            *field = "-";
            stable.push(fields.join(" "));
        } else if !matches!(line, "a=inactive" | "a=sendrecv") {
            stable.push(line.to_owned());
        }
    }
    Ok((version.context("missing SDP origin")?, stable))
}

#[cfg(feature = "classic-sip")]
async fn classic_proxy(listener: TcpListener, acceptor: TlsAcceptor) -> Result<[u32; 2]> {
    let (a, _) = listener.accept().await?;
    let (b, _) = listener.accept().await?;
    let (send_a, recv_a) = mpsc::channel(16);
    let (send_b, recv_b) = mpsc::channel(16);
    let (a, b) = tokio::try_join!(
        classic_proxy_endpoint(a, acceptor.clone(), send_b, recv_a),
        classic_proxy_endpoint(b, acceptor, send_a, recv_b),
    )?;
    Ok([a, b])
}

#[cfg(feature = "classic-sip")]
async fn classic_proxy_endpoint(
    stream: TcpStream,
    acceptor: TlsAcceptor,
    other: mpsc::Sender<SipMessage>,
    mut relay: mpsc::Receiver<SipMessage>,
) -> Result<u32> {
    let (reader, mut writer) = tokio::io::split(acceptor.accept(stream).await?);
    let mut reader = FramedRead::new(reader, SipCodec::new());
    let mut authenticated = 0;
    loop {
        let wire = tokio::select! {
            Some(message) = relay.recv() => message.to_bytes(),
            frame = reader.next() => match frame.transpose()? {
                Some(SipCodecType::Message(SipMessage::Request(request))) if request.method == Method::Register => {
                    let response = registration_response(&request, "TLS")?;
                    if response.status_code == StatusCode::OK {
                        authenticated += 1;
                    }
                    SipMessage::Response(response).to_bytes()
                }
                Some(SipCodecType::Message(message)) => {
                    ensure!(authenticated > 0, "peer has not registered over TLS");
                    check_classic_sdp(&message)?;
                    // The other peer may have already deregistered.
                    let _ = other.send(message).await;
                    continue;
                }
                Some(SipCodecType::KeepaliveRequest) => KEEPALIVE_RESPONSE.to_vec(),
                Some(SipCodecType::KeepaliveResponse) => continue,
                None => break,
            }
        };
        writer.write_all(&wire).await?;
        writer.flush().await?;
    }
    Ok(authenticated)
}

#[cfg(feature = "classic-sip")]
fn check_classic_sdp(message: &SipMessage) -> Result<()> {
    let body = match message {
        SipMessage::Request(request) => request.body(),
        SipMessage::Response(response) => response.body(),
    };
    if !body.is_empty() {
        let sdp = std::str::from_utf8(body).context("invalid classic SDP encoding")?;
        let mut audio = sdp
            .lines()
            .find_map(|line| line.strip_prefix("m=audio "))
            .context("classic SDP has no audio stream")?
            .split_ascii_whitespace();
        ensure!(
            audio.nth(1) == Some("RTP/SAVP"),
            "classic audio must use RTP/SAVP"
        );
        let mut voice = false;
        for payload in audio {
            let mapping = match payload {
                "8" => "a=rtpmap:8 PCMA/8000",
                "9" => "a=rtpmap:9 G722/8000",
                _ => continue,
            };
            ensure!(
                sdp.lines().any(|line| line == mapping),
                "classic SDP has an incorrect mapping for payload {payload}"
            );
            voice = true;
        }
        ensure!(voice, "classic SDP has no PCMA or G.722 payload");
        ensure!(
            sdp.lines().any(|line| line.starts_with("a=crypto:")),
            "classic SDP must negotiate SRTP keys"
        );
    }
    Ok(())
}

async fn proxy() -> Result<(SipConfig, TempDir, JoinHandle<Result<[u32; 2]>>)> {
    let (listener, acceptor, config, cert_files) = local_registrar().await?;
    let proxy = tokio::spawn(async move {
        let (a, _) = listener.accept().await?;
        let (b, _) = listener.accept().await?;
        let (send_a, recv_a) = mpsc::channel(16);
        let (send_b, recv_b) = mpsc::channel(16);
        let (a, b) = tokio::try_join!(
            proxy_endpoint(a, acceptor.clone(), send_b, recv_a),
            proxy_endpoint(b, acceptor, send_a, recv_b),
        )?;
        Ok([a, b])
    });
    Ok((config, cert_files, proxy))
}

async fn proxy_endpoint(
    stream: TcpStream,
    acceptor: TlsAcceptor,
    other: mpsc::Sender<Message>,
    mut relay: mpsc::Receiver<Message>,
) -> Result<u32> {
    let tls: TlsStream<_> = acceptor.accept(stream).await?;
    let mut socket =
        tokio_tungstenite::accept_hdr_async(tls, |request: &Upgrade, mut response: Upgraded| {
            assert_eq!(request.uri().path(), "/sip");
            assert_eq!(request.headers()[ORIGIN], "https://test.example.invalid");
            assert_eq!(request.headers()[SEC_WEBSOCKET_PROTOCOL], "sip");
            response
                .headers_mut()
                .insert(SEC_WEBSOCKET_PROTOCOL, "sip".parse().unwrap());
            Ok(response)
        })
        .await?;
    let mut authenticated = 0;
    loop {
        tokio::select! {
            Some(message) = relay.recv() => socket.send(message).await?,
            wire = socket.next() => {
                let Some(wire) = wire.transpose()? else { break };
                let message = match wire {
                    Message::Text(ref text) => SipMessage::try_from(text.as_str())?,
                    Message::Binary(ref bytes) => SipMessage::try_from(bytes.as_ref())?,
                    Message::Close(_) => break,
                    _ => continue,
                };
                if let SipMessage::Request(request) = &message {
                    if request.method == Method::Register {
                        let response = registration_response(request, "WSS")?;
                        if response.status_code == StatusCode::OK {
                            authenticated += 1;
                        }
                        socket.send(Message::Text(response.to_string().into())).await?;
                        continue;
                    }
                    if request.method == Method::Invite && authenticated == 0 {
                        let from = request.headers.iter()
                            .find(|header| matches!(header, Header::From(_)))
                            .context("guest INVITE has no From header")?;
                        ensure!(
                            from.value().contains("@anonymous.invalid"),
                            "guest INVITE used a registered identity"
                        );
                    }
                }
                // A late transaction ACK can arrive after the other peer
                // unregisters. This endpoint must still honor its own REGISTER.
                let _ = other.send(wire).await;
            }
        }
    }
    Ok(authenticated)
}

fn registration_response(request: &Request, transport: &str) -> Result<Response> {
    ensure!(
        request.uri.to_string() == "sip:registrar.example.invalid",
        "unexpected registrar URI"
    );
    let aor = request
        .headers
        .iter()
        .find(|header| matches!(header, Header::To(_)))
        .context("REGISTER has no To header")?;
    let expected_user = if aor.value().contains("sip:alice@example.invalid") {
        "alice-auth"
    } else if aor.value().contains("sip:200@example.invalid") {
        "200-auth"
    } else if aor.value().contains("sip:300@example.invalid") {
        "300-auth"
    } else {
        ensure!(
            aor.value().contains("sip:bob@example.invalid"),
            "unexpected address of record"
        );
        "bob-auth"
    };
    let mut status = StatusCode::Unauthorized;
    let mut response_headers = Headers::default();
    for header in request.headers.iter() {
        match header {
            Header::Via(via) => ensure!(
                via.value().starts_with(&format!("SIP/2.0/{transport} ")),
                "Via must advertise {transport}"
            ),
            Header::Authorization(auth) => {
                let digest = typed::Authorization::parse(auth.value())?;
                ensure!(digest.username == expected_user, "wrong Digest username");
                ensure!(
                    digest.nonce == NONCE && digest.realm == REALM,
                    "wrong Digest challenge fields"
                );
                ensure!(
                    verify_digest(&digest, PASSWORD, &Method::Register, auth.value()),
                    "bad Digest response"
                );
                status = StatusCode::OK;
            }
            _ => {}
        }
        if matches!(
            header,
            Header::Via(_) | Header::To(_) | Header::From(_) | Header::CallId(_) | Header::CSeq(_)
        ) {
            response_headers.push(header.clone());
        }
    }
    if status == StatusCode::Unauthorized {
        response_headers.push(Header::WwwAuthenticate(
            format!("Digest realm=\"{REALM}\", nonce=\"{NONCE}\", algorithm=SHA-256, qop=\"auth\"")
                .into(),
        ));
    } else if let Some(expiry) = request
        .headers
        .iter()
        .find(|header| matches!(header, Header::Expires(_)))
    {
        response_headers.push(expiry.clone());
    }
    response_headers.push(Header::ContentLength(0.into()));
    Ok(Response {
        status_code: status,
        wire_reason: None,
        version: request.version.clone(),
        headers: response_headers,
        body: Vec::new(),
    })
}

#[tokio::test]
async fn sip_refer_waits_for_matching_final_notify_and_keeps_failed_calls_usable() -> Result<()> {
    timeout(TEST_DEADLINE, async {
        let (listener, acceptor, config, _cert_files) = local_registrar().await?;
        let proxy = tokio::spawn(refer_proxy(listener, acceptor));
        let bob_config = SipConfig {
            address: "sip:bob@example.invalid".into(),
            auth_user: Some("bob-auth".into()),
            ..config.clone()
        };
        // Register in order so the fixture can intercept only Alice's requests.
        let alice = SipClient::connect(&config, PASSWORD.into(), true).await?;
        let mut bob = SipClient::connect(&bob_config, PASSWORD.into(), true).await?;
        let call = async |bob: &mut SipClient| -> Result<(Call, Call)> {
            let (outbound, inbound) = tokio::try_join!(
                Media::new(&[], AudioCodec::Pcmu),
                Media::new(&[], AudioCodec::Pcmu),
            )?;
            tokio::try_join!(
                alice.dial("sip:bob@example.invalid", outbound),
                bob.answer_next(inbound),
            )
        };
        let (mut original, mut peer) = call(&mut bob).await?;
        // A peer cannot instruct our softphone to make arbitrary calls.
        let result = peer.transfer("sip:300@example.invalid").await;
        assert!(result.unwrap_err().to_string().contains("405"));
        let error = original
            .transfer("sip:300@example.invalid")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("486"), "{error}");
        assert!(!original.has_ended() && !peer.has_ended());
        original.set_held(true).await?;
        assert!(peer.media.subscribe_hold().is_held());

        let (mut consultation, mut other) = call(&mut bob).await?;
        let outgoing = consultation.transfer_target()?;
        let incoming = other.transfer_target()?;
        assert!(outgoing.starts_with("sip:bob@example.invalid?Replaces="));
        assert!(incoming.starts_with("sip:alice@example.invalid?Replaces="));
        let tags = |target: &str| {
            let (_, query) = target.split_once('?').unwrap();
            let (_, value) = url::form_urlencoded::parse(query.as_bytes())
                .next()
                .unwrap();
            let (id, tags) = value.split_once(";to-tag=").unwrap();
            let (to, from) = tags.split_once(";from-tag=").unwrap();
            (id.to_owned(), to.to_owned(), from.to_owned())
        };
        let (id, to, from) = tags(&outgoing);
        assert_ne!(to, from);
        assert_eq!(tags(&incoming), (id, from, to));
        original.transfer(&outgoing).await?;
        // The controller decides when to release both local legs.
        assert!(!original.has_ended() && !consultation.has_ended());
        tokio::try_join!(original.hangup(), consultation.hangup())?;
        tokio::join!(peer.ended(), other.ended());
        tokio::try_join!(alice.close(), bob.close())?;
        let (addresses, replies) = proxy.await??;
        assert_eq!(
            addresses,
            [
                "<sip:300@example.invalid>".to_owned(),
                format!("<{outgoing}>")
            ]
        );
        assert_eq!(replies, [200, 481, 200, 200]);
        Ok(())
    })
    .await
    .context("REFER loopback timed out")?
}

/// Route normal calls between two existing WSS endpoints. Act as the PBX for
/// Alice's REFERs only, without contacting any real transfer destination.
async fn refer_proxy(
    listener: TcpListener,
    acceptor: TlsAcceptor,
) -> Result<(Vec<String>, Vec<u16>)> {
    use rsipstack::sip::prelude::HeadersExt;

    let (to_alice, alice_rx) = mpsc::channel(16);
    let (from_alice, mut outgoing) = mpsc::channel(16);
    let (to_bob, bob_rx) = mpsc::channel(16);
    let (a, _) = listener.accept().await?;
    let alice = tokio::spawn(proxy_endpoint(a, acceptor.clone(), from_alice, alice_rx));
    let (b, _) = listener.accept().await?;
    let bob = tokio::spawn(proxy_endpoint(b, acceptor, to_alice.clone(), bob_rx));
    let mut addresses = Vec::new();
    let mut replies = Vec::new();
    while let Some(wire) = outgoing.recv().await {
        match SipMessage::try_from(wire.to_text()?)? {
            SipMessage::Request(request) if request.method == Method::Refer => {
                let destination = request
                    .headers
                    .iter()
                    .find(|h| matches!(h, Header::ReferTo(_)))
                    .context("REFER missing Refer-To")?;
                addresses.push(destination.value().to_owned());
                let from = request.from_header()?.value();
                let to = request.to_header()?.value();
                let call = request.call_id_header()?.value();
                let cseq = request.cseq_header()?.seq()?;
                let accepted = Message::Text(
                    format!(
                        "SIP/2.0 202 Accepted\r\nVia: {}\r\nFrom: {from}\r\nTo: {to}\r\n\
                     Call-ID: {call}\r\nCSeq: {cseq} REFER\r\nContent-Length: 0\r\n\r\n",
                        request.via_header()?.value()
                    )
                    .into(),
                );
                let notify = |sequence: u32, event: String, state: &str, status: &str| {
                    let body = format!("SIP/2.0 {status}\r\n");
                    Message::Text(format!(
                        "NOTIFY sip:alice@example.invalid SIP/2.0\r\n\
                         Via: SIP/2.0/WSS pbx.example.invalid;branch=z9hG4bK-nt-{sequence}\r\n\
                         Max-Forwards: 70\r\nFrom: {to}\r\nTo: {from}\r\nCall-ID: {call}\r\n\
                         CSeq: {sequence} NOTIFY\r\nEvent: {event}\r\nSubscription-State: {state}\r\n\
                         Content-Type: message/sipfrag;version=2.0\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()).into())
                };
                let done = "terminated;reason=noresource";
                let event = format!("refer;id={cseq}");
                if addresses.len() == 1 {
                    to_alice.send(accepted).await?;
                    to_alice
                        .send(notify(
                            500,
                            "refer".into(),
                            "active;expires=60",
                            "100 Trying",
                        ))
                        .await?;
                    to_alice
                        .send(notify(
                            501,
                            format!("refer;id={}", cseq + 1),
                            done,
                            "200 OK",
                        ))
                        .await?;
                    to_alice
                        .send(notify(502, event, done, "486 Busy Here"))
                        .await?;
                } else {
                    // A final notification is allowed to beat the REFER response.
                    to_alice.send(notify(503, event, done, "200 OK")).await?;
                    to_alice.send(accepted).await?;
                }
            }
            SipMessage::Response(response)
                if response.cseq_header()?.method()? == Method::Notify =>
            {
                replies.push(response.status_code.code());
            }
            _ => {
                let _ = to_bob.send(wire).await;
            }
        }
    }
    assert_eq!(alice.await??, 2);
    assert_eq!(bob.await??, 2);
    Ok((addresses, replies))
}
