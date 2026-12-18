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

mod hold;
mod tls;
mod transfer;

pub(crate) const MAX_CALLS: usize = 2;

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
    Tls { host: &'a str, port: u16 },
}

enum SignalingSocket {
    Wss(Box<SipSocket>),
    Tls(tls::TlsSocket),
}

pub struct SipClient {
    dialogs: Arc<DialogLayer>,
    address: Uri,
    contact: Uri,
    account: Option<RegisteredAccount>,
    pending: Mutex<mpsc::Receiver<IncomingCall>>,
    call_slot: Arc<Semaphore>,
    stop: CancellationToken,
    failure: Arc<OnceLock<String>>,
    classic_ip: Option<IpAddr>,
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
        ensure!(!password.is_empty(), "SIP_PASSWORD is empty");
        let client = SipClient::open(
            config,
            Some(password),
            false,
            SignalingTarget::Tls { host, port },
        )
        .await?;
        Ok(Self(client))
    }

    pub async fn close(self) -> Result<()> {
        self.0.close().await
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
    classic_ip: Option<IpAddr>,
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
    hold: hold::Hold,
    transfers: transfer::Transfers,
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
        ensure!(
            cfg!(feature = "classic-sip"),
            "enable the classic-sip Cargo feature"
        );
        ensure!(!password.is_empty(), "SIP_PASSWORD is empty");
        Self::open(
            config,
            Some(password),
            receive_calls,
            SignalingTarget::Tls { host, port },
        )
        .await
    }

    /// Create a media session matching this client's signaling profile.
    pub async fn create_media(
        &self,
        ice_servers: &[IceServerConfig],
        codecs: &[AudioCodec],
    ) -> Result<Media> {
        create_media(self.classic_ip, ice_servers, codecs).await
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
        let (socket, flow, mut contact, classic_ip) = match target {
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
                (SignalingSocket::Wss(Box::new(socket)), flow, contact, None)
            }
            SignalingTarget::Tls { host, port } => {
                let socket = tls::TlsSocket::connect(tls_connector(config)?, host, port).await?;
                let local_addr = socket.local_addr()?;
                let flow = SipAddr {
                    r#type: Some(Transport::Tls),
                    addr: local_addr.into(),
                };
                let mut contact = Uri::try_from(format!("sip:{local_addr}"))?;
                contact.params.push(Param::Transport(Transport::Tls));
                (
                    SignalingSocket::Tls(socket),
                    flow,
                    contact,
                    Some(local_addr.ip()),
                )
            }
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
        // All SIP requests stay on the authenticated flow, including
        // requests with a different domain or a Route/Contact received from the peer.
        transport.outbound = Some(flow.clone());
        transport.add_connection(connection.clone());
        let endpoint = EndpointBuilder::new()
            .with_user_agent("sip-voice-rs")
            .with_cancel_token(stop.clone())
            .with_transport_layer(transport)
            .build();
        let mut transactions = endpoint.incoming_transactions()?;
        let dialogs = Arc::new(DialogLayer::new(endpoint.inner.clone()));
        let capacity = if account.is_some() { MAX_CALLS } else { 1 };
        let call_slot = Arc::new(Semaphore::new(capacity));
        let (pending_tx, pending) = mpsc::channel(capacity);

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
                SignalingSocket::Tls(socket) => {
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
                        Method::Notify if dialog.state().is_confirmed() => {
                            // The dialog observer replies immediately, including to
                            // a NOTIFY racing the REFER response. Preserve CSeq order.
                            let _ = dialog.handle(&mut tx).await;
                        }
                        Method::Notify => {
                            let _ = tx.reply(StatusCode::CallTransactionDoesNotExist).await;
                        }
                        Method::Invite | Method::Update if dialog.state().is_confirmed() => {
                            // A re-INVITE waits for its own ACK. Keep dispatching
                            // other transactions, including BYE on either leg.
                            let stop = dispatch_stop.clone();
                            tokio::spawn(async move {
                                tokio::select! {
                                    () = stop.cancelled() => {}
                                    _ = dialog.handle(&mut tx) => {}
                                }
                            });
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
                    // A stale re-INVITE must never ring as a new call.
                    if !matches!(tx.original.to_header().and_then(|to| to.tag()), Ok(None)) {
                        let _ = tx.reply(StatusCode::CallTransactionDoesNotExist).await;
                        continue;
                    }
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
                        Method::Bye | Method::Cancel | Method::Notify => {
                            StatusCode::CallTransactionDoesNotExist
                        }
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
            pending: Mutex::new(pending),
            call_slot,
            stop,
            failure,
            classic_ip,
        })
    }

    /// Reserve the second slot for an adapter that can only expose one call.
    pub(crate) fn restrict_to_one_call(&self) -> Result<OwnedSemaphorePermit> {
        Arc::clone(&self.call_slot)
            .try_acquire_owned()
            .context("could not reserve the second call slot")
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
            media.is_classic() == self.classic_ip.is_some(),
            "media must match the SIP profile"
        );
        let permit = Arc::clone(&self.call_slot)
            .try_acquire_owned()
            .context("no free SIP call slot")?;
        let callee = parse_uri(destination, "destination")?;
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
                offer: Some(sdp.as_bytes().to_vec()),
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
        // OutgoingDialog still owns the slot and sends BYE if setup fails.
        let answer = sdp_text(&response.headers, response.body())?;
        media.apply_answer(answer).await?;
        let transfers = transfer::Transfers::default();
        let (hold, states) = hold::Hold::observe(
            &sdp,
            answer,
            true,
            media.remote_hold(),
            states,
            transfers.clone(),
        );
        let dialog = outgoing.dialog.clone();
        let guard = DialogGuard::new(&self.dialogs, dialog.id());
        let mut call = Call {
            media,
            hold,
            transfers,
            dialog,
            states,
            stop: self.stop.clone(),
            guard: Some(guard),
            _permit: outgoing.permit.take().context("missing SIP call slot")?,
        };
        call.wait_ready().await?;
        Ok(call)
    }

    pub async fn answer_next(&mut self, media: Media) -> Result<Call> {
        self.next_offer().await?.answer(media).await
    }

    /// Respond with 180 Ringing and return an offer for a caller to answer or reject.
    pub async fn next_offer(&self) -> Result<OfferedCall> {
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
                // recv is cancellation-safe. No await follows a valid offer
                // until ownership has passed to the returned OfferedCall.
                call = async { self.pending.lock().await.recv().await } => {
                    call.ok_or_else(|| signaling_error(&self.failure))?
                }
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
                classic_ip: self.classic_ip,
            };
            if let Some(pending) = &offered.pending {
                pending.dialog.ringing(None, None)?;
            }
            return Ok(offered);
        }
    }

    pub async fn close(self) -> Result<()> {
        let Some(account) = &self.account else {
            return Ok(());
        };
        account.refresh_stop.cancel();
        if self.stop.is_cancelled() {
            return Ok(());
        }
        let mut registration = account.registration.lock().await;
        register(&mut registration, &account.registrar, 0).await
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
        create_media(self.classic_ip, ice_servers, codecs).await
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
            media.is_classic() == self.classic_ip.is_some(),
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
            Some(answer.as_bytes().to_vec()),
        )?;
        let pending = self.pending.take().context("missing SIP offer")?;
        let transfers = transfer::Transfers::default();
        let (hold, states) = hold::Hold::observe(
            &answer,
            &self.offer,
            false,
            media.remote_hold(),
            pending.states,
            transfers.clone(),
        );
        let mut call = Call {
            media,
            hold,
            transfers,
            dialog: pending.dialog,
            states,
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
    /// Negotiate a direction-only hold or resume on the existing secure stream.
    pub async fn set_held(&mut self, held: bool) -> Result<()> {
        ensure!(!self.has_ended(), "the call has already ended");
        self.hold.set_held(&self.dialog, &self.media, held).await
    }

    /// Build a Refer-To URI identifying the remote side of this consultation.
    pub fn transfer_target(&self) -> Result<String> {
        ensure!(!self.has_ended(), "the consultation has ended");
        transfer::target(&self.dialog)
    }

    /// Request a blind transfer to a SIP URI, or an attended transfer using
    /// another call's transfer_target(). The caller owns teardown after success.
    pub async fn transfer(&mut self, destination: &str) -> Result<()> {
        ensure!(!self.has_ended(), "the call has already ended");
        tokio::select! {
            biased;
            result = self.transfers.send(&self.dialog, destination) => result,
            () = wait_dialog_end(&self.dialog, &mut self.states, &self.stop) => {
                bail!("call ended before transfer confirmation")
            }
        }
    }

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
    classic_ip: Option<IpAddr>,
    ice_servers: &[IceServerConfig],
    codecs: &[AudioCodec],
) -> Result<Media> {
    if let Some(ip) = classic_ip {
        Media::classic(ip, codecs).await
    } else {
        Media::with_codecs(ice_servers, codecs).await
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
    anyhow::anyhow!(
        failure
            .get()
            .cloned()
            .unwrap_or_else(|| "incoming SIP channel closed".into())
    )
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
        Error::DialogError(reason, _, _)
            if reason == "registration transaction is already terminated" =>
        {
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
        Error::TransportLayerError(..)
        | Error::IoError(_)
        | Error::EndpointError(_)
        | Error::DnsResolutionError(_)
        | Error::TransactionError(..) => {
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
        | WebSocketError::Protocol(
            ProtocolError::HandshakeIncomplete | ProtocolError::ResetWithoutClosingHandshake,
        ) => true,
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
    !matches!(
        error.kind(),
        io::ErrorKind::InvalidData
            | io::ErrorKind::InvalidInput
            | io::ErrorKind::PermissionDenied
            | io::ErrorKind::Unsupported
    )
}

fn wss_error_kind(error: WebSocketError) -> String {
    match error {
        WebSocketError::ConnectionClosed | WebSocketError::AlreadyClosed => {
            "connection closed".into()
        }
        WebSocketError::Io(error) => format!("I/O error ({:?})", error.kind()),
        WebSocketError::Protocol(ProtocolError::ResetWithoutClosingHandshake) => {
            "connection reset without a close frame".into()
        }
        WebSocketError::Protocol(ProtocolError::HandshakeIncomplete) => {
            "peer ended the WebSocket handshake".into()
        }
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
        timeout(SIP_TIMEOUT, socket.send(write))
            .await
            .context("SIP WebSocket write timed out")?
            .map_err(|error| {
                anyhow::anyhow!("SIP WebSocket write failed: {}", wss_error_kind(error))
            })?;
    };
    let _ = timeout(Duration::from_secs(1), socket.close(None)).await;
    result
}
