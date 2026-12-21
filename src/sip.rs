use std::fmt;
use std::future::pending;
use std::io::{self, BufReader};
use std::net::IpAddr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use futures_util::{SinkExt, StreamExt};
use rsipstack::dialog::authenticate::Credential;
use rsipstack::dialog::dialog::{DialogState, DialogStateReceiver};
use rsipstack::dialog::dialog_layer::DialogLayer;
use rsipstack::dialog::invitation::{DialogGuard, InviteAsyncResult, InviteOption};
use rsipstack::dialog::invite_dialog::InviteDialog;
use rsipstack::dialog::registration::Registration;
use rsipstack::sip::prelude::{HeadersExt, ToTypedHeader};
use rsipstack::sip::{
    Header, Method, Param, Scheme, SipMessage, StatusCode, Transport, Uri, typed,
};
use rsipstack::transaction::endpoint::EndpointBuilder;
use rsipstack::transaction::make_tag;
use rsipstack::transaction::transaction::Transaction;
use rsipstack::transport::channel::ChannelConnection;
use rsipstack::transport::{SipAddr, SipConnection, TransportEvent, TransportLayer};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior, interval_at, sleep, sleep_until, timeout};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::error::{Error as WebSocketError, ProtocolError};
use tokio_tungstenite::tungstenite::http::header::{ORIGIN, SEC_WEBSOCKET_PROTOCOL};
use tokio_tungstenite::tungstenite::protocol::{Message, WebSocketConfig};
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, connect_async_tls_with_config,
};
use tokio_util::sync::CancellationToken;

use crate::config::{AudioCodec, IceServerConfig, SipConfig};
use crate::media::Media;

mod stream;
mod target;
mod udp;
pub use target::{PlainTransport, SipTarget, SipTarget as TlsTarget};

const REGISTER_EXPIRY: u32 = 600;
const SIP_TIMEOUT: Duration = Duration::from_secs(15);
const SDP_CONTENT_TYPE: &str = "application/sdp";

type SipSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// A temporary signaling failure. A new SIP connection can be attempted.
#[derive(Debug)]
pub struct SipUnavailable;

impl fmt::Display for SipUnavailable {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("SIP signaling unavailable")
    }
}

impl std::error::Error for SipUnavailable {}

enum SignalingTarget<'a> {
    Wss,
    Tls(TlsTarget<'a>),
    Plain(PlainTransport, &'a str, u16),
}

/// Line authentication is explicit: a missing password must never select it.
pub enum TlsAuth {
    Password(String),
    Line,
}

impl TlsAuth {
    fn password(self) -> Result<String> {
        match self {
            Self::Line => Ok(String::new()),
            Self::Password(value) => {
                ensure!(!value.is_empty(), "SIP_PASSWORD is empty");
                Ok(value)
            }
        }
    }
}

enum SignalingSocket {
    Wss(Box<SipSocket>),
    Stream(stream::StreamSocket),
    Udp(udp::UdpSocket),
}

#[derive(Clone, Copy)]
enum MediaProfile {
    WebRtc,
    Srtp(IpAddr),
    Rtp(IpAddr, PlainTransport),
}

impl MediaProfile {
    fn accepts(self, media: &Media) -> bool {
        match self {
            Self::WebRtc => !media.is_classic(),
            Self::Srtp(_) => media.is_classic() && !media.is_plain_rtp(),
            Self::Rtp(..) => media.is_plain_rtp(),
        }
    }
}

fn classic_flow(
    socket: SignalingSocket,
    local: std::net::SocketAddr,
    transport: Transport,
) -> Result<(SignalingSocket, SipAddr, Uri, MediaProfile)> {
    let profile = match transport {
        Transport::Tls => MediaProfile::Srtp(local.ip()),
        Transport::Tcp => MediaProfile::Rtp(local.ip(), PlainTransport::Tcp),
        Transport::Udp => MediaProfile::Rtp(local.ip(), PlainTransport::Udp),
        _ => bail!("invalid classic SIP transport"),
    };
    let flow = SipAddr {
        r#type: Some(transport),
        addr: local.into(),
    };
    let mut contact = Uri::try_from(format!("sip:{local}"))?;
    contact.params.push(Param::Transport(transport));
    Ok((socket, flow, contact, profile))
}

pub struct SipClient {
    dialogs: Arc<DialogLayer>,
    address: Uri,
    contact: Uri,
    account: Option<RegisteredAccount>,
    pending: mpsc::Receiver<IncomingCall>,
    call_slot: Arc<Semaphore>,
    stop: CancellationToken,
    failure: Arc<OnceLock<String>>,
    profile: MediaProfile,
}

/// A classic SIP/TLS registration for clients that only need signaling.
pub struct TlsRegistration(SipClient);

impl TlsRegistration {
    /// Register using SIP over TCP/TLS with certificate validation for `host`.
    /// The account and registrar come from `config`, and `host` identifies the outbound proxy.
    pub async fn connect(
        config: &SipConfig,
        host: &str,
        port: u16,
        password: String,
    ) -> Result<Self> {
        Self::connect_with(
            config,
            TlsTarget::Direct { host, port },
            TlsAuth::Password(password),
        )
        .await
    }

    /// Register without opening an audio device or accepting calls.
    pub async fn connect_with(
        config: &SipConfig,
        target: TlsTarget<'_>,
        auth: TlsAuth,
    ) -> Result<Self> {
        let client = SipClient::open(
            config,
            Some(auth.password()?),
            false,
            SignalingTarget::Tls(target),
        )
        .await?;
        Ok(Self(client))
    }

    pub async fn close(self) -> Result<()> {
        self.0.close().await
    }

    /// Require confirmation for both REGISTER and removal of this exact binding.
    pub async fn probe(config: &SipConfig, target: TlsTarget<'_>, auth: TlsAuth) -> Result<()> {
        let registration = Self::connect_with(config, target, auth).await?;
        registration.0.unregister().await
    }
}

struct RegisteredAccount {
    registrar: Uri,
    credential: Credential,
    registration: Arc<Mutex<Registration>>,
    refresh_stop: CancellationToken,
}

struct IncomingCall {
    transaction: Transaction,
    permit: OwnedSemaphorePermit,
}

pub struct OfferedCall {
    caller: String,
    offer: String,
    pending: Option<IncomingDialog>,
    profile: MediaProfile,
}

struct IncomingDialog {
    dialog: InviteDialog,
    states: DialogStateReceiver,
    stop: CancellationToken,
    guard: DialogGuard,
    permit: OwnedSemaphorePermit,
}

struct OutgoingDialog {
    dialog: InviteDialog,
    dialogs: Arc<DialogLayer>,
    task: Option<JoinHandle<InviteAsyncResult>>,
    permit: Option<OwnedSemaphorePermit>,
}

pub struct Call {
    pub media: Media,
    dialog: InviteDialog,
    states: DialogStateReceiver,
    stop: CancellationToken,
    guard: Option<DialogGuard>,
    _permit: OwnedSemaphorePermit,
}

impl SipClient {
    pub async fn connect(
        config: &SipConfig,
        password: String,
        receive_calls: bool,
    ) -> Result<Self> {
        ensure!(!password.is_empty(), "SIP_PASSWORD is empty");
        Self::open(config, Some(password), receive_calls, SignalingTarget::Wss).await
    }

    /// Connect classic SIP/TLS with mandatory SDES-SRTP media for calls.
    /// This profile requires the `classic-sip` feature and negotiates G.722 or PCMA.
    pub async fn connect_tls(
        config: &SipConfig,
        host: &str,
        port: u16,
        password: String,
        receive_calls: bool,
    ) -> Result<Self> {
        Self::connect_tls_with(
            config,
            TlsTarget::Direct { host, port },
            TlsAuth::Password(password),
            receive_calls,
        )
        .await
    }

    pub async fn connect_tls_with(
        config: &SipConfig,
        target: TlsTarget<'_>,
        auth: TlsAuth,
        receive_calls: bool,
    ) -> Result<Self> {
        ensure!(
            cfg!(feature = "classic-sip"),
            "enable the classic-sip Cargo feature"
        );
        Self::open(
            config,
            Some(auth.password()?),
            receive_calls,
            SignalingTarget::Tls(target),
        )
        .await
    }

    /// Explicit unencrypted SIP/TCP or SIP/UDP with RTP/AVP. No line authentication
    /// and no fallback from TLS or WSS. Use only on a trusted network.
    pub async fn connect_plain(
        config: &SipConfig,
        target: SipTarget<'_>,
        transport: PlainTransport,
        password: String,
        receive_calls: bool,
    ) -> Result<Self> {
        ensure!(
            cfg!(feature = "classic-sip"),
            "enable the classic-sip Cargo feature"
        );
        ensure!(!password.is_empty(), "SIP_PASSWORD is empty");
        let mut last_error = None;
        for (host, port) in target.servers(transport.service()).await? {
            // UDP connect alone cannot determine reachability. Try the next SRV
            // target after a transport failure, never after rejected credentials.
            match Self::open(
                config,
                Some(password.clone()),
                receive_calls,
                SignalingTarget::Plain(transport, &host, port),
            )
            .await
            {
                Err(error) if error.is::<SipUnavailable>() => last_error = Some(error),
                result => return result,
            }
        }
        Err(last_error.context("no usable SIP proxy")?)
    }

    /// Create a media session matching this client's signaling profile.
    pub async fn create_media(
        &self,
        ice_servers: &[IceServerConfig],
        codecs: &[AudioCodec],
    ) -> Result<Media> {
        create_media(self.profile, ice_servers, codecs).await
    }

    /// Open a WSS flow for outbound calls on a service that accepts guest calls.
    pub async fn connect_guest(config: &SipConfig) -> Result<Self> {
        Self::open(config, None, false, SignalingTarget::Wss).await
    }

    async fn open(
        config: &SipConfig,
        password: Option<String>,
        receive_calls: bool,
        target: SignalingTarget<'_>,
    ) -> Result<Self> {
        let address = if password.is_some() {
            ensure!(
                !config.address.contains('{')
                    && config.auth_user.as_deref() != Some("{sip_username}"),
                "replace the placeholders in sip.address and sip.auth_user"
            );
            parse_uri(&config.address, "sip.address")?
        } else {
            Uri::try_from(format!("sip:anonymous.{}@anonymous.invalid", make_tag()))?
        };
        let identity = address
            .auth
            .as_ref()
            .context("sip.address needs a username")?;
        let account = if let Some(password) = password {
            let mut registrar = match config.registrar.as_deref() {
                Some(uri) => parse_uri(uri, "sip.registrar")?,
                None => address.clone(),
            };
            ensure!(
                config.registrar.is_none() || registrar.auth.is_none(),
                "sip.registrar needs a host URI"
            );
            if let SignalingTarget::Plain(transport, ..) = target {
                transport.validate_uri(&address)?;
                transport.validate_uri(&registrar)?;
            }
            registrar.auth = None;
            let credential = Credential {
                username: identity.user.clone(),
                password,
                realm: None,
                auth_username: config.auth_user.clone(),
            };
            Some((registrar, credential))
        } else {
            None
        };
        let (socket, flow, mut contact, profile) = match target {
            SignalingTarget::Wss => {
                let socket = connect_wss(config).await?;
                let local_addr = match socket.get_ref() {
                    MaybeTlsStream::Rustls(tls) => tls.get_ref().0.local_addr()?,
                    MaybeTlsStream::NativeTls(tls) => {
                        tls.get_ref().get_ref().get_ref().local_addr()?
                    }
                    _ => bail!("expected a TLS WebSocket"),
                };
                let flow = SipAddr {
                    r#type: Some(Transport::Wss),
                    addr: local_addr.into(),
                };
                let mut contact = Uri::try_from(format!("sip:{}.invalid", make_tag()))?;
                contact.params.push(Param::Transport(Transport::Ws));
                (
                    SignalingSocket::Wss(Box::new(socket)),
                    flow,
                    contact,
                    MediaProfile::WebRtc,
                )
            }
            SignalingTarget::Tls(target) => {
                let socket = target.connect_tls(config).await?;
                let local = socket.local_addr()?;
                classic_flow(SignalingSocket::Stream(socket), local, Transport::Tls)?
            }
            SignalingTarget::Plain(transport, host, port) => match transport {
                PlainTransport::Tcp => {
                    let socket = stream::StreamSocket::plain(host, port).await?;
                    let local = socket.local_addr()?;
                    classic_flow(SignalingSocket::Stream(socket), local, Transport::Tcp)?
                }
                PlainTransport::Udp => {
                    let socket = udp::UdpSocket::connect(host, port).await?;
                    let local = socket.local_addr()?;
                    classic_flow(SignalingSocket::Udp(socket), local, Transport::Udp)?
                }
            },
        };
        contact.auth = Some(identity.clone());
        let stop = CancellationToken::new();
        let failure = Arc::new(OnceLock::new());
        let startup = stop.clone().drop_guard();
        let (incoming_tx, incoming_rx) = mpsc::unbounded_channel();
        let (outgoing_tx, outgoing_rx) = mpsc::channel(64);
        let connection = SipConnection::from(
            ChannelConnection::create_connection_bounded(
                incoming_rx,
                outgoing_tx,
                flow.clone(),
                Some(stop.child_token()),
            )
            .await?,
        );
        let mut transport = TransportLayer::new(stop.clone());
        // Route all requests through the configured peer, including requests
        // using another domain or a Route/Contact supplied by the other party.
        if let SignalingSocket::Udp(socket) = &socket {
            // A native UDP connection enables the stack's transaction timers.
            socket.install(&mut transport, &stop).await?;
        } else {
            transport.outbound = Some(flow.clone());
            transport.add_connection(connection.clone());
        }
        let endpoint = EndpointBuilder::new()
            .with_user_agent("sip-voice-rs")
            .with_cancel_token(stop.clone())
            .with_transport_layer(transport)
            .build();
        let mut transactions = endpoint.incoming_transactions()?;
        let dialogs = Arc::new(DialogLayer::new(endpoint.inner.clone()));
        let call_slot = Arc::new(Semaphore::new(1));
        let (pending_tx, pending) = mpsc::channel(1);

        tokio::spawn(async move { endpoint.serve().await });
        let flow_stop = stop.clone();
        let flow_failure = Arc::clone(&failure);
        tokio::spawn(async move {
            let _close_flow = flow_stop.clone().drop_guard();
            let result = match socket {
                SignalingSocket::Wss(socket) => {
                    serve_wss(
                        *socket,
                        &flow_stop,
                        connection,
                        flow,
                        incoming_tx,
                        outgoing_rx,
                    )
                    .await
                }
                SignalingSocket::Udp(socket) => socket.serve(&flow_stop).await,
                SignalingSocket::Stream(socket) => {
                    socket
                        .serve(&flow_stop, connection, incoming_tx, outgoing_rx)
                        .await
                }
            };
            if let Err(error) = result {
                fail_signaling(&flow_stop, &flow_failure, error.to_string());
            }
        });
        let dispatch_stop = stop.clone();
        let dispatch_dialogs = Arc::clone(&dialogs);
        let dispatch_slot = Arc::clone(&call_slot);
        let dispatch_failure = Arc::clone(&failure);
        tokio::spawn(async move {
            loop {
                let mut tx = tokio::select! {
                    () = dispatch_stop.cancelled() => return,
                    tx = transactions.recv() => match tx {
                        Some(tx) => tx,
                        None => {
                            fail_signaling(&dispatch_stop, &dispatch_failure, "incoming SIP transaction stream closed".into());
                            return;
                        }
                    },
                };
                if let Some(mut dialog) = dispatch_dialogs.match_dialog(&tx) {
                    match tx.original.method {
                        Method::Bye | Method::Ack | Method::Cancel => {
                            let _ = dialog.handle(&mut tx).await;
                        }
                        Method::Invite | Method::Update => {
                            let _ = tx.reply(StatusCode::NotAcceptableHere).await;
                        }
                        Method::Options => {
                            let _ = tx.reply(StatusCode::OK).await;
                        }
                        _ => {
                            let _ = tx.reply(StatusCode::MethodNotAllowed).await;
                        }
                    }
                } else if tx.original.method == Method::Invite && receive_calls {
                    match Arc::clone(&dispatch_slot).try_acquire_owned() {
                        Ok(permit) => {
                            if let Err(error) = pending_tx.try_send(IncomingCall {
                                transaction: tx,
                                permit,
                            }) {
                                let mut call = error.into_inner();
                                let _ = call.transaction.reply(StatusCode::BusyHere).await;
                            }
                        }
                        Err(_) => {
                            let _ = tx.reply(StatusCode::BusyHere).await;
                        }
                    }
                } else {
                    let status = match tx.original.method {
                        Method::Ack => continue,
                        Method::Invite => StatusCode::TemporarilyUnavailable,
                        Method::Bye | Method::Cancel => StatusCode::CallTransactionDoesNotExist,
                        Method::Options => StatusCode::OK,
                        _ => StatusCode::MethodNotAllowed,
                    };
                    let _ = tx.reply(status).await;
                }
            }
        });

        let account = if let Some((registrar, credential)) = account {
            let mut registration =
                Registration::new(dialogs.endpoint.clone(), Some(credential.clone()));
            registration.contact = Some(contact.clone().into());
            registration.extra_headers.extend([
                typed::From {
                    uri: address.clone(),
                    display_name: None,
                    params: vec![],
                }
                .with_tag(make_tag())
                .into(),
                typed::To {
                    uri: address.clone(),
                    display_name: None,
                    params: vec![],
                }
                .into(),
            ]);
            tokio::select! {
                biased;
                () = stop.cancelled() => return Err(signaling_error(&failure)),
                result = register(&mut registration, &registrar, REGISTER_EXPIRY) => result?,
            }
            let registration = Arc::new(Mutex::new(registration));
            let refresh_stop = stop.child_token();
            tokio::spawn(refresh_registration(
                Arc::clone(&registration),
                registrar.clone(),
                stop.clone(),
                refresh_stop.clone(),
                Arc::clone(&failure),
            ));
            Some(RegisteredAccount {
                registrar,
                credential,
                registration,
                refresh_stop,
            })
        } else {
            None
        };
        startup.disarm();
        Ok(Self {
            dialogs,
            address,
            contact,
            account,
            pending,
            call_slot,
            stop,
            failure,
            profile,
        })
    }

    pub async fn dial(&self, destination: &str, media: Media) -> Result<Call> {
        self.dial_with_ringback(destination, media, || {}).await
    }

    /// Reports the first SIP 180 Ringing or 183 Session Progress response.
    /// Dropping the future cancels the INVITE or hangs up an accepted call.
    pub async fn dial_with_ringback(
        &self,
        destination: &str,
        media: Media,
        ringback: impl FnOnce(),
    ) -> Result<Call> {
        ensure!(
            self.profile.accepts(&media),
            "media must match the SIP profile"
        );
        let permit = Arc::clone(&self.call_slot)
            .try_acquire_owned()
            .context("a call is already active")?;
        let callee = parse_uri(destination, "destination")?;
        if let MediaProfile::Rtp(_, transport) = self.profile {
            transport.validate_uri(&callee)?;
        }
        let sdp = media.offer().await?;
        let (credential, route_set) = match &self.account {
            Some(account) => (
                Some(account.credential.clone()),
                account.registration.lock().await.preloaded_route_set(),
            ),
            None => (None, Vec::new()),
        };
        let (sender, mut states) = self.dialogs.new_dialog_state_channel();
        let (dialog, task) = self.dialogs.do_invite_async(
            InviteOption {
                caller: self.address.clone(),
                callee,
                contact: self.contact.clone(),
                credential,
                content_type: Some(SDP_CONTENT_TYPE.into()),
                offer: Some(sdp.into_bytes()),
                route_set,
                ..Default::default()
            },
            sender,
        )?;
        let mut outgoing = OutgoingDialog {
            dialog,
            dialogs: Arc::clone(&self.dialogs),
            task: Some(task),
            permit: Some(permit),
        };
        let result = {
            let task = outgoing.task.as_mut().context("missing SIP INVITE task")?;
            let mut deadline = std::pin::pin!(sleep(Duration::from_secs(75)));
            let mut ringback = Some(ringback);
            loop {
                tokio::select! {
                    biased;
                    () = self.stop.cancelled() => return Err(signaling_error(&self.failure)),
                    () = &mut deadline => bail!("INVITE timed out"),
                    state = states.recv(), if ringback.is_some() => {
                        match state {
                            Some(DialogState::Early(_, response)) if matches!(
                                response.status_code, StatusCode::Ringing | StatusCode::SessionProgress
                            ) => {
                                if let Some(report) = ringback.take() {
                                    report();
                                }
                            }
                            None => ringback = None,
                            _ => {}
                        }
                    }
                    result = &mut *task => break result,
                }
            }
        };
        outgoing.task.take();
        let (_, response) = result.context("SIP INVITE task ended unexpectedly")??;
        let response = response.context("INVITE ended without a final response")?;
        ensure!(
            (200..300).contains(&u16::from(response.status_code.clone())),
            "INVITE failed with {}",
            response.status_code
        );
        let permit = outgoing.permit.take().context("missing SIP call slot")?;
        let mut call = self.call(media, outgoing.dialog.clone(), states, permit);
        let prepare = async {
            let sdp = sdp_text(&response.headers, response.body())?;
            call.media.apply_answer(sdp).await
        };
        if let Err(error) = prepare.await {
            let _ = call.hangup().await;
            return Err(error);
        }
        call.wait_ready().await?;
        Ok(call)
    }

    pub async fn answer_next(&mut self, media: Media) -> Result<Call> {
        self.next_offer().await?.answer(media).await
    }

    /// Respond with 180 Ringing and return an offer for a caller to answer or reject.
    pub async fn next_offer(&mut self) -> Result<OfferedCall> {
        ensure!(
            self.account.is_some(),
            "guest mode only supports outbound calls"
        );
        loop {
            let IncomingCall {
                mut transaction,
                permit,
            } = tokio::select! {
                biased;
                () = self.stop.cancelled() => return Err(signaling_error(&self.failure)),
                call = self.pending.recv() => call.ok_or_else(|| signaling_error(&self.failure))?,
            };
            let offer = match sdp_text(&transaction.original.headers, transaction.original.body()) {
                Ok(sdp) => sdp.to_owned(),
                Err(_) => {
                    let _ = transaction.reply(StatusCode::NotAcceptableHere).await;
                    continue;
                }
            };
            let caller = transaction
                .original
                .from_header()
                .and_then(|header| header.typed())
                .ok()
                .and_then(|from| from.uri.auth.map(|auth| auth.user))
                .unwrap_or_default();
            let (sender, states) = self.dialogs.new_dialog_state_channel();
            let dialog = match self.dialogs.get_or_create_server_invite(
                &transaction,
                sender,
                None,
                Some(self.contact.clone()),
            ) {
                Ok(dialog) => dialog,
                Err(_) => {
                    let _ = transaction
                        .reply(StatusCode::CallTransactionDoesNotExist)
                        .await;
                    continue;
                }
            };
            let mut driver = dialog.clone();
            let stop = self.stop.clone();
            let guard = DialogGuard::new(&self.dialogs, dialog.id());
            tokio::spawn(async move {
                tokio::select! {
                    () = stop.cancelled() => {}
                    _ = driver.handle(&mut transaction) => {}
                }
            });
            let offered = OfferedCall {
                caller,
                offer,
                pending: Some(IncomingDialog {
                    dialog,
                    states,
                    stop: self.stop.clone(),
                    guard,
                    permit,
                }),
                profile: self.profile,
            };
            if let Some(pending) = &offered.pending {
                pending.dialog.ringing(None, None)?;
            }
            return Ok(offered);
        }
    }

    fn call(
        &self,
        media: Media,
        dialog: InviteDialog,
        states: DialogStateReceiver,
        permit: OwnedSemaphorePermit,
    ) -> Call {
        let guard = DialogGuard::new(&self.dialogs, dialog.id());
        Call {
            media,
            dialog,
            states,
            stop: self.stop.clone(),
            guard: Some(guard),
            _permit: permit,
        }
    }

    pub async fn close(self) -> Result<()> {
        if self.account.is_none() || self.stop.is_cancelled() {
            return Ok(());
        }
        self.unregister().await
    }

    /// Unlike best-effort shutdown, report a lost connection as an unconfirmed removal.
    pub async fn unregister(self) -> Result<()> {
        let account = self.account.as_ref().context("no registered SIP account")?;
        account.refresh_stop.cancel();
        let mut registration = account.registration.lock().await;
        ensure!(
            !self.stop.is_cancelled(),
            "SIP connection lost before deregistration"
        );
        register(&mut registration, &account.registrar, 0)
            .await
            .context("SIP registration succeeded but deregistration was not confirmed")
    }
}

impl Drop for SipClient {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl Drop for OutgoingDialog {
    fn drop(&mut self) {
        if self.permit.is_some() && self.task.is_none() && self.dialog.state().is_terminated() {
            self.dialogs.remove_dialog(&self.dialog.id());
            return;
        }
        let (Some(permit), Ok(runtime)) =
            (self.permit.take(), tokio::runtime::Handle::try_current())
        else {
            return;
        };
        let dialog = self.dialog.clone();
        let dialogs = Arc::clone(&self.dialogs);
        let task = self.task.take();
        runtime.spawn(async move {
            let _permit = permit;
            if let Some(mut task) = task {
                let _ = timeout(Duration::from_secs(5), dialog.cancel()).await;
                if timeout(SIP_TIMEOUT, &mut task).await.is_err() {
                    task.abort();
                    let _ = task.await;
                }
            }
            // A successful response may race cancellation. Drive its ACK to
            // completion before hanging up instead of abandoning the dialog.
            if matches!(dialog.state(), DialogState::Confirmed(..)) {
                let _ = timeout(Duration::from_secs(5), dialog.hangup()).await;
            }
            dialogs.remove_dialog(&dialog.id());
        });
    }
}

impl OfferedCall {
    pub(crate) async fn create_media(
        &self,
        ice_servers: &[IceServerConfig],
        codecs: &[AudioCodec],
    ) -> Result<Media> {
        create_media(self.profile, ice_servers, codecs).await
    }

    pub fn caller(&self) -> &str {
        &self.caller
    }

    pub async fn ended(&mut self) {
        let Some(pending) = &mut self.pending else {
            return;
        };
        wait_dialog_end(&pending.dialog, &mut pending.states, &pending.stop).await;
    }

    pub(crate) fn end_reason(&self) -> String {
        self.pending
            .as_ref()
            .map(|pending| dialog_end_reason(&pending.dialog, &pending.stop))
            .unwrap_or_else(|| "SIP offer closed".into())
    }

    pub fn reject(self) -> Result<()> {
        self.reject_with(StatusCode::Decline)
    }

    fn reject_with(&self, status: StatusCode) -> Result<()> {
        if let Some(pending) = &self.pending {
            pending.dialog.reject(Some(status), None)?;
        }
        Ok(())
    }

    pub async fn answer(mut self, media: Media) -> Result<Call> {
        ensure!(
            self.profile.accepts(&media),
            "media must match the SIP profile"
        );
        let answer = match media.answer(&self.offer).await {
            Ok(answer) => answer,
            Err(error) => {
                let _ = self.reject_with(StatusCode::NotAcceptableHere);
                return Err(error);
            }
        };
        let pending = self.pending.as_ref().context("missing SIP offer")?;
        ensure!(
            !pending.dialog.state().is_terminated(),
            "caller ended the call before it could be answered"
        );
        pending.dialog.accept(
            Some(vec![Header::ContentType(SDP_CONTENT_TYPE.into())]),
            Some(answer.into_bytes()),
        )?;
        let pending = self.pending.take().context("missing SIP offer")?;
        let mut call = Call {
            media,
            dialog: pending.dialog,
            states: pending.states,
            stop: pending.stop,
            guard: Some(pending.guard),
            _permit: pending.permit,
        };
        timeout(SIP_TIMEOUT, call.wait_ack())
            .await
            .context("SIP ACK timed out")??;
        call.wait_ready().await?;
        Ok(call)
    }
}

impl Drop for OfferedCall {
    fn drop(&mut self) {
        let _ = self.reject_with(StatusCode::TemporarilyUnavailable);
    }
}

impl Call {
    pub fn has_ended(&self) -> bool {
        self.stop.is_cancelled() || self.dialog.state().is_terminated()
    }

    pub async fn ended(&mut self) {
        wait_dialog_end(&self.dialog, &mut self.states, &self.stop).await;
        self.media.close();
    }

    async fn next_state(&mut self) -> Option<DialogState> {
        tokio::select! {
            state = self.states.recv() => state,
            () = self.stop.cancelled() => None,
        }
    }

    async fn wait_ack(&mut self) -> Result<()> {
        while let Some(state) = self.next_state().await {
            match state {
                DialogState::Confirmed(..) => return Ok(()),
                DialogState::Terminated(..) => break,
                _ => {}
            }
        }
        bail!("the call ended before SIP ACK");
    }

    async fn wait_ready(&mut self) -> Result<()> {
        let started = Instant::now();
        let result = tokio::select! {
            () = wait_dialog_end(&self.dialog, &mut self.states, &self.stop) => {
                let reason = dialog_end_reason(&self.dialog, &self.stop);
                let elapsed = started.elapsed();
                let media = self.media.connection_diagnostics().await;
                Err(anyhow::anyhow!(
                    "the SIP call ended before audio connected after {elapsed:.2?} ({reason}; {media})"
                ))
            }
            result = self.media.wait_connected() => result,
        };
        if result.is_err() {
            let _ = self.hangup().await;
        }
        result
    }

    pub async fn hangup(&mut self) -> Result<()> {
        self.media.close();
        if !self.has_ended() {
            timeout(Duration::from_secs(5), self.dialog.hangup())
                .await
                .context("SIP hangup timed out")??;
        }
        self.guard.take();
        Ok(())
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        if self.has_ended()
            || !matches!(
                self.dialog.state(),
                DialogState::WaitAck(..) | DialogState::Confirmed(..)
            )
        {
            return;
        }
        if let (Some(guard), Ok(runtime)) =
            (self.guard.take(), tokio::runtime::Handle::try_current())
        {
            let dialog = self.dialog.clone();
            runtime.spawn(async move {
                let _guard = guard;
                let _ = timeout(Duration::from_secs(5), dialog.hangup()).await;
            });
        }
    }
}

async fn wait_dialog_end(
    dialog: &InviteDialog,
    states: &mut DialogStateReceiver,
    stop: &CancellationToken,
) {
    while !dialog.state().is_terminated() {
        tokio::select! {
            () = stop.cancelled() => return,
            state = states.recv() => {
                if state.is_none() {
                    return;
                }
            }
        }
    }
}

fn dialog_end_reason(dialog: &InviteDialog, stop: &CancellationToken) -> String {
    match dialog.state() {
        DialogState::Terminated(_, reason) => format!("SIP {reason:?}"),
        _ if stop.is_cancelled() => "SIP connection closed".into(),
        _ => "SIP dialog notifications closed".into(),
    }
}

async fn create_media(
    profile: MediaProfile,
    ice_servers: &[IceServerConfig],
    codecs: &[AudioCodec],
) -> Result<Media> {
    match profile {
        MediaProfile::WebRtc => Media::with_codecs(ice_servers, codecs).await,
        MediaProfile::Srtp(ip) => Media::classic(ip, codecs).await,
        MediaProfile::Rtp(ip, _) => Media::plain_rtp(ip, codecs).await,
    }
}

fn parse_uri(value: &str, field: &str) -> Result<Uri> {
    ensure!(
        !value.chars().any(char::is_whitespace),
        "{field} contains whitespace"
    );
    let uri: Uri = value
        .parse()
        .with_context(|| format!("invalid {field} SIP URI"))?;
    ensure!(
        matches!(uri.scheme, Some(Scheme::Sip | Scheme::Sips)),
        "{field} needs a sip: or sips: URI"
    );
    ensure!(
        uri.headers.is_empty()
            && !uri
                .auth
                .as_ref()
                .is_some_and(|auth| auth.password.is_some()),
        "{field} cannot contain a password or URI headers"
    );
    Ok(uri)
}

fn sdp_text<'a>(headers: &rsipstack::sip::Headers, body: &'a [u8]) -> Result<&'a str> {
    ensure!(
        headers.iter().any(|header| {
            matches!(header, Header::ContentType(_))
                && header
                    .value()
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .eq_ignore_ascii_case(SDP_CONTENT_TYPE)
        }),
        "SIP message must contain an application/sdp offer or answer"
    );
    std::str::from_utf8(body).context("SIP SDP is not UTF-8")
}

fn fail_signaling(stop: &CancellationToken, failure: &OnceLock<String>, reason: String) {
    if !stop.is_cancelled() {
        let _ = failure.set(reason);
        stop.cancel();
    }
}

fn signaling_error(failure: &OnceLock<String>) -> anyhow::Error {
    anyhow::anyhow!(failure.get().cloned().unwrap_or_else(|| "incoming SIP channel closed".into()))
        .context(SipUnavailable)
}

fn retryable_status(code: u16) -> bool {
    matches!(code, 408 | 429 | 500..=599)
}

async fn register(registration: &mut Registration, registrar: &Uri, expires: u32) -> Result<()> {
    let response = timeout(
        SIP_TIMEOUT,
        registration.register(registrar.clone(), Some(expires)),
    )
    .await
    .context("SIP REGISTER timed out")
    .context(SipUnavailable)?
    .map_err(registration_error)?;
    if response.status_code == StatusCode::OK {
        if expires == 0 && let Some(ours) = &registration.contact {
            // Other devices may legitimately remain registered on the same number.
            let contacts = response.typed_contact_headers()
                .map_err(|_| anyhow::anyhow!("invalid Contact in SIP deregistration response"))?;
            ensure!(
                !contacts.iter().any(|c| c.uri == ours.uri && c.expires().is_some_and(|s| s > 0)),
                "registrar still lists this contact with a positive lifetime"
            );
        }
        return Ok(());
    }
    let status = u16::from(response.status_code);
    let error = anyhow::anyhow!("SIP REGISTER rejected with status {status}");
    if retryable_status(status) {
        Err(error.context(SipUnavailable))
    } else {
        Err(error)
    }
}

fn registration_error(error: rsipstack::Error) -> anyhow::Error {
    use rsipstack::Error;

    match error {
        Error::DialogError(reason, _, _) if reason == "registration transaction is already terminated" => {
            anyhow::anyhow!("SIP REGISTER ended before a final response").context(SipUnavailable)
        }
        Error::DialogError(_, _, status) => {
            let status = u16::from(status);
            let error = anyhow::anyhow!("SIP REGISTER failed with status {status}");
            if retryable_status(status) {
                error.context(SipUnavailable)
            } else {
                error
            }
        }
        Error::TransportLayerError(..) | Error::IoError(_) | Error::EndpointError(_)
        | Error::DnsResolutionError(_) | Error::TransactionError(..) => {
            anyhow::anyhow!("SIP REGISTER transport or transaction failed").context(SipUnavailable)
        }
        _ => anyhow::anyhow!("SIP REGISTER could not process the response"),
    }
}

async fn refresh_registration(
    registration: Arc<Mutex<Registration>>,
    registrar: Uri,
    connection: CancellationToken,
    stop: CancellationToken,
    failure: Arc<OnceLock<String>>,
) {
    loop {
        let expires = registration.lock().await.expires();
        let delay = Duration::from_millis(u64::from(expires.max(1)) * 750);
        tokio::select! {
            () = stop.cancelled() => return,
            () = sleep(delay) => {}
        }
        let mut registration = registration.lock().await;
        tokio::select! {
            () = stop.cancelled() => return,
            result = register(&mut registration, &registrar, REGISTER_EXPIRY) => {
                if let Err(error) = result {
                    fail_signaling(&connection, &failure, format!("SIP registration refresh failed: {error:#}"));
                    return;
                }
            }
        }
    }
}

async fn connect_wss(config: &SipConfig) -> Result<SipSocket> {
    let url = config.wss()?;
    let mut request = url.as_str().into_client_request()?;
    request
        .headers_mut()
        .insert(SEC_WEBSOCKET_PROTOCOL, "sip".parse()?);
    if let Some(origin) = &config.origin {
        request
            .headers_mut()
            .insert(ORIGIN, origin.parse().context("invalid SIP Origin")?);
    }
    let ws_config = WebSocketConfig::default()
        .max_message_size(Some(128 * 1024))
        .max_frame_size(Some(128 * 1024));
    let connector = tls_connector(config)?;
    let (socket, response) = timeout(
        SIP_TIMEOUT,
        connect_async_tls_with_config(request, Some(ws_config), true, Some(connector)),
    )
    .await
    .context("WSS handshake timed out")
    .context(SipUnavailable)?
    .map_err(wss_handshake_error)?;
    ensure!(
        response
            .headers()
            .get(SEC_WEBSOCKET_PROTOCOL)
            .is_some_and(|value| value == "sip"),
        "the WSS server did not negotiate the SIP subprotocol"
    );
    Ok(socket)
}

fn wss_handshake_error(error: WebSocketError) -> anyhow::Error {
    let retry = match &error {
        WebSocketError::Http(response) => retryable_status(response.status().as_u16()),
        WebSocketError::Io(error) => retryable_io(error),
        WebSocketError::ConnectionClosed
        | WebSocketError::Protocol(ProtocolError::HandshakeIncomplete | ProtocolError::ResetWithoutClosingHandshake) => true,
        _ => false,
    };
    let error = anyhow::anyhow!("WSS handshake failed: {}", wss_error_kind(error));
    if retry {
        error.context(SipUnavailable)
    } else {
        error
    }
}

fn retryable_io(error: &io::Error) -> bool {
    // Rustls reports certificate verification and invalid TLS data as InvalidData.
    !matches!(error.kind(), io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput
        | io::ErrorKind::PermissionDenied | io::ErrorKind::Unsupported)
}

fn wss_error_kind(error: WebSocketError) -> String {
    match error {
        WebSocketError::ConnectionClosed | WebSocketError::AlreadyClosed => "connection closed".into(),
        WebSocketError::Io(error) => format!("I/O error ({:?})", error.kind()),
        WebSocketError::Protocol(ProtocolError::ResetWithoutClosingHandshake) => "connection reset without a close frame".into(),
        WebSocketError::Protocol(ProtocolError::HandshakeIncomplete) => "peer ended the WebSocket handshake".into(),
        WebSocketError::Protocol(_) => "WebSocket protocol error".into(),
        WebSocketError::Http(response) => format!("HTTP status {}", response.status().as_u16()),
        WebSocketError::Tls(_) => "TLS negotiation failed".into(),
        _ => "invalid WebSocket request, response or frame".into(),
    }
}

fn tls_connector(config: &SipConfig) -> Result<Connector> {
    let mut extra_roots = Vec::new();
    if let Some(path) = &config.ca_pem {
        let mut file = BufReader::new(
            std::fs::File::open(path)
                .with_context(|| format!("cannot open CA PEM {}", path.display()))?,
        );
        extra_roots = rustls_pemfile::certs(&mut file).collect::<std::io::Result<_>>()?;
        ensure!(!extra_roots.is_empty(), "CA PEM contains no certificate");
    }
    if config.system_tls {
        let mut builder = native_tls::TlsConnector::builder();
        builder.min_protocol_version(Some(native_tls::Protocol::Tlsv12));
        for cert in extra_roots {
            builder.add_root_certificate(native_tls::Certificate::from_der(cert.as_ref())?);
        }
        return Ok(Connector::NativeTls(builder.build()?));
    }
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    for cert in extra_roots {
        roots.add(cert)?;
    }
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(roots)
    .with_no_client_auth();
    Ok(Connector::Rustls(Arc::new(tls)))
}

async fn serve_wss(
    mut socket: SipSocket,
    stop: &CancellationToken,
    connection: SipConnection,
    flow: SipAddr,
    incoming: mpsc::UnboundedSender<TransportEvent>,
    mut outgoing: mpsc::Receiver<TransportEvent>,
) -> Result<()> {
    let interval = Duration::from_secs(25);
    let mut keepalive = interval_at(Instant::now() + interval, interval);
    keepalive.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut ping_sequence = 0u64;
    let mut outstanding_ping = None;
    let result = loop {
        let pong_deadline = outstanding_ping.map(|(_, deadline)| deadline);
        let write = tokio::select! {
            () = stop.cancelled() => break Ok(()),
            () = async {
                match pong_deadline {
                    Some(deadline) => sleep_until(deadline).await,
                    None => pending().await,
                }
            } => break Err(anyhow::anyhow!("SIP WebSocket keepalive timed out")),
            _ = keepalive.tick(), if outstanding_ping.is_none() => {
                ping_sequence = ping_sequence.wrapping_add(1);
                let payload = ping_sequence.to_be_bytes();
                outstanding_ping = Some((payload, Instant::now() + SIP_TIMEOUT));
                Message::Ping(bytes::Bytes::copy_from_slice(&payload))
            },
            event = outgoing.recv() => match event {
                Some(TransportEvent::Incoming(sip, ..)) => match String::from_utf8(sip.to_bytes()) {
                    Ok(text) => Message::Text(text.into()),
                    Err(error) => Message::Binary(error.into_bytes().into()),
                },
                Some(_) => continue,
                None => break Err(anyhow::anyhow!("outgoing SIP transaction stream closed")),
            },
            message = socket.next() => {
                let message = message.transpose().map_err(|error| {
                    anyhow::anyhow!("SIP WebSocket read failed: {}", wss_error_kind(error))
                })?;
                let payload = match message {
                    Some(Message::Text(text)) => text.into(),
                    Some(Message::Binary(bytes)) => bytes,
                    Some(Message::Ping(_)) => {
                        outstanding_ping = None;
                        timeout(SIP_TIMEOUT, socket.flush()).await
                            .context("SIP WebSocket sending Pong timed out")?
                            .map_err(|error| anyhow::anyhow!("SIP WebSocket sending Pong failed: {}", wss_error_kind(error)))?;
                        continue;
                    }
                    Some(Message::Pong(payload)) => {
                        if outstanding_ping.is_some_and(|(sequence, _)| payload.as_ref() == sequence) {
                            outstanding_ping = None;
                        }
                        continue;
                    }
                    Some(Message::Close(Some(frame))) => break Err(anyhow::anyhow!(
                        "SIP WebSocket received a close frame (status {})", u16::from(frame.code)
                    )),
                    Some(Message::Close(None)) => break Err(anyhow::anyhow!("SIP WebSocket received a close frame")),
                    None => break Err(anyhow::anyhow!("SIP WebSocket peer ended the stream")),
                    Some(_) => continue,
                };
                outstanding_ping = None;
                if payload.as_ref() != b"\r\n\r\n" {
                    if let Ok(sip) = SipMessage::try_from(payload.as_ref()) {
                        incoming.send(TransportEvent::Incoming(sip, connection.clone(), flow.clone()))
                            .map_err(|_| anyhow::anyhow!("SIP transaction receiver closed"))?;
                    }
                    continue;
                }
                Message::Text("\r\n".into())
            }
        };
        timeout(SIP_TIMEOUT, socket.send(write)).await
            .context("SIP WebSocket write timed out")?
            .map_err(|error| anyhow::anyhow!("SIP WebSocket write failed: {}", wss_error_kind(error)))?;
    };
    let _ = timeout(Duration::from_secs(1), socket.close(None)).await;
    result
}
