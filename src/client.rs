use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, PoisonError, RwLock};

use futures::StreamExt;
use futures::future::{AbortHandle, abortable};
use hopr_chain_connector::{
    BlockchainConnectorConfig, create_trustful_hopr_blokli_connector_in_memory,
};
use hopr_ct_full_network::{EgressConfig, EgressControl, FullNetworkDiscovery};
use hopr_lib::api::{
    chain::{ChainReadSafeOperations, ChainValues as _, SafeSelector},
    node::{HasChainApi, IncentiveChannelOperations},
    types::{
        crypto::prelude::{OffchainPublicKey, PeerId},
        internal::channels::ChannelStatus,
        primitive::prelude::{Address, HoprBalance},
    },
};
use hopr_lib::builder::{ChainKeypair, HoprBuilder, Keypair, OffchainKeypair};
use hopr_lib::exports::network::types::addr::is_public_address;
use hopr_lib::exports::transport::Dial;
use hopr_lib::{HoprKeys, config::HoprLibConfig};
use hopr_network_graph::{ChannelGraph, ChannelGraphConfig, SharedChannelGraph, StarvationParams};
use hopr_ticket_manager::{
    HoprTicketFactory, RedbStore, TicketManagerError, ticket_factory_from_chain,
};
use hopr_transport_p2p::{HoprLibp2pNetworkBuilder, HoprNetwork, PeerDiscovery};
use multiaddr::{Multiaddr, Protocol};
use strum::{AsRefStr, Display, EnumString};
use tracing::info;

#[cfg(feature = "blokli")]
use crate::endpoint::BlokliEndpoint;

use crate::egress::{BoundNetworkEgress, NetworkEgress};
use crate::errors::{EdgliError, Result};

/// The deposit address type this build's `HoprPixSpec` produces.
#[cfg(feature = "pix")]
type SpecDepositAddress =
    <hopr_lib::exports::transport::HoprPixSpec as hopr_lib::exports::transport::PixSpec>::DepositAddress;

#[cfg(feature = "pix-curvy")]
use hopr_lib::api::chain::DepositPool as _;
#[cfg(feature = "pix-curvy")]
use hopr_strategy::pix::pools::curvy::CurvyDepositPool;

/// The deposit pool this build selected, for the startup log line.
#[cfg(all(feature = "pix-test", not(feature = "pix-curvy")))]
const PIX_POOL: &str = "non-anonymous-secp256k1";
#[cfg(all(feature = "pix-curvy", not(feature = "pix-test")))]
const PIX_POOL: &str = "curvy";

/// How often the auto-approval strategy re-reads the Safe allowance besides reacting to its updates;
/// the same default hoprd uses for its strategies.
#[cfg(feature = "blokli")]
const AUTO_APPROVAL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// The chain connector this client talks to Blokli with.
pub type EdgeChainConnector = hopr_chain_connector::HoprBlockchainSafeInMemoryConnector<
    hopr_chain_connector::blokli_client::BlokliClient,
>;

/// The concrete HOPR edge node type used by this client.
pub type HoprEdgeClient =
    hopr_lib::Hopr<Arc<EdgeChainConnector>, SharedChannelGraph, HoprNetwork, ()>;

/// Represents the initialization states of the Edgli client.
/// Each state corresponds to a step in the `new()` function.
///
/// Both `as_ref()` and `to_string()` return the human-readable description
/// (strum's `AsRefStr` mirrors `Display`). The snake_case identifier given
/// by `#[strum(serialize = "...")]` is only used by `FromStr` for parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumString, AsRefStr, Display)]
pub enum EdgliInitState {
    /// Validating the host configuration and network address settings
    #[strum(
        serialize = "validating_config",
        to_string = "Validating host configuration..."
    )]
    ValidatingConfig,

    /// Logging node public identifiers (packet key and blockchain address)
    #[strum(
        serialize = "identifying_node",
        to_string = "Identifying node public keys..."
    )]
    IdentifyingNode,

    /// Creating and connecting to the blockchain via the chain connector
    #[strum(
        serialize = "connecting_blockchain",
        to_string = "Establishing blockchain connection to read the chain events..."
    )]
    ConnectingBlockchain,

    /// Building the HOPR edge node instance via the type-state builder
    #[strum(
        serialize = "creating_node",
        to_string = "Creating HOPR edge node instance..."
    )]
    CreatingNode,

    /// Starting the node and its network protocols
    #[strum(
        serialize = "starting_node",
        to_string = "Starting node and network protocols..."
    )]
    StartingNode,

    /// Initialization completed successfully
    #[strum(serialize = "ready", to_string = "Initialization complete.")]
    Ready,
}

/// Filters an announcement's multiaddresses down to those worth dialing.
///
/// Non-public peer addresses (private, loopback, link-local, unspecified) are
/// dropped unless `probe_local_addresses` is set, in which case local addresses
/// are dialed too.
fn probeable_addresses(addrs: Vec<Multiaddr>, probe_local_addresses: bool) -> Vec<Multiaddr> {
    if probe_local_addresses {
        addrs
    } else {
        addrs.into_iter().filter(is_public_address).collect()
    }
}

/// The IP addresses each announced peer's addresses resolved to, keyed by its packet key.
type PeerIps = Arc<RwLock<HashMap<OffchainPublicKey, Vec<IpAddr>>>>;

/// Replaces `peer_id`'s IPs with those `addrs` start with; an unresolved `/dns*` address adds none.
fn record_peer_ips(peer_ips: &PeerIps, peer_id: &PeerId, addrs: &[Multiaddr]) {
    let Ok(peer) = OffchainPublicKey::from_peerid(peer_id) else {
        tracing::warn!(%peer_id, "announced peer id carries no packet key");
        return;
    };
    let mut ips: Vec<IpAddr> = addrs
        .iter()
        .filter_map(|addr| match addr.iter().next() {
            Some(Protocol::Ip4(ip)) => Some(IpAddr::V4(ip)),
            Some(Protocol::Ip6(ip)) => Some(IpAddr::V6(ip)),
            _ => None,
        })
        .collect();
    ips.sort();
    ips.dedup();
    peer_ips
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(peer, ips);
}

/// Spawns an abortable task that drives a user-supplied closure over the running node.
///
/// Returns an [`AbortHandle`] that stops the closure task when aborted.
/// `Edgli` is kept alive for the entire duration of `f` so that background tasks
/// remain active until `f` completes or the returned [`AbortHandle`] is used to cancel it.
/// See [`Edgli::new`] for the arguments.
pub async fn run_hopr_edge_node_with<F, T>(
    cfg: HoprLibConfig,
    hopr_keys: HoprKeys,
    blokli_endpoint: BlokliEndpoint,
    options: EdgliOptions,
    f: F,
    visitor: impl Fn(EdgliInitState) + Send + 'static,
) -> Result<AbortHandle>
where
    F: Fn(Arc<HoprEdgeClient>) -> T + Send + 'static,
    T: std::future::Future<Output = ()> + Send + 'static,
{
    let edgli = Edgli::new(cfg, hopr_keys, blokli_endpoint, options, visitor).await?;
    let hopr = edgli.as_hopr();
    // Keep `edgli` alive inside the spawned task so the node and all its
    // background processes remain active until `f` completes (or the abort fires).
    let (proc, abort_handle) = abortable(async move {
        let _edgli = edgli;
        f(hopr).await;
    });
    let _jh = tokio::spawn(proc);
    Ok(abort_handle)
}

/// How often the outgoing ticket indices are saved to the ticket store.
///
/// Indices issued after the last save are issued again if the process exits without a final save.
const OUTGOING_TICKET_INDEX_SAVE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// Saves the node's outgoing ticket indices every [`OUTGOING_TICKET_INDEX_SAVE_INTERVAL`] and once more on drop,
/// so that a restarted node does not issue them again.
struct OutgoingTicketIndices {
    factory: Arc<HoprTicketFactory<RedbStore>>,
    periodic_save: AbortHandle,
}

impl OutgoingTicketIndices {
    fn start(factory: Arc<HoprTicketFactory<RedbStore>>) -> Self {
        // Weak, so that the task does not keep the ticket store open
        let weak_factory = Arc::downgrade(&factory);
        let (periodic_save, abort_handle) = abortable(async move {
            let mut interval = tokio::time::interval(OUTGOING_TICKET_INDEX_SAVE_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                let Some(factory) = weak_factory.upgrade() else {
                    break;
                };
                if let Err(error) = save_outgoing_ticket_indices(factory).await {
                    tracing::error!(%error, "failed to save outgoing ticket indices");
                }
            }
        });
        let _jh = tokio::spawn(periodic_save);
        Self {
            factory,
            periodic_save: abort_handle,
        }
    }

    async fn save(&self) -> Result<()> {
        save_outgoing_ticket_indices(self.factory.clone()).await
    }
}

impl Drop for OutgoingTicketIndices {
    fn drop(&mut self) {
        self.periodic_save.abort();
        if let Err(error) = self.factory.save_outgoing_indices() {
            tracing::error!(%error, "failed to save outgoing ticket indices on shutdown");
        }
    }
}

async fn save_outgoing_ticket_indices(factory: Arc<HoprTicketFactory<RedbStore>>) -> Result<()> {
    tokio::task::spawn_blocking(move || factory.save_outgoing_indices()).await??;
    Ok(())
}

/// The primary edge-client handle.
///
/// Wraps [`HoprEdgeClient`] and adds Blokli-specific functionality such as
/// the auto-funding/closure-finalizer reactor. Implements [`std::ops::Deref`]
/// to [`HoprEdgeClient`], so the full `hopr-lib` trait API is accessible
/// directly on `Edgli` instances.
#[derive(Clone)]
pub struct Edgli {
    hopr: Arc<HoprEdgeClient>,
    /// Keeps the outgoing ticket indices saved; shared, so the final save happens when the last clone is dropped.
    outgoing_ticket_indices: Arc<OutgoingTicketIndices>,
    /// The node's packet-layer public key, stored at construction for peer-ID access.
    packet_public_key: OffchainPublicKey,
    /// Runtime control over the node's probing and cover traffic, shared with the running prober.
    egress: EgressControl,
    /// The embedder's egress pinning, kept to swap its nameservers at runtime.
    network_egress: Option<BoundNetworkEgress>,
    /// Filled by the announcement stream the network dials from.
    peer_ips: PeerIps,
    /// The node's chain keypair, which the plain pool signs its sweep's gas top-up with.
    ///
    /// Held because the secp256k1 pool cannot get it any other way: `HoprEdgeClient` keeps a
    /// `NodeOnchainIdentity`, not the keypair, and exposes no accessor. Storing it is what keeps
    /// [`Edgli::run_reactor_from_cfg`] from having to take a private key as an argument.
    #[cfg(all(feature = "pix-test", not(feature = "pix-curvy")))]
    chain_key: ChainKeypair,
    /// The Blokli this node was constructed with, which the Curvy pool also talks to (deployment
    /// discovery, note index, submissions).
    ///
    /// Held so a caller never passes the same URL twice: it is not configurable per pool, since a
    /// pool pointed at a different Blokli than its node's would see a different chain view.
    #[cfg(all(feature = "pix-curvy", not(feature = "pix-test")))]
    blokli: BlokliEndpoint,
}

impl std::ops::Deref for Edgli {
    type Target = HoprEdgeClient;

    fn deref(&self) -> &Self::Target {
        &self.hopr
    }
}

/// The optional inputs of [`Edgli::new`].
#[derive(Clone, Debug, Default)]
pub struct EdgliOptions {
    /// Connector config overrides; `None` applies the connector defaults.
    pub blokli_connector_config: Option<BlockchainConnectorConfig>,
    /// When `true`, probe non-public (private, loopback, link-local) peer addresses from
    /// announcements; when `false` they are filtered out before dialing.
    pub probe_local_addresses: bool,
    /// File that keeps the outgoing ticket indices across restarts, created if missing; must not
    /// be shared with another node. With `None`, a temporary file is used and a restarted node
    /// issues already used indices again, which its peers reject as replays.
    pub ticket_store_path: Option<PathBuf>,
    /// Nameservers for `/dns*` peer addresses and, on macOS, the interface for p2p, Blokli and PIX
    /// pool sockets (replacing the endpoint's); `None` keeps routing table and system DNS.
    pub network_egress: Option<NetworkEgress>,
}

impl Edgli {
    /// Constructs and starts an edge HOPR node.
    ///
    /// # Arguments
    /// * `cfg` – full HOPR node configuration; set `cfg.protocol.path_planner`
    ///   before calling to control the routing strategy.  Use
    ///   [`crate::latency_path_planner_config`] to obtain a latency-optimised default.
    ///   `cfg.protocol.mixer` is pinned here to the Poisson engine with a 1 ms
    ///   `max_delay`, so only its `capacity` is taken from the caller.
    /// * `hopr_keys` – chain and packet keypairs
    /// * `blokli_endpoint` – Blokli service URL and optional DNS override, built with
    ///   [`BlokliEndpoint::new`]; there is no default URL
    /// * `options` – optional inputs, see [`EdgliOptions`]; `EdgliOptions::default()` sets none
    /// * `visitor` – called at each [`EdgliInitState`] transition for progress reporting
    pub async fn new(
        cfg: HoprLibConfig,
        hopr_keys: HoprKeys,
        blokli_endpoint: BlokliEndpoint,
        options: EdgliOptions,
        visitor: impl Fn(EdgliInitState) + Send + 'static,
    ) -> Result<Self> {
        let EdgliOptions {
            blokli_connector_config,
            probe_local_addresses,
            ticket_store_path,
            network_egress,
        } = options;
        let mut cfg = cfg;
        #[cfg(target_os = "macos")]
        let blokli_endpoint = match &network_egress {
            Some(network_egress) => blokli_endpoint.with_interface(&network_egress.interface),
            None => blokli_endpoint,
        };
        let network_egress = network_egress
            .as_ref()
            .map(BoundNetworkEgress::new)
            .transpose()?;
        cfg.protocol.mixer = edge_mixer_config(cfg.protocol.mixer);

        visitor(EdgliInitState::ValidatingConfig);
        if let hopr_lib::config::HostType::IPv4(address) = &cfg.host.address {
            let ipv4: std::net::Ipv4Addr = address
                .parse()
                .map_err(|e| EdgliError::ConfigError(format!("{e}")))?;

            if ipv4.is_loopback() && !cfg.protocol.transport.prefer_local_addresses {
                Err(hopr_lib::errors::HoprLibError::GeneralError(
                    "Cannot announce a loopback address".into(),
                ))?;
            }
        }

        let chain_key: &ChainKeypair = &hopr_keys.chain_key;
        let packet_key: &OffchainKeypair = &hopr_keys.packet_key;
        let packet_public_key: OffchainPublicKey = *packet_key.public();

        visitor(EdgliInitState::IdentifyingNode);
        info!(
            packet_key = packet_key.public().to_peerid_str(),
            blockchain_address = %chain_key.public().to_address(),
            "Node public identifiers"
        );

        #[cfg(feature = "blokli")]
        let chain_connector = {
            let blokli_config = blokli_connector_config.unwrap_or_default();
            visitor(EdgliInitState::ConnectingBlockchain);
            let mut connector = create_trustful_hopr_blokli_connector_in_memory(
                chain_key,
                blokli_config,
                blokli_endpoint.build_client(),
                cfg.safe_module.module_address,
            )
            .await?;
            connector.connect().await?;
            Arc::new(connector)
        };

        visitor(EdgliInitState::CreatingNode);
        info!("Building HOPR edge node directly via HoprBuilder");

        let probe_cfg = EgressConfig {
            interval: std::time::Duration::from_secs(3),
            ..Default::default()
        };
        probe_cfg
            .validate_against_probe_timeout(cfg.protocol.probe.timeout)
            .map_err(|error| EdgliError::InvalidSetting {
                setting: "probe configuration",
                source: error.into(),
            })?;

        let ticket_store = match &ticket_store_path {
            Some(path) => {
                info!(path = %path.display(), "Opening the ticket store");
                RedbStore::new(path).map_err(TicketManagerError::store)?
            }
            None => {
                tracing::warn!(
                    "No ticket store file given: outgoing ticket indices will be issued again after a restart"
                );
                RedbStore::new_temp().map_err(TicketManagerError::store)?
            }
        };
        let ticket_factory = ticket_factory_from_chain(&chain_connector, ticket_store).await?;
        let outgoing_ticket_indices =
            Arc::new(OutgoingTicketIndices::start(ticket_factory.clone()));

        let path_cfg = cfg.protocol.path_planner;
        let graph: SharedChannelGraph = Arc::new(
            ChannelGraph::with_config(
                *packet_key.public(),
                ChannelGraphConfig {
                    edge_penalty: path_cfg.edge_penalty,
                    min_ack_rate: path_cfg.min_ack_rate,
                    max_plausible_loopback_rtt: path_cfg.max_plausible_loopback_rtt,
                    starvation: StarvationParams {
                        min_loopbacks_for_rate: path_cfg.min_loopbacks_for_rate,
                        min_return_rate: path_cfg.min_loopback_return_rate,
                    },
                    ..Default::default()
                },
            )
            .map_err(|e| EdgliError::ConfigError(format!("invalid channel graph config: {e}")))?,
        );
        // Built before the node so the control handle outlives the move into the builder.
        let discovery = FullNetworkDiscovery::new(packet_public_key, probe_cfg, graph.clone());
        let egress = discovery.control();
        let safe_address = cfg.safe_module.safe_address;
        let module_address = cfg.safe_module.module_address;

        visitor(EdgliInitState::StartingNode);
        #[cfg(feature = "state-dump")]
        let state_dump = crate::state_dump::EdgeStateDump::new(
            chain_key.public().to_address().to_string(),
            packet_public_key,
        );
        let peer_resolver = network_egress.clone();
        let peer_ips = PeerIps::default();
        let announced_peer_ips = peer_ips.clone();
        #[cfg(target_os = "macos")]
        let socket_hook = network_egress.as_ref().map(BoundNetworkEgress::socket_hook);
        let builder = HoprBuilder
            .with_identity(chain_key, packet_key)
            .with_config(cfg)
            .with_safe_module(&safe_address, &module_address)
            .with_chain_api(move |_ctx| chain_connector)
            .with_graph(move |_ctx| graph)
            .with_network(move |ctx| {
                Box::pin(async move {
                    let peer_discovery_rx = ctx.take_peer_discovery_rx().ok_or(
                        hopr_lib::errors::HoprLibError::BuilderError(
                            "peer_discovery_rx already taken",
                        ),
                    )?;
                    let multiaddresses = vec![
                        (&ctx.cfg.host)
                            .try_into()
                            .map_err(hopr_lib::errors::HoprLibError::TransportError)?,
                    ];
                    let announcements = peer_discovery_rx.then(move |(peer_id, addrs)| {
                        let resolver = peer_resolver.clone();
                        let peer_ips = announced_peer_ips.clone();
                        async move {
                            // Resolved before filtering, so a name pointing at a private address is filtered too.
                            let addrs = match resolver {
                                Some(resolver) => resolver.resolve_peer_addresses(addrs).await,
                                None => addrs,
                            };
                            // Before filtering, so the embedder sees every address the peer resolved to.
                            record_peer_ips(&peer_ips, &peer_id, &addrs);
                            PeerDiscovery::Announce(
                                peer_id,
                                probeable_addresses(addrs, probe_local_addresses),
                            )
                        }
                    });
                    let nb = HoprLibp2pNetworkBuilder::new(announcements);
                    #[cfg(target_os = "macos")]
                    let nb = match socket_hook {
                        Some(hook) => nb.with_socket_config(hook),
                        None => nb,
                    };
                    nb.build(
                        &ctx.packet_key,
                        multiaddresses,
                        "/hopr/mix/1.1.0",
                        ctx.cfg.protocol.transport.prefer_local_addresses,
                    )
                    .await
                    .map_err(|e| hopr_lib::errors::HoprLibError::GeneralError(e.to_string()))
                })
            })
            .with_cover_traffic(move |_ctx| discovery);
        #[cfg(feature = "state-dump")]
        let builder = builder.with_state_dump(state_dump);
        let node = Arc::new(builder.build_edge(ticket_factory).await?);

        visitor(EdgliInitState::Ready);
        Ok(Self {
            hopr: node,
            outgoing_ticket_indices,
            packet_public_key,
            egress,
            network_egress,
            peer_ips,
            #[cfg(all(feature = "pix-test", not(feature = "pix-curvy")))]
            chain_key: hopr_keys.chain_key,
            #[cfg(all(feature = "pix-curvy", not(feature = "pix-test")))]
            blokli: blokli_endpoint,
        })
    }

    /// Returns the shared [`HoprEdgeClient`] handle.
    pub fn as_hopr(&self) -> Arc<HoprEdgeClient> {
        self.hopr.clone()
    }

    /// Saves the outgoing ticket indices to the ticket store.
    ///
    /// The indices are also saved periodically and when the last `Edgli` clone is dropped;
    /// call this before shutting down when the process may exit without dropping it.
    pub async fn save_outgoing_ticket_indices(&self) -> Result<()> {
        self.outgoing_ticket_indices.save().await
    }

    /// Subscribes to live `gvpn:exit` changes through the already-connected chain connector.
    pub fn subscribe_exit_nodes(
        &self,
    ) -> Result<impl futures::Stream<Item = crate::discovery::ExitNodeUpdate> + Send + 'static>
    {
        use hopr_lib::api::node::HasChainApi;

        Ok(crate::discovery::subscribe_exit_nodes(
            self.hopr.chain_api(),
        )?)
    }

    /// Maintains a live exit-node registry seeded with [`crate::discovery::list_exit_nodes`].
    pub fn watch_exit_nodes(
        &self,
        initial: Vec<crate::discovery::ExitNodeInfo>,
    ) -> Result<crate::discovery::ExitNodeRegistry> {
        use hopr_lib::api::node::HasChainApi;

        Ok(crate::discovery::watch_exit_nodes(
            initial,
            self.hopr.chain_api().clone(),
        )?)
    }

    /// Maintains live ticket price and minimum winning probability, seeded from the chain.
    pub async fn watch_ticket_params(&self) -> Result<crate::ticket_params::TicketParamsWatcher> {
        crate::ticket_params::watch_ticket_params(self.hopr.chain_api().clone()).await
    }

    /// The node's on-chain address.
    ///
    /// Convenience wrapper replacing the removed `Hopr::me_onchain()` method.
    pub fn me_onchain(&self) -> Address {
        use hopr_lib::api::node::HasChainApi;
        self.hopr.identity().node_address
    }

    /// The node's off-chain peer ID as a string (libp2p representation).
    ///
    /// Derived from the packet key stored at construction time.
    pub fn me_peer_id(&self) -> String {
        self.packet_public_key.to_peerid_str()
    }

    /// Replaces the [`NetworkEgress`] nameservers, e.g. after a link change; fails without one or with none.
    pub fn set_egress_nameservers(&self, nameservers: &[std::net::IpAddr]) -> Result<()> {
        let Some(network_egress) = &self.network_egress else {
            return Err(EdgliError::ConfigError(
                "the node was built without a network egress".into(),
            ));
        };
        network_egress.set_nameservers(nameservers)
    }

    /// The IP addresses each announced peer's addresses resolved to, keyed by its packet key.
    ///
    /// A `/dns*` address counts only once [`NetworkEgress`] resolved it; without egress it adds none.
    pub fn announced_peer_ips(&self) -> HashMap<OffchainPublicKey, Vec<IpAddr>> {
        self.peer_ips
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// `None` stops probing; takes effect live and leaves [`Edgli::set_cover_traffic`] alone.
    pub fn set_probing_dial(&self, dial: Option<Dial>) {
        self.hopr.probe_control().set_dial(dial);
    }

    /// The current probing dial, `None` while probing is stopped.
    pub fn probing_dial(&self) -> Option<Dial> {
        self.hopr.probe_control().dial()
    }

    /// Switches cover traffic on or off. Off by default.
    pub fn set_cover_traffic(&self, enabled: bool) {
        self.egress.set_noise(enabled);
    }

    /// Biases loopback probing towards the subgraph around the given exits, replacing any earlier
    /// focus. Pass no exits to clear it, same as [`Edgli::clear_probing_focus`].
    pub fn set_probing_focus(&self, exits: impl IntoIterator<Item = OffchainPublicKey>) {
        self.egress.set_focus(exits);
    }

    /// Returns loopback probing to the default of every announced or seen peer.
    pub fn clear_probing_focus(&self) {
        self.egress.clear_focus();
    }

    /// Returns the ideal recommended wxHOPR and xDAI for this node to reach
    /// `cfg.target_open_channels` open channels to *currently connected* peers.
    ///
    /// Unlike [`minimum_balance_recommendation`](crate::strategy::minimum_balance_recommendation),
    /// this method discounts channels already open to connected peers, so the
    /// recommendation reflects only the additional stake the strategy needs.
    /// Channels open to disconnected peers are not counted — the strategy will
    /// close and replace them.
    pub async fn ideal_balance_recommendation(
        &self,
        cfg: &super::strategy::IncentiveConfiguration,
    ) -> Result<super::strategy::BalanceRecommendation> {
        let chain = self.chain_api();
        let ticket_price = chain.minimum_ticket_price().await?;
        let win_prob = chain.minimum_incoming_ticket_win_prob().await?.as_f64();
        let max_fee_per_gas = crate::blokli::query_max_fee_per_gas(chain.client()).await?;

        let source = HasChainApi::identity(&*self.hopr).node_address;
        let all_channels = IncentiveChannelOperations::channels_from(&*self.hopr, source).await?;

        let connected: HashSet<_> = crate::traits::EdgeNodeApi::connected_peer_addresses(self)
            .await?
            .into_iter()
            .collect();

        // Disconnected peers' channels count neither as missing nor as headroom: keeps the figure a floor.
        let open_to_connected_balances: Vec<HoprBalance> = all_channels
            .iter()
            .filter(|c| c.status == ChannelStatus::Open && connected.contains(&c.destination))
            .map(|c| c.balance)
            .collect();

        let missing = cfg
            .target_open_channels
            .saturating_sub(open_to_connected_balances.len());
        // Zero for a running node — hopr-lib announces during startup — but
        // verified on-chain rather than assumed.
        // A running node cannot start without a Safe, so it is always deployed here.
        let costs = super::strategy::compute_costs_to_start(chain, Some(source), true).await?;
        super::strategy::compute_balance_recommendation(
            ticket_price,
            win_prob,
            missing,
            costs,
            cfg,
            &open_to_connected_balances,
            max_fee_per_gas,
        )
    }

    /// Returns the data-throughput capacities of every wxHOPR stake the node can
    /// draw on, as a [`super::strategy::CapacityAllocations`]: open outgoing
    /// channels keyed by destination peer, the unallocated Safe balance, and
    /// wxHOPR on the node EOA (deposited, not yet swept into the Safe).  Each
    /// [`super::strategy::Capacity`] holds the wxHOPR stake, the floor number
    /// of session frames it can fund at the current ticket price, and the
    /// corresponding raw byte capacity (`expected_messages × SESSION_MTU`).
    pub async fn describe_current_capacity_allocations(
        &self,
    ) -> Result<super::strategy::CapacityAllocations> {
        let chain = self.chain_api();
        let ticket_price = chain.minimum_ticket_price().await?;
        let win_prob = chain.minimum_incoming_ticket_win_prob().await?.as_f64();

        let node_address = HasChainApi::identity(&*self.hopr).node_address;
        let channels = IncentiveChannelOperations::channels_from(&*self.hopr, node_address).await?;

        let safe_balance = match ChainReadSafeOperations::safe_info(
            &chain,
            SafeSelector::NodeAddress(node_address),
        )
        .await?
        {
            Some(safe) => chain.balance(safe.address).await?,
            None => HoprBalance::zero(),
        };

        let node_wxhopr: HoprBalance = chain.balance(node_address).await?;

        let mut peer_allocations = std::collections::HashMap::new();
        for c in channels
            .into_iter()
            .filter(|c| c.status == ChannelStatus::Open)
        {
            let capacity = super::strategy::compute_capacity(c.balance, ticket_price, win_prob)?;
            peer_allocations.insert(c.destination, capacity);
        }

        Ok(super::strategy::CapacityAllocations {
            peer_allocations,
            node: super::strategy::compute_capacity(node_wxhopr, ticket_price, win_prob)?,
            safe: super::strategy::compute_capacity(safe_balance, ticket_price, win_prob)?,
        })
    }

    /// This node's own PIX dimensions, as the `PixParams` a Session announces.
    ///
    /// Thin wrapper over [`crate::strategy::pix_ssa_quota`] on this node's configuration; see there
    /// for why the dimensions are derived rather than supplied. Pair with [`quota_per_ssa`] to size
    /// the wxHOPR float a Session will need.
    ///
    /// [`quota_per_ssa`]: crate::strategy::quota_per_ssa
    #[cfg(feature = "pix")]
    pub fn pix_ssa_quota(&self) -> Result<hopr_lib::PixParams> {
        crate::strategy::pix_ssa_quota(self.hopr.config())
    }

    /// `base` with PIX switched on: the `UsePIX` capability added.
    ///
    /// Every other field of `base` is passed through, so the caller keeps control of routing,
    /// SURB management and flow control.
    #[cfg(feature = "pix")]
    pub fn with_pix(
        &self,
        base: hopr_lib::HoprSessionClientConfig,
    ) -> Result<hopr_lib::HoprSessionClientConfig> {
        let _ = self.pix_ssa_quota()?;

        Ok(hopr_lib::HoprSessionClientConfig {
            capabilities: base.capabilities | hopr_lib::SessionCapability::UsePIX,
            ..base
        })
    }

    /// Run a node with HOPR edge strategies integrated.
    ///
    /// The default reactor runs a single
    /// [`ChannelLifecycleStrategy`](hopr_strategy::channel_lifecycle::ChannelLifecycleStrategy)
    /// which owns open / fund / close / finalize for outgoing payment channels.
    ///
    /// Requires exactly one channel-lifecycle strategy: its state is the reactor's reported health.
    /// It sees the Safe without the PIX refill's share, and while that share is short the reactor
    /// rebuilds it to close its worst channels.
    #[cfg(feature = "blokli")]
    pub fn run_reactor_from_cfg(
        &self,
        cfg: super::strategy::MultiStrategyConfig,
    ) -> Result<ReactorHandle> {
        use super::strategy::EdgeStrategyKind;
        #[cfg(feature = "pix")]
        use hopr_strategy::pix::strategy::PixStrategy;
        use hopr_strategy::{
            auto_approval::AutoApprovalStrategy,
            channel_lifecycle::ChannelLifecycleStrategy,
            strategy::{MultiStrategy, Strategy},
        };

        let node = self.hopr.clone();

        // `build` became fallible in hopr-strategy 0.26. Propagate rather than unwrap: a strategy
        // that failed to construct would otherwise leave the reactor running with nothing driving
        // channel lifecycle, which looks like a healthy node that never opens a channel.
        let mut strategies: Vec<Box<dyn Strategy + Send>> =
            Vec::with_capacity(cfg.strategies.len());
        // Built here, run apart from the others, so it can be rebuilt without restarting them.
        let mut lifecycle: Option<(
            Box<dyn Strategy + Send>,
            hopr_strategy::channel_lifecycle::ChannelLifecycleConfig,
        )> = None;
        #[cfg(feature = "pix-curvy")]
        let mut pix_float: Option<PixFloatHandle> = None;
        #[cfg(feature = "pix-curvy")]
        let mut pix_deposits: Option<crate::PixDepositHold> = None;
        #[cfg(feature = "pix-curvy")]
        let mut pix_deposit_cancel: Option<crate::PixDepositCancel> = None;
        #[cfg(feature = "pix-curvy")]
        let mut pix_funding: Option<(super::strategy::PixFundingPolicy, bool, f64)> = None;
        // Zero unless a funded PIX pool claims part of the Safe from the channels.
        let safe_reserve = crate::safe_policy::SafeReserve::default();
        let channel_freeze = crate::safe_policy::ChannelFreeze::default();
        let (lifecycle_mode, lifecycle_modes) =
            tokio::sync::watch::channel(crate::reclaim::LifecycleMode::Normal);
        let policy_node = Arc::new(crate::safe_policy::PolicyNode::new(
            Arc::clone(&node),
            safe_reserve.clone(),
            channel_freeze.clone(),
            lifecycle_modes.clone(),
        ));
        cfg.validate()?;
        for kind in cfg.strategies {
            let built: Option<Box<dyn Strategy + Send>> = match kind {
                EdgeStrategyKind::ChannelLifecycle(sub_cfg) => {
                    let built = ChannelLifecycleStrategy::new((*sub_cfg).clone())
                        .build(Arc::clone(&policy_node))?;
                    lifecycle = Some((built, *sub_cfg));
                    None
                }
                EdgeStrategyKind::AutoApproval(sub_cfg) => {
                    // On the node itself, not `policy_node`: approving the allowance moves no wxHOPR,
                    // so the PIX reserve and lifecycle modes do not apply to it.
                    Some(
                        AutoApprovalStrategy::new(sub_cfg, AUTO_APPROVAL_INTERVAL)
                            .build(Arc::clone(&node))?,
                    )
                }
                #[cfg(feature = "pix")]
                EdgeStrategyKind::Pix(sub_cfg) => {
                    // Only trace of which pool this build picked, and anonymity differs between them -- worth logging.
                    tracing::info!(
                        pool = PIX_POOL,
                        price_per_byte = %sub_cfg.strategy.price_per_byte,
                        max_ssa_allocation = %sub_cfg.strategy.max_ssa_allocation,
                        max_deposit_tracking_time = ?sub_cfg.pool.max_deposit_tracking_time,
                        "enabling the PIX strategy"
                    );
                    // The pool checks `chain_key` against the node's identity at build time; it signs the sweep's gas top-up, which cannot go through the Safe module.
                    #[cfg(all(feature = "pix-test", not(feature = "pix-curvy")))]
                    let built =
                        PixStrategy::new(sub_cfg.strategy.to_upstream(&sub_cfg.state_password))
                            .build_non_anonymous::<_, SpecDepositAddress>(
                            Arc::clone(&node),
                            self.chain_key.clone(),
                            sub_cfg.pool.to_upstream(),
                        )?;
                    // Built here rather than by `build_curvy` so the float handle can share the pool with the strategy.
                    #[cfg(all(feature = "pix-curvy", not(feature = "pix-test")))]
                    let built = {
                        // Upstream keeps the funding policy on the strategy, but only this pool accepts one.
                        let upstream = hopr_strategy::pix::strategy::PixStrategyConfig {
                            funding: sub_cfg.pool.funding.clone(),
                            ..sub_cfg.strategy.to_upstream(&sub_cfg.state_password)
                        };
                        let password = upstream.pix_recovery_password(
                            "the Curvy pool's state file is sealed under it",
                        )?;
                        let strategy = PixStrategy::new(upstream);
                        let deposit_cancel = strategy.deposit_cancel();
                        let relayer_http =
                            crate::pix_hold::relayer_http_client(&sub_cfg.pool, &self.blokli)?;
                        // Without it, a closed session's allocation in flight is still submitted.
                        let pool = Arc::new(
                            CurvyDepositPool::with_http_client(
                                Arc::clone(&node),
                                sub_cfg
                                    .pool
                                    .to_upstream(&self.blokli, sub_cfg.state_dir.as_deref()),
                                &password,
                                relayer_http,
                            )?
                            .with_deposit_cancel(deposit_cancel.clone()),
                        );
                        let (held_pool, hold) = crate::pix_hold::hold_deposits(pool);
                        let held_pool = Arc::new(held_pool);
                        pix_float = Some(PixFloatHandle(Arc::clone(&held_pool)));
                        pix_deposits = Some(hold);
                        pix_funding = sub_cfg.pool.funding.clone().map(|policy| {
                            (
                                policy,
                                sub_cfg.pool.reclaim_channels,
                                sub_cfg.pool.activation_fee_multiplier,
                            )
                        });
                        pix_deposit_cancel = Some(deposit_cancel);
                        strategy.build_curvy_with_pool::<_, _, SpecDepositAddress>(
                            held_pool,
                            Arc::clone(&node),
                        )?
                    };
                    Some(built)
                }
            };
            strategies.extend(built);
        }

        let (lifecycle, lifecycle_cfg) = lifecycle.ok_or_else(|| {
            EdgliError::ConfigError(
                "reactor requires a channel-lifecycle strategy to expose its state".into(),
            )
        })?;
        let strategy_state = StrategyStateHandle::new(lifecycle.state_handle());
        let channel_writes = policy_node.channel_writes();
        // Past its lease the strategy itself gives a write up.
        let settle_within = lifecycle_cfg.concurrency.action_lease_timeout;
        #[cfg(feature = "pix-curvy")]
        let (channel_funding, min_open_channels, warm_after) = (
            lifecycle_cfg.funding.clone(),
            lifecycle_cfg.population.min_open_channels,
            lifecycle_cfg.restart.startup_close_grace_period,
        );
        let lifecycle = crate::reclaim::supervise_lifecycle(
            lifecycle,
            move |mode| {
                ChannelLifecycleStrategy::new(crate::reclaim::lifecycle_config(
                    &lifecycle_cfg,
                    mode,
                ))
                .build(Arc::clone(&policy_node))
            },
            move || {
                let channel_writes = channel_writes.clone();
                async move {
                    if tokio::time::timeout(settle_within, channel_writes.settled())
                        .await
                        .is_err()
                    {
                        tracing::warn!(
                            ?settle_within,
                            "channel writes still unconfirmed; rebuilding the channel-lifecycle strategy anyway"
                        );
                    }
                }
            },
            lifecycle_modes,
            strategy_state.clone(),
        );

        let mut multi_strategy = MultiStrategy::new(strategies);

        #[cfg(feature = "pix-curvy")]
        let safe_policy = pix_funding.map(|(policy, reclaim, multiplier)| {
            let node = Arc::clone(&node);
            let kept = crate::safe_policy::KeptFromData {
                funding: channel_funding,
                min_open_channels,
                top_up: policy.top_up,
                multiplier,
            };
            crate::safe_policy::run_safe_policy(
                move || {
                    let node = Arc::clone(&node);
                    let kept = kept.clone();
                    async move {
                        crate::safe_policy::read_safe_view(
                            hopr_lib::api::node::HasChainApi::chain_api(&*node),
                            hopr_lib::api::node::HasChainApi::identity(&*node).safe_address,
                            &kept,
                        )
                        .await
                    }
                },
                policy.top_up,
                reclaim,
                warm_after,
                safe_reserve.clone(),
                channel_freeze.clone(),
                lifecycle_mode,
            )
        });
        // Without a funded pool the channel strategy never needs another config.
        #[cfg(not(feature = "pix-curvy"))]
        drop(lifecycle_mode);

        let (abortable, abort_handle) = futures::future::abortable(async move {
            let others = async move {
                if let Err(e) = multi_strategy.run().await {
                    tracing::error!(%e, "edge strategy reactor failed");
                }
            };
            #[cfg(feature = "pix-curvy")]
            if let Some(safe_policy) = safe_policy {
                futures::future::join3(lifecycle, others, safe_policy).await;
                return;
            }
            futures::future::join(lifecycle, others).await;
        });

        tokio::spawn(abortable);
        Ok(ReactorHandle {
            abort_handle,
            strategy_state,
            #[cfg(feature = "pix-curvy")]
            pix_float,
            #[cfg(feature = "pix-curvy")]
            pix_deposits,
            #[cfg(feature = "pix-curvy")]
            pix_deposit_cancel,
            safe_reserve,
            channel_freeze,
        })
    }
}

/// Live read of the channel-lifecycle strategy's own `Running` / `Degraded` / `Failed` verdict,
/// following the strategy across rebuilds.
#[derive(Clone)]
pub struct StrategyStateHandle(Arc<std::sync::Mutex<Arc<super::strategy::AtomicStrategyState>>>);

impl StrategyStateHandle {
    pub(crate) fn new(cell: Arc<super::strategy::AtomicStrategyState>) -> Self {
        Self(Arc::new(std::sync::Mutex::new(cell)))
    }

    pub(crate) fn follow(&self, cell: Arc<super::strategy::AtomicStrategyState>) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = cell;
    }

    pub fn state(&self) -> super::strategy::StrategyState {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// The Curvy pool's shielded float: what deposits are paid from, topped up from the Safe.
#[cfg(feature = "pix-curvy")]
#[derive(Clone)]
pub struct PixFloatHandle(
    Arc<crate::pix_hold::HeldDepositPool<Arc<CurvyDepositPool<HoprEdgeClient>>>>,
);

#[cfg(feature = "pix-curvy")]
impl PixFloatHandle {
    /// The pool's own ledger: counts a shield from submission, so keep a margin when topping up against it.
    pub async fn available_balance(&self) -> Result<HoprBalance> {
        Ok(self.0.available_balance().await?)
    }

    /// Shields `amount` from the Safe into the float, on top of what it holds; the funding policy, if any, tops up on its own.
    pub async fn fund(&self, amount: HoprBalance) -> Result<()> {
        Ok(self.0.fund(amount).await?)
    }
}

/// Returned by [`Edgli::run_reactor_from_cfg`].
pub struct ReactorHandle {
    pub abort_handle: AbortHandle,
    pub strategy_state: StrategyStateHandle,
    /// `Some` when a PIX strategy runs on the Curvy pool.
    #[cfg(feature = "pix-curvy")]
    pub pix_float: Option<PixFloatHandle>,
    /// `Some` when a PIX strategy runs on the Curvy pool; starts released, `hold` holds its relayer calls until `release`.
    #[cfg(feature = "pix-curvy")]
    pub pix_deposits: Option<crate::PixDepositHold>,
    /// `Some` when a PIX strategy runs on the Curvy pool; cancels a closed session's deposits.
    #[cfg(feature = "pix-curvy")]
    pub pix_deposit_cancel: Option<crate::PixDepositCancel>,
    /// What the PIX pool's next refill keeps of the Safe; the channel-lifecycle strategy sees and spends only the rest.
    pub safe_reserve: crate::safe_policy::SafeReserve,
    /// Set by the embedder to stop every channel open, top-up and new close.
    pub channel_freeze: crate::safe_policy::ChannelFreeze,
}

/// The mixer config an edge node runs with: the Poisson engine with a 1 ms hard delay bound.
///
/// An edge node only mixes its own outgoing packets, so the operator's timing knobs are dropped
/// and only `capacity` is carried over. Any added delay costs tunnel QoS for no anonymity gain.
fn edge_mixer_config(
    operator_mixer: hopr_lib::config::MixerConfig,
) -> hopr_lib::config::MixerConfig {
    hopr_lib::config::MixerConfig {
        capacity: operator_mixer.capacity,
        ..hopr_lib::config::MixerConfig::new_poisson(std::time::Duration::from_millis(1), 0.01)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_state_as_ref_matches_to_string() {
        // strum's AsRefStr intentionally returns the same value as to_string()
        // (see strum comment: "always enum.as_ref().to_string() == enum.to_string()")
        assert_eq!(
            EdgliInitState::ValidatingConfig.as_ref(),
            EdgliInitState::ValidatingConfig.to_string()
        );
        assert_eq!(
            EdgliInitState::Ready.as_ref(),
            EdgliInitState::Ready.to_string()
        );
    }

    #[test]
    fn init_state_strum_to_string() {
        assert_eq!(
            EdgliInitState::ValidatingConfig.to_string(),
            "Validating host configuration..."
        );
        assert_eq!(
            EdgliInitState::ConnectingBlockchain.to_string(),
            "Establishing blockchain connection to read the chain events..."
        );
        assert_eq!(
            EdgliInitState::StartingNode.to_string(),
            "Starting node and network protocols..."
        );
        assert_eq!(
            EdgliInitState::Ready.to_string(),
            "Initialization complete."
        );
    }

    #[test]
    fn init_state_all_variants_covered() {
        let all = [
            EdgliInitState::ValidatingConfig,
            EdgliInitState::IdentifyingNode,
            EdgliInitState::ConnectingBlockchain,
            EdgliInitState::CreatingNode,
            EdgliInitState::StartingNode,
            EdgliInitState::Ready,
        ];
        // Verify each variant has a non-empty display string
        for state in &all {
            assert!(!state.to_string().is_empty(), "{state:?} has empty display");
        }
    }

    #[test]
    fn no_initializing_database_state() {
        // Ensure the removed InitializingDatabase variant does not exist.
        // Parse the exact snake_case serialize form strum would derive for it.
        assert!("initializing_database".parse::<EdgliInitState>().is_err());
        // Exhaustive match — the compiler enforces this if a new variant is added.
        fn _exhaustive(s: EdgliInitState) {
            match s {
                EdgliInitState::ValidatingConfig
                | EdgliInitState::IdentifyingNode
                | EdgliInitState::ConnectingBlockchain
                | EdgliInitState::CreatingNode
                | EdgliInitState::StartingNode
                | EdgliInitState::Ready => {}
            }
        }
    }

    fn ma(s: &str) -> Multiaddr {
        s.parse().unwrap()
    }

    #[test]
    fn probeable_addresses_filters_local_by_default() {
        let public = ma("/ip4/8.8.8.8/tcp/9091");
        let addrs = vec![
            public.clone(),
            ma("/ip4/192.168.1.5/tcp/9091"),
            ma("/ip4/10.0.0.2/tcp/9091"),
            ma("/ip4/127.0.0.1/tcp/9091"),
            ma("/ip6/::1/tcp/9091"),
            ma("/ip6/fc00::1/tcp/9091"),
        ];

        assert_eq!(probeable_addresses(addrs, false), vec![public]);
    }

    #[test]
    fn probeable_addresses_keeps_all_when_probing_local() {
        let addrs = vec![
            ma("/ip4/8.8.8.8/tcp/9091"),
            ma("/ip4/192.168.1.5/tcp/9091"),
            ma("/ip4/127.0.0.1/tcp/9091"),
            ma("/ip6/::1/tcp/9091"),
            ma("/ip6/fc00::1/tcp/9091"),
        ];

        assert_eq!(probeable_addresses(addrs.clone(), true), addrs);
    }

    #[test]
    fn probeable_addresses_drops_all_local_to_empty() {
        let addrs = vec![
            ma("/ip4/192.168.1.5/tcp/9091"),
            ma("/ip4/10.0.0.2/tcp/9091"),
            ma("/ip6/::1/tcp/9091"),
            ma("/ip6/fc00::1/tcp/9091"),
        ];

        assert!(probeable_addresses(addrs, false).is_empty());
    }

    #[test]
    fn peer_ips_keep_each_leading_ip_once_and_skip_unresolved_names() {
        let peer = *OffchainKeypair::random().public();
        let peer_ips = PeerIps::default();
        let addrs = [
            ma("/ip4/203.0.113.5/udp/9091/quic-v1"),
            ma("/ip4/203.0.113.5/tcp/9091"),
            ma("/ip6/2001:db8::5/tcp/9091"),
            ma("/dns4/peer.example/tcp/9091"),
        ];

        record_peer_ips(&peer_ips, &PeerId::from(peer), &addrs);

        let expected: Vec<IpAddr> = vec![
            "203.0.113.5".parse().unwrap(),
            "2001:db8::5".parse().unwrap(),
        ];
        assert_eq!(peer_ips.read().unwrap().get(&peer), Some(&expected));
    }

    #[test]
    fn peer_ips_follow_the_latest_announcement() {
        let peer = *OffchainKeypair::random().public();
        let peer_ips = PeerIps::default();

        record_peer_ips(
            &peer_ips,
            &PeerId::from(peer),
            &[ma("/ip4/203.0.113.5/tcp/9091")],
        );
        record_peer_ips(
            &peer_ips,
            &PeerId::from(peer),
            &[ma("/ip4/198.51.100.9/tcp/9091")],
        );

        let expected: Vec<IpAddr> = vec!["198.51.100.9".parse().unwrap()];
        assert_eq!(peer_ips.read().unwrap().get(&peer), Some(&expected));
    }

    #[test]
    fn probeable_addresses_empty_input() {
        assert!(probeable_addresses(vec![], false).is_empty());
        assert!(probeable_addresses(vec![], true).is_empty());
    }

    mod strategy_state_handle {
        use std::sync::Arc;
        use std::sync::atomic::Ordering;

        use super::super::StrategyStateHandle;
        use crate::strategy::{AtomicStrategyState, StrategyState};

        #[test]
        fn reads_degraded_when_the_strategy_reports_degraded() {
            let cell = Arc::new(AtomicStrategyState::new(StrategyState::Running));
            let handle = StrategyStateHandle::new(cell.clone());
            cell.store(StrategyState::Degraded, Ordering::Relaxed);
            assert_eq!(handle.state(), StrategyState::Degraded);
        }

        #[test]
        fn follows_a_rebuilt_strategy() {
            let handle =
                StrategyStateHandle::new(Arc::new(AtomicStrategyState::new(StrategyState::Failed)));
            handle.follow(Arc::new(AtomicStrategyState::new(StrategyState::Running)));
            assert_eq!(handle.state(), StrategyState::Running);
        }

        #[test]
        fn reads_failed_never_silently_running() {
            let cell = Arc::new(AtomicStrategyState::new(StrategyState::Running));
            let handle = StrategyStateHandle::new(cell.clone());
            cell.store(StrategyState::Failed, Ordering::Relaxed);
            assert_eq!(handle.state(), StrategyState::Failed);
        }
    }

    mod outgoing_ticket_indices {
        use hopr_lib::api::{chain::ChannelEntry, types::internal::channels::ChannelStatus};

        use super::super::OutgoingTicketIndices;
        use super::*;

        fn open_channel() -> anyhow::Result<ChannelEntry> {
            Ok(ChannelEntry::builder()
                .between(&ChainKeypair::random(), &ChainKeypair::random())
                .amount(10)
                .ticket_index(0)
                .status(ChannelStatus::Open)
                .epoch(1)
                .build()?)
        }

        #[tokio::test]
        async fn are_saved_when_dropped() -> anyhow::Result<()> {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("tickets.redb");
            let channel = open_channel()?;

            let factory = Arc::new(HoprTicketFactory::new(RedbStore::new(&path)?));
            factory.sync_from_outgoing_channels(&[channel])?;
            let indices = OutgoingTicketIndices::start(factory.clone());
            assert_eq!(0, factory.next_outgoing_ticket_index(&channel));
            assert_eq!(1, factory.next_outgoing_ticket_index(&channel));
            drop(indices);
            drop(factory);

            let factory = HoprTicketFactory::new(RedbStore::new(&path)?);
            factory.sync_from_outgoing_channels(&[channel])?;
            assert_eq!(2, factory.next_outgoing_ticket_index(&channel));
            Ok(())
        }
    }

    #[test]
    fn edge_mixer_config_keeps_the_operator_capacity() {
        let operator = hopr_lib::config::MixerConfig {
            capacity: 2_048,
            ..Default::default()
        };
        assert_eq!(edge_mixer_config(operator).capacity, 2_048);
    }

    #[test]
    fn edge_mixer_config_pins_poisson_to_one_millisecond() {
        let operator = hopr_lib::config::MixerConfig {
            capacity: 2_048,
            ..Default::default()
        };
        assert_eq!(
            edge_mixer_config(operator),
            hopr_lib::config::MixerConfig {
                capacity: 2_048,
                ..hopr_lib::config::MixerConfig::new_poisson(
                    std::time::Duration::from_millis(1),
                    0.01
                )
            }
        );
    }
}
