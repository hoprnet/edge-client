//! Opt-in egress pinning for an embedder that routes the host's other traffic elsewhere, e.g. into a VPN tunnel.

use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use hickory_resolver::Resolver;
use hickory_resolver::config::{NameServerConfig, ResolverConfig};
use hickory_resolver::net::runtime::iocompat::AsyncIoTokioAsStd;
use hickory_resolver::net::runtime::{
    RuntimeProvider, TokioHandle, TokioRuntimeProvider, TokioTime,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use hopr_transport_p2p::socket2;
use multiaddr::{Multiaddr, Protocol};

use crate::errors::{EdgliError, Result};

/// Bounds a DNS-over-TCP connect; hickory's own default for its Tokio provider.
const DNS_TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Where the node's internet-facing sockets leave the host; unset, the routing table and system resolver decide.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetworkEgress {
    /// Interface every internet-facing socket is bound to, e.g. `en0`. Loopback sockets stay unbound.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub interface: String,
    /// Nameservers for `/dns`, `/dns4` and `/dns6` peer addresses; at least one.
    pub nameservers: Vec<IpAddr>,
}

/// An interface index, looked up once from its name.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct InterfaceIndex(std::num::NonZeroU32);

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl InterfaceIndex {
    pub(crate) fn of(name: &str) -> Result<Self> {
        let index =
            nix::net::if_::if_nametoindex(name).map_err(|errno| EdgliError::InvalidSetting {
                setting: "egress interface",
                source: Box::new(errno),
            })?;
        std::num::NonZeroU32::new(index)
            .map(Self)
            .ok_or_else(|| EdgliError::ConfigError(format!("interface {name} has no index")))
    }

    /// Binds `socket` to this interface for traffic to or from `addr`.
    pub(crate) fn bind(self, socket: &socket2::Socket, addr: SocketAddr) -> io::Result<()> {
        // Loopback never leaves the host, and binding it to another interface breaks it.
        if addr.ip().is_loopback() {
            return Ok(());
        }
        match addr {
            SocketAddr::V4(_) => socket.bind_device_by_index_v4(Some(self.0)),
            SocketAddr::V6(_) => socket.bind_device_by_index_v6(Some(self.0)),
        }
    }

    pub(crate) fn socket_hook(self) -> hopr_transport_p2p::SocketConfigHook {
        Arc::new(move |socket, addr| self.bind(socket, addr))
    }
}

/// Tokio's DNS runtime, with every DNS socket bound like the node's other sockets.
#[derive(Clone)]
struct EgressRuntimeProvider {
    tokio: TokioRuntimeProvider,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    interface: InterfaceIndex,
}

impl RuntimeProvider for EgressRuntimeProvider {
    type Handle = TokioHandle;
    type Timer = TokioTime;
    type Udp = tokio::net::UdpSocket;
    type Tcp = AsyncIoTokioAsStd<tokio::net::TcpStream>;

    fn create_handle(&self) -> Self::Handle {
        self.tokio.create_handle()
    }

    fn connect_tcp(
        &self,
        server_addr: SocketAddr,
        bind_addr: Option<SocketAddr>,
        timeout: Option<Duration>,
    ) -> Pin<Box<dyn Send + Future<Output = io::Result<Self::Tcp>>>> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let interface = self.interface;
        Box::pin(async move {
            let socket = match server_addr {
                SocketAddr::V4(_) => tokio::net::TcpSocket::new_v4(),
                SocketAddr::V6(_) => tokio::net::TcpSocket::new_v6(),
            }?;
            // Before connect: the route is picked when the connection opens.
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            interface.bind(&socket2::SockRef::from(&socket), server_addr)?;
            if let Some(bind_addr) = bind_addr {
                socket.bind(bind_addr)?;
            }
            socket.set_nodelay(true)?;
            let wait_for = timeout.unwrap_or(DNS_TCP_CONNECT_TIMEOUT);
            let Ok(connected) = tokio::time::timeout(wait_for, socket.connect(server_addr)).await
            else {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "DNS TCP connect timed out",
                ));
            };
            Ok(AsyncIoTokioAsStd(connected?))
        })
    }

    fn bind_udp(
        &self,
        local_addr: SocketAddr,
        server_addr: SocketAddr,
    ) -> Pin<Box<dyn Send + Future<Output = io::Result<Self::Udp>>>> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let interface = self.interface;
        Box::pin(async move {
            let socket = tokio::net::UdpSocket::bind(local_addr).await?;
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            interface.bind(&socket2::SockRef::from(&socket), server_addr)?;
            Ok(socket)
        })
    }
}

/// [`NetworkEgress`] with its interface looked up once and a resolver whose nameservers can be swapped live.
#[derive(Clone)]
pub(crate) struct BoundNetworkEgress {
    provider: EgressRuntimeProvider,
    resolver: Arc<RwLock<Resolver<EgressRuntimeProvider>>>,
}

impl BoundNetworkEgress {
    pub(crate) fn new(egress: &NetworkEgress) -> Result<Self> {
        let provider = EgressRuntimeProvider {
            tokio: TokioRuntimeProvider::default(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            interface: InterfaceIndex::of(&egress.interface)?,
        };
        let resolver = build_resolver(provider.clone(), nameserver_configs(&egress.nameservers)?)?;
        Ok(Self {
            provider,
            resolver: Arc::new(RwLock::new(resolver)),
        })
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn socket_hook(&self) -> hopr_transport_p2p::SocketConfigHook {
        self.provider.interface.socket_hook()
    }

    /// Lookups already in flight finish on the old nameservers.
    pub(crate) fn set_nameservers(&self, nameservers: &[IpAddr]) -> Result<()> {
        let resolver = build_resolver(self.provider.clone(), nameserver_configs(nameservers)?)?;
        *self
            .resolver
            .write()
            .unwrap_or_else(PoisonError::into_inner) = resolver;
        Ok(())
    }

    /// Replaces every `/dns*` address with the addresses its name resolves to.
    pub(crate) async fn resolve_peer_addresses(&self, addrs: Vec<Multiaddr>) -> Vec<Multiaddr> {
        let resolver = self
            .resolver
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut resolved = Vec::with_capacity(addrs.len());
        for addr in addrs {
            resolved.extend(resolve_peer_address(&resolver, addr).await);
        }
        resolved
    }
}

fn nameserver_configs(nameservers: &[IpAddr]) -> Result<Vec<NameServerConfig>> {
    if nameservers.is_empty() {
        return Err(EdgliError::ConfigError(
            "egress needs at least one nameserver".into(),
        ));
    }
    Ok(nameservers
        .iter()
        .map(|ip| NameServerConfig::udp_and_tcp(*ip))
        .collect())
}

fn build_resolver<P: RuntimeProvider>(
    provider: P,
    nameservers: Vec<NameServerConfig>,
) -> Result<Resolver<P>> {
    Resolver::builder_with_config(ResolverConfig::from_name_servers(nameservers), provider)
        .build()
        .map_err(|error| EdgliError::InvalidSetting {
            setting: "egress nameservers",
            source: Box::new(error),
        })
}

/// Rewrites a leading `/dns`, `/dns4` or `/dns6` to each matching IP; other addresses pass through.
async fn resolve_peer_address<P: RuntimeProvider>(
    resolver: &Resolver<P>,
    addr: Multiaddr,
) -> Vec<Multiaddr> {
    let mut components = addr.iter();
    let (name, keep_v4, keep_v6) = match components.next() {
        Some(Protocol::Dns(name)) => (name, true, true),
        Some(Protocol::Dns4(name)) => (name, true, false),
        Some(Protocol::Dns6(name)) => (name, false, true),
        // TXT-based and recursive: left out rather than handed to the system resolver.
        Some(Protocol::Dnsaddr(_)) => {
            tracing::warn!(%addr, "dropping a /dnsaddr peer address, which egress cannot resolve");
            return Vec::new();
        }
        _ => return vec![addr],
    };
    let rest: Vec<Protocol> = components.collect();

    let ips = match resolver.lookup_ip(name.as_ref()).await {
        Ok(lookup) => lookup,
        Err(error) => {
            tracing::warn!(%addr, %error, "dropping a peer address that did not resolve");
            return Vec::new();
        }
    };
    ips.iter()
        .filter(|ip| (ip.is_ipv4() && keep_v4) || (ip.is_ipv6() && keep_v6))
        .map(|ip| {
            let mut resolved = Multiaddr::from(ip);
            for protocol in &rest {
                resolved.push(protocol.clone());
            }
            resolved
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use hickory_resolver::config::{ConnectionConfig, ProtocolConfig};
    use hickory_resolver::proto::op::Message;
    use hickory_resolver::proto::rr::{RData, Record, RecordType, rdata::A};
    use std::net::Ipv4Addr;

    #[cfg(target_os = "linux")]
    const LOOPBACK_INTERFACE: &str = "lo";
    #[cfg(target_os = "macos")]
    const LOOPBACK_INTERFACE: &str = "lo0";

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn udp_socket(domain: socket2::Domain) -> socket2::Socket {
        socket2::Socket::new(domain, socket2::Type::DGRAM, None).unwrap()
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn an_unknown_interface_is_refused() {
        assert!(InterfaceIndex::of("no-such-interface0").is_err());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn loopback_addresses_stay_unbound() {
        let interface = InterfaceIndex::of(LOOPBACK_INTERFACE).unwrap();
        let hook = interface.socket_hook();

        let v4 = udp_socket(socket2::Domain::IPV4);
        hook(&v4, "127.0.0.1:9".parse().unwrap()).unwrap();
        assert_eq!(v4.device_index_v4().unwrap(), None);

        let v6 = udp_socket(socket2::Domain::IPV6);
        hook(&v6, "[::1]:9".parse().unwrap()).unwrap();
        assert_eq!(v6.device_index_v6().unwrap(), None);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn each_family_gets_its_own_binding() {
        let interface = InterfaceIndex::of(LOOPBACK_INTERFACE).unwrap();
        let hook = interface.socket_hook();

        let v4 = udp_socket(socket2::Domain::IPV4);
        hook(&v4, "0.0.0.0:9091".parse().unwrap()).unwrap();
        assert_eq!(v4.device_index_v4().unwrap(), Some(interface.0));

        let v6 = udp_socket(socket2::Domain::IPV6);
        hook(&v6, "[2001:db8::1]:9091".parse().unwrap()).unwrap();
        assert_eq!(v6.device_index_v6().unwrap(), Some(interface.0));
    }

    #[test]
    fn egress_needs_a_nameserver() {
        assert!(nameserver_configs(&[]).is_err());
    }

    /// Answers every A query with `answer` and every other query with no records.
    async fn serve_dns(answer: Ipv4Addr) -> SocketAddr {
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buf = [0u8; 512];
            loop {
                let (len, from) = socket.recv_from(&mut buf).await.unwrap();
                let mut response = Message::from_vec(&buf[..len]).unwrap().into_response();
                let query = response.queries[0].clone();
                if query.query_type() == RecordType::A {
                    response.add_answer(Record::from_rdata(
                        query.name().clone(),
                        60,
                        RData::A(A(answer)),
                    ));
                }
                socket
                    .send_to(&response.to_vec().unwrap(), from)
                    .await
                    .unwrap();
            }
        });
        addr
    }

    async fn local_resolver(answer: Ipv4Addr) -> Resolver<EgressRuntimeProvider> {
        let server = serve_dns(answer).await;
        let mut udp = ConnectionConfig::new(ProtocolConfig::Udp);
        udp.port = server.port();
        let nameserver = NameServerConfig::new(server.ip(), true, vec![udp]);
        let provider = EgressRuntimeProvider {
            tokio: TokioRuntimeProvider::default(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            interface: InterfaceIndex::of(LOOPBACK_INTERFACE).unwrap(),
        };
        build_resolver(provider, vec![nameserver]).unwrap()
    }

    fn ma(s: &str) -> Multiaddr {
        s.parse().unwrap()
    }

    #[tokio::test]
    async fn dns_names_become_ip_addresses() {
        let resolver = local_resolver(Ipv4Addr::new(192, 0, 2, 7)).await;

        for name in ["dns", "dns4"] {
            let resolved = resolve_peer_address(
                &resolver,
                ma(&format!("/{name}/peer.example/udp/9091/quic-v1")),
            )
            .await;
            assert_eq!(
                resolved,
                vec![ma("/ip4/192.0.2.7/udp/9091/quic-v1")],
                "/{name}"
            );
        }
    }

    #[tokio::test]
    async fn dns6_keeps_only_ipv6_answers() {
        let resolver = local_resolver(Ipv4Addr::new(192, 0, 2, 7)).await;

        let resolved = resolve_peer_address(&resolver, ma("/dns6/peer.example/tcp/9091")).await;
        assert!(resolved.is_empty(), "{resolved:?}");
    }

    #[tokio::test]
    async fn ip_addresses_pass_through_and_dnsaddr_is_dropped() {
        let resolver = local_resolver(Ipv4Addr::new(192, 0, 2, 7)).await;

        let ip = ma("/ip4/203.0.113.5/udp/9091/quic-v1");
        assert_eq!(resolve_peer_address(&resolver, ip.clone()).await, vec![ip]);
        assert!(
            resolve_peer_address(&resolver, ma("/dnsaddr/peer.example"))
                .await
                .is_empty()
        );
    }
}
