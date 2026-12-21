use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use rsipstack::platform::net::UdpSocket as PlatformUdpSocket;
use rsipstack::sip::Transport;
use rsipstack::transport::connection::KEEPALIVE_REQUEST;
use rsipstack::transport::udp::UdpConnection;
use rsipstack::transport::{SipAddr, TransportLayer};
use tokio::net::{UdpSocket as DatagramSocket, lookup_host};
use tokio::time::{Instant, MissedTickBehavior, interval_at, timeout};
use tokio_util::sync::CancellationToken;

use super::{SIP_TIMEOUT, SipUnavailable};

/// One connected UDP socket for the entire account. The kernel filters other
/// sources and chooses the local address used in Via, Contact and SDP.
#[derive(Clone)]
pub(super) struct UdpSocket {
    socket: Arc<DatagramSocket>,
    failed: CancellationToken,
}

impl UdpSocket {
    pub(super) async fn connect(host: &str, port: u16) -> Result<Self> {
        ensure!(port != 0, "invalid SIP/UDP port");
        let socket = timeout(SIP_TIMEOUT, async {
            let mut last_error = None;
            for peer in lookup_host((host, port)).await? {
                if peer.ip().is_unspecified() || peer.ip().is_multicast() {
                    continue;
                }
                let bind = if peer.is_ipv4() {
                    "0.0.0.0:0"
                } else {
                    "[::]:0"
                };
                let result = async {
                    let socket = DatagramSocket::bind(bind).await?;
                    socket.connect(peer).await?;
                    Ok(socket)
                }
                .await;
                match result {
                    Ok(socket) => return Ok(socket),
                    Err(error) => last_error = Some(error),
                }
            }
            Err(last_error.unwrap_or_else(|| {
                io::Error::new(io::ErrorKind::AddrNotAvailable, "no usable SIP/UDP address")
            }))
        })
        .await
        .context("SIP/UDP lookup or connection timed out")
        .context(SipUnavailable)?
        .context("cannot open SIP/UDP socket")
        .context(SipUnavailable)?;
        Ok(Self {
            socket: Arc::new(socket),
            failed: CancellationToken::new(),
        })
    }

    pub(super) fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    pub(super) async fn install(
        &self,
        transport: &mut TransportLayer,
        stop: &CancellationToken,
    ) -> Result<()> {
        // rsipstack treats ChannelConnection as reliable, which would disable
        // SIP retransmission timers. Let its UDP listener handle SIP parsing,
        // Via/rport, keepalive replies and transaction dispatch.
        let udp =
            UdpConnection::from_socket(Arc::new(self.clone()), None, Some(stop.child_token()))
                .await?;
        transport.outbound = Some(SipAddr::new(
            Transport::Udp,
            self.socket.peer_addr()?.into(),
        ));
        transport.add_transport(udp.into());
        Ok(())
    }

    pub(super) async fn serve(self, stop: &CancellationToken) -> Result<()> {
        let period = Duration::from_secs(25);
        let mut keepalive = interval_at(Instant::now() + period, period);
        keepalive.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = stop.cancelled() => return Ok(()),
                () = self.failed.cancelled() => bail!("SIP/UDP socket failed"),
                _ = keepalive.tick() => {
                    timeout(SIP_TIMEOUT, self.socket.send(KEEPALIVE_REQUEST))
                        .await.context("SIP/UDP keepalive timed out")?
                        .context("SIP/UDP keepalive failed")?;
                }
            }
        }
    }
}

#[async_trait::async_trait]
impl PlatformUdpSocket for UdpSocket {
    async fn recv_from(&self, buf: &mut [u8]) -> rsipstack::Result<(usize, SocketAddr)> {
        // Read a complete datagram, even on platforms that error on truncation.
        // Never feed an oversized packet's truncated prefix to the SIP parser.
        let mut packet = vec![0; u16::MAX as usize];
        loop {
            let len = self
                .socket
                .recv(&mut packet)
                .await
                .inspect_err(|_| self.failed.cancel())?;
            if len <= buf.len() {
                buf[..len].copy_from_slice(&packet[..len]);
                return Ok((len, self.socket.peer_addr()?));
            }
        }
    }

    async fn send_to(&self, buf: &[u8], _destination: SocketAddr) -> rsipstack::Result<usize> {
        // A connected UDP socket can still accept send_to(other) on some
        // platforms. Never let a peer-supplied Via or Contact redirect packets.
        Ok(self
            .socket
            .send(buf)
            .await
            .inspect_err(|_| self.failed.cancel())?)
    }

    fn local_addr(&self) -> rsipstack::Result<SocketAddr> {
        Ok(self.socket.local_addr()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsipstack::sip::Uri;
    use rsipstack::transport::SipConnection;
    use rsipstack::transport::transport_layer::DomainResolver;

    struct NoDns;

    #[async_trait::async_trait]
    impl DomainResolver for NoDns {
        async fn resolve(&self, _: &SipAddr) -> rsipstack::Result<SipAddr> {
            panic!("UDP lookup must stay on the configured proxy")
        }
    }

    #[tokio::test]
    async fn udp_uses_the_configured_peer_and_unreliable_transactions() -> Result<()> {
        let proxy = DatagramSocket::bind("127.0.0.1:0").await?;
        let other = DatagramSocket::bind("127.0.0.1:0").await?;
        let socket = UdpSocket::connect("127.0.0.1", proxy.local_addr()?.port()).await?;
        let stop = CancellationToken::new();
        let mut transport = TransportLayer::new_with_domain_resolver(stop.clone(), Box::new(NoDns));
        socket.install(&mut transport, &stop).await?;
        let registrar = SipAddr::try_from(&Uri::try_from("sip:registrar.invalid")?)?;
        let (connection, destination) = transport.lookup(&registrar, None).await?;
        assert_eq!(destination.get_socketaddr()?, proxy.local_addr()?);
        assert_eq!(
            connection.get_addr().get_socketaddr()?,
            socket.local_addr()?
        );
        assert!(!connection.is_reliable());
        let SipConnection::Udp(udp) = connection else {
            bail!("expected a UDP connection")
        };
        let alternate = SipAddr::from(other.local_addr()?);
        udp.send_raw(b"outbound", &alternate).await?;
        let mut buffer = [0; 8];
        let (size, source) =
            timeout(Duration::from_secs(2), proxy.recv_from(&mut buffer)).await??;
        assert_eq!(&buffer[..size], b"outbound");
        assert_eq!(source, socket.local_addr()?);

        other.send_to(b"foreign", source).await?;
        proxy.send_to(b"oversized", source).await?;
        proxy.send_to(b"inbound", source).await?;
        let (size, sender) = timeout(Duration::from_secs(2), udp.recv_raw(&mut buffer)).await??;
        assert_eq!(&buffer[..size], b"inbound");
        assert_eq!(sender, destination);
        stop.cancel();
        timeout(Duration::from_secs(2), socket.serve(&stop)).await??;
        Ok(())
    }
}
