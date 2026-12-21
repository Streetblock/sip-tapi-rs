use anyhow::{Context, Result, ensure};
use hickory_resolver::TokioResolver;
use hickory_resolver::proto::rr::{RData, rdata::SRV};
use rand::seq::SliceRandom;
use rsipstack::sip::{Param, Scheme, Transport, Uri};
use tokio::time::timeout;

use super::{SIP_TIMEOUT, SipUnavailable};

/// A fixed outbound proxy or a domain advertising the chosen SIP service via DNS.
#[derive(Clone, Copy, Debug)]
pub enum SipTarget<'a> {
    Direct { host: &'a str, port: u16 },
    Srv { domain: &'a str },
}

/// Explicit unencrypted signaling. Neither option is a fallback for TLS or WSS.
#[derive(Clone, Copy, Debug)]
pub enum PlainTransport {
    Tcp,
    Udp,
}

impl PlainTransport {
    pub(super) fn service(self) -> &'static str {
        match self {
            Self::Tcp => "_sip._tcp",
            Self::Udp => "_sip._udp",
        }
    }

    pub(super) fn validate_uri(self, uri: &Uri) -> Result<()> {
        let conflicting = uri
            .params
            .iter()
            .any(|param| matches!(param, Param::Transport(t) if *t != self.transport()));
        ensure!(
            uri.scheme == Some(Scheme::Sip) && !conflicting,
            "SIP URI conflicts with the selected unencrypted transport"
        );
        Ok(())
    }

    pub(super) fn transport(self) -> Transport {
        match self {
            Self::Tcp => Transport::Tcp,
            Self::Udp => Transport::Udp,
        }
    }
}

impl SipTarget<'_> {
    pub(super) async fn servers(self, service: &str) -> Result<Vec<(String, u16)>> {
        match self {
            Self::Direct { host, port } => {
                ensure!(!host.is_empty() && port != 0, "invalid SIP proxy or port");
                Ok(vec![(host.to_owned(), port)])
            }
            Self::Srv { domain } => {
                let domain = domain.strip_suffix('.').unwrap_or(domain);
                let servers = timeout(SIP_TIMEOUT, discover(domain, service))
                    .await
                    .context("SIP server lookup timed out")
                    .context(SipUnavailable)?
                    .with_context(|| format!("SIP SRV lookup failed for {service}"))
                    .context(SipUnavailable)?;
                Ok(servers
                    .into_iter()
                    .map(|s| (s.target.to_ascii(), s.port))
                    .collect())
            }
        }
    }
}

async fn discover(domain: &str, service: &str) -> Result<Vec<SRV>> {
    rustls::pki_types::DnsName::try_from(domain).context("invalid SIP service domain")?;
    let resolver = TokioResolver::builder_tokio()?.build()?;
    let lookup = resolver.srv_lookup(format!("{service}.{domain}.")).await?;
    let servers = lookup
        .answers()
        .iter()
        .filter_map(|record| match &record.data {
            RData::SRV(srv) => Some(srv.clone()),
            _ => None,
        })
        .collect();
    order_servers(servers)
}

fn order_servers(mut servers: Vec<SRV>) -> Result<Vec<SRV>> {
    ensure!(!servers.is_empty(), "no SIP SRV records");
    ensure!(
        servers.iter().all(|s| !s.target.is_root() && s.port != 0),
        "DNS reports SIP service unavailable"
    );
    // RFC 2782: shuffle ties, put zero weights first, then draw without replacement.
    servers.shuffle(&mut rand::rng());
    servers.sort_by_key(|s| (s.priority, s.weight != 0));
    let mut ordered = Vec::with_capacity(servers.len());
    while let Some(first) = servers.first() {
        let end = servers.partition_point(|s| s.priority == first.priority);
        let sum: u64 = servers[..end].iter().map(|s| u64::from(s.weight)).sum();
        let draw = rand::random_range(0..=sum);
        let mut running = 0;
        let index = servers[..end]
            .iter()
            .position(|s| {
                running += u64::from(s.weight);
                running >= draw
            })
            .expect("draw is bounded by the total weight");
        ordered.push(servers.remove(index));
    }
    Ok(ordered)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn srv_uses_priority_before_weight_and_preserves_every_port() -> Result<()> {
        let host = "proxy.example.invalid.".parse::<hickory_resolver::proto::rr::Name>()?;
        let servers = order_servers(vec![
            SRV::new(30, 50, 5063, host.clone()),
            SRV::new(10, 0, 5061, host.clone()),
            SRV::new(10, 1, 5062, host),
        ])?;
        assert_eq!(servers[2].port, 5063);
        let mut first: Vec<_> = servers[..2].iter().map(|s| s.port).collect();
        first.sort_unstable();
        assert_eq!(first, [5061, 5062]);
        assert!(order_servers(vec![]).is_err());
        assert!(order_servers(vec![SRV::new(0, 0, 5061, ".".parse()?)]).is_err());
        Ok(())
    }

    #[test]
    fn plain_sip_rejects_secure_or_conflicting_uris() -> Result<()> {
        for transport in [PlainTransport::Tcp, PlainTransport::Udp] {
            transport.validate_uri(&"sip:example.invalid".parse()?)?;
            for uri in ["sips:example.invalid", "sip:example.invalid;transport=tls"] {
                assert!(transport.validate_uri(&uri.parse()?).is_err());
            }
        }
        let tcp = "sip:example.invalid;transport=tcp".parse()?;
        PlainTransport::Tcp.validate_uri(&tcp)?;
        assert!(PlainTransport::Udp.validate_uri(&tcp).is_err());
        Ok(())
    }

    #[test]
    fn plain_services_never_select_tls_or_each_other() {
        assert_eq!(PlainTransport::Tcp.service(), "_sip._tcp");
        assert_eq!(PlainTransport::Udp.service(), "_sip._udp");
    }
}
