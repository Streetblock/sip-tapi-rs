use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use futures_util::{SinkExt, StreamExt};
use rsipstack::dialog::authenticate::verify_digest;
use rsipstack::sip::{Header, Headers, Method, Request, Response, SipMessage, StatusCode, typed};
use rustls::pki_types::PrivatePkcs8KeyDer;
use sip_tapi_rs::config::{AudioCodec, SipConfig};
use sip_tapi_rs::media::{Media, RtpObserver, RtpPacket};
use sip_tapi_rs::sip::{Call, SipClient};
use tempfile::TempDir;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{Request as Upgrade, Response as Upgraded};
use tokio_tungstenite::tungstenite::http::header::{ORIGIN, SEC_WEBSOCKET_PROTOCOL};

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
            alice.dial("sip:bob@example.invalid", Media::new(&[], codec).await?),
            bob.answer_next(Media::new(&[], codec).await?),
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

    async fn finish(mut self) -> Result<()> {
        self.bob_call.hangup().await?;
        timeout(Duration::from_secs(5), self.alice_call.ended())
            .await
            .context("remote BYE did not end the call")?;
        ensure!(
            self.alice_call.has_ended(),
            "caller stayed in the dialog after BYE"
        );
        ensure!(
            self.alice_call
                .media
                .player()
                .play(&[0; 160])
                .await
                .is_err(),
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
async fn manual_incoming_offer_can_be_answered_or_declined() -> Result<()> {
    timeout(TEST_DEADLINE, async {
        let (config, _cert_files, proxy) = proxy().await?;
        let bob_config = SipConfig {
            address: "sip:bob@example.invalid".into(),
            auth_user: Some("bob-auth".into()),
            ..config.clone()
        };
        let (alice, mut bob) = tokio::try_join!(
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

fn check_samples(samples: Vec<i16>, expected: i16) {
    assert_eq!(samples.len(), 160);
    assert!(
        samples
            .iter()
            .all(|&sample| (i32::from(sample) - i32::from(expected)).abs() < 256),
        "unexpected G.711 decoded samples: first={:?}, expected={expected}",
        samples.first(),
    );
}

async fn proxy() -> Result<(SipConfig, TempDir, JoinHandle<Result<[u32; 2]>>)> {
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
                        let response = registration_response(request)?;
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

fn registration_response(request: &Request) -> Result<Response> {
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
                via.value().starts_with("SIP/2.0/WSS "),
                "Via must advertise WSS"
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
