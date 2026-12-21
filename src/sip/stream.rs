use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use bytes::{Bytes, BytesMut};
use futures_util::StreamExt;
use rsipstack::sip::Transport;
use rsipstack::transport::connection::{KEEPALIVE_REQUEST, KEEPALIVE_RESPONSE};
use rsipstack::transport::stream::{SipCodec, SipCodecType};
use rsipstack::transport::{SipAddr, SipConnection, TransportEvent};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::{Instant, MissedTickBehavior, interval_at, timeout};
use tokio_tungstenite::{Connector, MaybeTlsStream};
use tokio_util::codec::{Decoder, FramedRead};
use tokio_util::sync::CancellationToken;

use super::{SIP_TIMEOUT, SipConfig, SipTarget, SipUnavailable, retryable_io, tls_connector};

impl SipTarget<'_> {
    /// Validate DNS, TCP and the certificate without sending any SIP data.
    pub async fn check(self, config: &SipConfig) -> Result<()> {
        let mut socket = self.connect_tls(config).await?;
        let _ = timeout(Duration::from_secs(1), socket.0.shutdown()).await;
        Ok(())
    }

    pub(super) async fn connect_tls(self, config: &SipConfig) -> Result<StreamSocket> {
        let connector = tls_connector(config)?;
        // RFC 5922: the original domain identifies the peer, even with SRV.
        let name = match self {
            Self::Direct { host, .. } => host,
            Self::Srv { domain } => domain.strip_suffix('.').unwrap_or(domain),
        };
        let mut last_error = None;
        for (host, port) in self.servers("_sips._tcp").await? {
            match StreamSocket::connect(&connector, &host, port, name).await {
                Ok(socket) => return Ok(socket),
                Err(error) => last_error = Some(error),
            }
        }
        Err(last_error.context("no usable SIP TLS server")?)
            .context("could not connect to any SIP TLS server")
    }
}

pub(super) struct StreamSocket(MaybeTlsStream<TcpStream>);

impl StreamSocket {
    pub(super) async fn plain(host: &str, port: u16) -> Result<Self> {
        let tcp = timeout(SIP_TIMEOUT, TcpStream::connect((host, port)))
            .await
            .context("SIP/TCP connection timed out")
            .context(SipUnavailable)?
            .map_err(|error| connection_error(error, "SIP/TCP connection failed"))?;
        tcp.set_nodelay(true)
            .context("cannot configure SIP/TCP socket")?;
        Ok(Self(MaybeTlsStream::Plain(tcp)))
    }

    async fn connect(
        connector: &Connector,
        host: &str,
        port: u16,
        server_name: &str,
    ) -> Result<Self> {
        let name = rustls::pki_types::ServerName::try_from(server_name.to_owned())
            .context("invalid SIP TLS server name")?;
        let socket = timeout(SIP_TIMEOUT, async {
            let tcp = TcpStream::connect((host, port))
                .await
                .map_err(|error| connection_error(error, "SIP/TLS TCP connection failed"))?;
            tcp.set_nodelay(true)
                .context("cannot configure SIP/TLS socket")?;
            let socket = match connector {
                Connector::Rustls(connector) => MaybeTlsStream::Rustls(
                    tokio_rustls::TlsConnector::from(connector.clone())
                        .connect(name, tcp)
                        .await
                        .map_err(|error| connection_error(error, "SIP/TLS handshake failed"))?,
                ),
                Connector::NativeTls(connector) => MaybeTlsStream::NativeTls(
                    tokio_native_tls::TlsConnector::from(connector.clone())
                        .connect(server_name, tcp)
                        .await
                        .context("SIP/TLS handshake failed")?,
                ),
                _ => bail!("SIP/TLS requires an encrypted connector"),
            };
            Ok(socket)
        })
        .await
        .context("SIP/TLS connection timed out")
        .context(SipUnavailable)??;
        Ok(Self(socket))
    }

    pub(super) fn local_addr(&self) -> io::Result<SocketAddr> {
        self.0.get_ref().local_addr()
    }

    pub(super) async fn serve(
        self,
        stop: &CancellationToken,
        connection: SipConnection,
        incoming: mpsc::UnboundedSender<TransportEvent>,
        mut outgoing: mpsc::Receiver<TransportEvent>,
    ) -> Result<()> {
        let transport = match &self.0 {
            MaybeTlsStream::Plain(_) => Transport::Tcp,
            _ => Transport::Tls,
        };
        let peer = self
            .0
            .get_ref()
            .peer_addr()
            .context("SIP stream socket unavailable")?;
        let source = SipAddr {
            r#type: Some(transport),
            addr: peer.into(),
        };
        let (reader, mut writer) = tokio::io::split(self.0);
        let mut reader = FramedRead::new(reader, StreamCodec::default());
        let period = Duration::from_secs(25);
        let mut keepalive = interval_at(Instant::now() + period, period);
        keepalive.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let result = loop {
            let bytes = tokio::select! {
                () = stop.cancelled() => break Ok(()),
                _ = keepalive.tick() => Bytes::from_static(KEEPALIVE_REQUEST),
                event = outgoing.recv() => match event {
                    Some(TransportEvent::Incoming(sip, ..)) => Bytes::from(sip.to_bytes()),
                    Some(_) => continue,
                    None => break Err(anyhow::anyhow!("outgoing SIP transaction stream closed")),
                },
                packet = reader.next() => match packet.transpose().map_err(|_| anyhow::anyhow!("SIP stream read or framing failed"))? {
                    Some(SipCodecType::Message(sip)) => {
                        let sip = SipConnection::update_msg_received(sip, peer, transport)
                            .map_err(|_| anyhow::anyhow!("invalid incoming SIP stream message"))?;
                        incoming.send(TransportEvent::Incoming(sip, connection.clone(), source.clone()))
                            .map_err(|_| anyhow::anyhow!("SIP transaction receiver closed"))?;
                        continue;
                    }
                    Some(SipCodecType::KeepaliveRequest) => Bytes::from_static(KEEPALIVE_RESPONSE),
                    Some(SipCodecType::KeepaliveResponse) => continue,
                    None => break Err(anyhow::anyhow!("SIP stream peer ended the stream")),
                },
            };
            tokio::select! {
                () = stop.cancelled() => break Ok(()),
                result = timeout(SIP_TIMEOUT, async {
                    writer.write_all(&bytes).await?;
                    writer.flush().await
                }) => result.context("SIP stream write timed out")?.context("SIP stream write failed")?,
            };
        };
        let _ = timeout(Duration::from_secs(1), writer.shutdown()).await;
        result
    }
}

fn connection_error(error: io::Error, detail: &'static str) -> anyhow::Error {
    let retry = retryable_io(&error);
    let error = anyhow::Error::new(error).context(detail);
    if retry {
        error.context(SipUnavailable)
    } else {
        error
    }
}

#[derive(Default)]
struct StreamCodec(SipCodec);

impl Decoder for StreamCodec {
    type Item = SipCodecType;
    type Error = rsipstack::Error;

    fn decode(&mut self, src: &mut BytesMut) -> rsipstack::Result<Option<Self::Item>> {
        // A CRLF at a read boundary may be the first half of a keepalive ping.
        if src.len() < KEEPALIVE_REQUEST.len() && KEEPALIVE_REQUEST.starts_with(src) {
            return Ok(None);
        }
        self.0.decode(src)
    }

    fn decode_eof(&mut self, src: &mut BytesMut) -> rsipstack::Result<Option<Self::Item>> {
        self.0.decode_eof(src)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_keepalives_and_pipelined_sip_with_a_split_binary_body() -> Result<()> {
        let mut codec = StreamCodec::default();
        let mut stream = BytesMut::from(&b"\r\n"[..]);
        assert!(codec.decode(&mut stream)?.is_none());
        stream.extend_from_slice(b"\r\nSIP/2.0 200 OK\r\nl: 3\r\n\r\n\0");
        assert!(matches!(
            codec.decode(&mut stream)?,
            Some(SipCodecType::KeepaliveRequest)
        ));
        assert!(codec.decode(&mut stream)?.is_none());
        stream.extend_from_slice(b"\xff\0SIP/2.0 200 OK\r\nContent-Length: 0\r\n\r\n");
        let Some(SipCodecType::Message(rsipstack::sip::SipMessage::Response(first))) =
            codec.decode(&mut stream)?
        else {
            bail!("missing first SIP response");
        };
        assert_eq!(first.body, [0, 0xff, 0]);
        assert!(matches!(
            codec.decode(&mut stream)?,
            Some(SipCodecType::Message(_))
        ));
        assert!(stream.is_empty());
        Ok(())
    }
}
