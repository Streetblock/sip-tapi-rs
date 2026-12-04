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

use super::{SIP_TIMEOUT, tls_connector};
use crate::config::SipConfig;

pub(super) struct TlsSocket(MaybeTlsStream<TcpStream>);

impl TlsSocket {
    pub(super) async fn connect(config: &SipConfig, host: &str, port: u16) -> Result<Self> {
        let connector = tls_connector(config)?;
        let socket = timeout(SIP_TIMEOUT, async {
            let tcp = TcpStream::connect((host, port)).await?;
            tcp.set_nodelay(true)?;
            let socket = match connector {
                Connector::Rustls(connector) => {
                    let name = rustls::pki_types::ServerName::try_from(host.to_owned())
                        .context("invalid SIP TLS server name")?;
                    MaybeTlsStream::Rustls(
                        tokio_rustls::TlsConnector::from(connector)
                            .connect(name, tcp)
                            .await?,
                    )
                }
                Connector::NativeTls(connector) => MaybeTlsStream::NativeTls(
                    tokio_native_tls::TlsConnector::from(connector)
                        .connect(host, tcp)
                        .await?,
                ),
                _ => bail!("SIP/TLS requires an encrypted connector"),
            };
            Ok(socket)
        })
        .await
        .context("SIP/TLS connection timed out")?
        .context("SIP/TLS connection failed")?;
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
        let peer = self.0.get_ref().peer_addr()?;
        let source = SipAddr {
            r#type: Some(Transport::Tls),
            addr: peer.into(),
        };
        let (reader, mut writer) = tokio::io::split(self.0);
        let mut reader = FramedRead::new(reader, TlsStreamCodec::default());
        let period = Duration::from_secs(25);
        let mut keepalive = interval_at(Instant::now() + period, period);
        keepalive.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            let bytes = tokio::select! {
                () = stop.cancelled() => break,
                _ = keepalive.tick() => Bytes::from_static(KEEPALIVE_REQUEST),
                event = outgoing.recv() => match event {
                    Some(TransportEvent::Incoming(sip, ..)) => Bytes::from(sip.to_bytes()),
                    Some(_) => continue,
                    None => break,
                },
                packet = reader.next() => match packet.transpose()? {
                    Some(SipCodecType::Message(sip)) => {
                        let sip = SipConnection::update_msg_received(sip, peer, Transport::Tls)?;
                        incoming.send(TransportEvent::Incoming(sip, connection.clone(), source.clone()))
                            .map_err(|_| anyhow::anyhow!("SIP transaction receiver closed"))?;
                        continue;
                    }
                    Some(SipCodecType::KeepaliveRequest) => Bytes::from_static(KEEPALIVE_RESPONSE),
                    Some(SipCodecType::KeepaliveResponse) => continue,
                    None => break,
                },
            };
            tokio::select! {
                () = stop.cancelled() => break,
                result = timeout(SIP_TIMEOUT, async {
                    writer.write_all(&bytes).await?;
                    writer.flush().await
                }) => result.context("SIP/TLS write timed out")??,
            };
        }
        let _ = timeout(Duration::from_secs(1), writer.shutdown()).await;
        Ok(())
    }
}

#[derive(Default)]
struct TlsStreamCodec(SipCodec);

impl Decoder for TlsStreamCodec {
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
        let mut codec = TlsStreamCodec::default();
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
