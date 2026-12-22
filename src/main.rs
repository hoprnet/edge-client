use std::path::PathBuf;
use std::str::FromStr;

use async_signal::{Signal, Signals};
use clap::Parser;
use futures::StreamExt;
use hopr_lib::{HoprKeys, IdentityRetrievalModes, config::HoprLibConfig};
use signal_hook::low_level;
use tracing::{info, warn};
use tracing_subscriber::prelude::*;

#[cfg(feature = "telemetry")]
use {
    opentelemetry::trace::TracerProvider,
    opentelemetry_otlp::WithExportConfig as _,
    opentelemetry_sdk::trace::{RandomIdGenerator, Sampler},
};

use edgli::{BlokliDnsOverride, BlokliEndpoint, Url, errors::EdgliError};

// Avoid musl's default allocator due to degraded performance
// https://nickb.dev/blog/default-musl-allocator-considered-harmful-to-performance
#[cfg(target_os = "linux")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// Takes all CLI arguments whose structure is known at compile-time.
/// Arguments whose structure, e.g. their default values depend on
/// file contents need be specified using `clap`s builder API
#[derive(Clone, Parser)]
#[command(author, version, about, long_about = None)]
pub struct CliArgs {
    /// Identity file password
    #[arg(
        long,
        env = "HOPR_EDGE_IDENTITY_FILE_PASSWORD",
        help = "Password for the identity file provided",
        required = true
    )]
    pub identity_password: String,

    /// Identity file path
    #[arg(
        long,
        env = "HOPR_EDGE_IDENTITY_FILE_PATH",
        help = "The path to the identity file to use",
        required = true
    )]
    pub identity_file_path: PathBuf,

    /// HOPR configuration file path
    #[arg(
        long,
        env = "HOPR_EDGE_CONFIG_FILE_PATH",
        help = "The path to the configuration path for the HOPR client",
        required = true
    )]
    pub config: PathBuf,

    /// Blokli URL
    #[arg(
        long,
        env = "HOPR_EDGE_BLOKLI_URL",
        help = "The URL of the blokli provider to use",
        required = true
    )]
    pub blokli_url: Url,

    /// Blokli DNS override
    #[arg(
        long,
        env = "HOPR_EDGE_BLOKLI_DNS_OVERRIDE",
        value_parser = BlokliDnsOverride::from_str,
        help = "The DNS override for the blokli provider; IPv6 addresses with a port must use brackets, for example [::1]:3002",
        required = false
    )]
    pub blokli_dns_override: Option<BlokliDnsOverride>,

    /// Probe non-public (private, loopback, link-local) peer addresses from announcements
    #[arg(
        long,
        env = "HOPR_EDGE_PROBE_LOCAL_ADDRESSES",
        help = "Probe non-public (private/loopback/link-local) peer addresses received in announcements (default: filtered out)",
        default_value_t = false
    )]
    pub probe_local_addresses: bool,

    /// Ticket store file path
    #[arg(
        long,
        env = "HOPR_EDGE_TICKET_STORE_FILE_PATH",
        help = "The path to the file keeping the outgoing ticket indices across restarts (default: a temporary file, so indices are issued again after a restart)",
        required = false
    )]
    pub ticket_store_file_path: Option<PathBuf>,

    /// Enable the opt-in tile-based packet Data Plane engine with the Edge memory profile
    #[cfg(feature = "tile-pipeline")]
    #[arg(
        long,
        env = "HOPR_EDGE_TILE_PIPELINE",
        help = "Enable the tile-based packet Data Plane engine using the lightweight Edge profile",
        default_value_t = false
    )]
    pub tile_pipeline: bool,
}

fn init_logger() -> anyhow::Result<()> {
    let env_filter = match tracing_subscriber::EnvFilter::try_from_default_env() {
        Ok(filter) => filter,
        Err(_) => {
            tracing_subscriber::filter::EnvFilter::new("info").add_directive("isahc=error".parse()?)
        }
    };
    // Checked before the filter moves into the subscriber; logged once the subscriber is up.
    let verbose = env_filter
        .max_level_hint()
        .is_some_and(|level| level > tracing::level_filters::LevelFilter::INFO);

    #[cfg(feature = "prof")]
    let registry = tracing_subscriber::Registry::default()
        .with(
            env_filter
                .add_directive("tokio=trace".parse()?)
                .add_directive("runtime=trace".parse()?),
        )
        .with(console_subscriber::spawn());

    #[cfg(not(feature = "prof"))]
    let registry = tracing_subscriber::Registry::default().with(env_filter);

    let format = tracing_subscriber::fmt::layer()
        .with_level(true)
        .with_target(true)
        .with_thread_ids(true)
        .with_thread_names(false);

    let format = if std::env::var("HOPRD_LOG_FORMAT")
        .map(|v| v.to_lowercase() == "json")
        .unwrap_or(false)
    {
        format.json().boxed()
    } else {
        format.boxed()
    };

    let registry = registry.with(format);

    cfg_if::cfg_if! {
        if #[cfg(feature = "telemetry")] {

            if std::env::var("HOPR_EDGE_USE_OPENTELEMETRY").map(|v| v == "true").unwrap_or(false) {
                let exporter = opentelemetry_otlp::SpanExporter::builder()
                    .with_tonic()
                    .with_protocol(opentelemetry_otlp::Protocol::Grpc)
                    .with_timeout(std::time::Duration::from_secs(5))
                    .build()?;

                let tracer = opentelemetry_sdk::trace::SdkTracerProvider::builder()
                    .with_batch_exporter(exporter)
                    .with_sampler(Sampler::AlwaysOn)
                    .with_id_generator(RandomIdGenerator::default())
                    .with_max_events_per_span(64)
                    .with_max_attributes_per_span(16)
                    .with_resource(
                        opentelemetry_sdk::Resource::builder()
                            .with_service_name(
                                std::env::var("OTEL_SERVICE_NAME")
                                    .unwrap_or(env!("CARGO_PKG_NAME").into()),
                            )
                            .build(),
                    )
                    .build()
                    .tracer(env!("CARGO_PKG_NAME"));

                tracing::subscriber::set_global_default(
                    registry.with(tracing_opentelemetry::layer().with_tracer(tracer))
                )?
            } else {
                tracing::subscriber::set_global_default(registry)?
            }
        }
        else {
            tracing::subscriber::set_global_default(registry)?
        }
    }

    if verbose {
        // The node's state lines cover what DEBUG used to be needed for, at a tiny share of the size.
        tracing::warn!(
            "RUST_LOG enables DEBUG or TRACE: logs can grow by gigabytes per hour; use it only for a short, targeted run"
        );
    }

    Ok(())
}

#[cfg_attr(feature = "runtime-tokio", tokio::main)]
async fn main() -> anyhow::Result<()> {
    init_logger()?;

    if cfg!(debug_assertions) {
        warn!("Executable was built using the DEBUG profile.");
    } else {
        info!("Executable was built using the RELEASE profile.");
    }

    let args = <CliArgs as clap::Parser>::parse();
    if !args.identity_file_path.exists() {
        return Err(EdgliError::ConfigError(format!(
            "The identity file '{}' does not exist",
            args.identity_file_path.display()
        ))
        .into());
    }

    if !args.config.exists() {
        return Err(EdgliError::ConfigError(format!(
            "The configuration file '{}' does not exist",
            args.config.display()
        ))
        .into());
    }

    let mut cfg: HoprLibConfig = serde_yaml::from_str(&std::fs::read_to_string(args.config)?)?;
    cfg.protocol.path_planner = edgli::latency_path_planner_config(0.1);
    #[cfg(feature = "tile-pipeline")]
    apply_tile_pipeline_flag(&mut cfg, args.tile_pipeline);

    // Find or create an identity
    let hopr_keys: HoprKeys = IdentityRetrievalModes::FromFile {
        password: &args.identity_password,
        id_path: &args.identity_file_path.display().to_string(),
    }
    .try_into()?;

    info!(
        version = hopr_lib::constants::APP_VERSION,
        ?cfg,
        "Starting Edgli"
    );

    let mut blokli_endpoint = BlokliEndpoint::new(args.blokli_url);
    if let Some(dns_override) = args.blokli_dns_override {
        blokli_endpoint = blokli_endpoint.with_dns_override(dns_override);
    }

    let edgli = edgli::Edgli::new(
        cfg,
        hopr_keys,
        blokli_endpoint,
        None,
        args.probe_local_addresses,
        args.ticket_store_file_path,
        |s| {
            info!(?s, "Initialization stage");
        },
    )
    .await?;

    let mut signals =
        Signals::new([Signal::Hup, Signal::Int]).map_err(|e| EdgliError::OsError(e.to_string()))?;
    while let Some(Ok(signal)) = signals.next().await {
        match signal {
            Signal::Hup => {
                info!("Received the HUP signal... not doing anything");
            }
            Signal::Int => {
                info!("Received the INT signal... tearing down the node");
                // Dropping Edgli aborts all background tasks via AbortableList
                // and saves the outgoing ticket indices one last time.
                drop(edgli);
                info!("All processes stopped... emulating the default handler...");
                low_level::emulate_default_handler(signal as i32)?;
                break;
            }
            _ => low_level::emulate_default_handler(signal as i32)?,
        }
    }

    Ok(())
}

#[cfg(feature = "tile-pipeline")]
fn apply_tile_pipeline_flag(cfg: &mut HoprLibConfig, tile_pipeline: bool) {
    if tile_pipeline && cfg.protocol.packet.pipeline.engine == edgli::PipelineEngine::Legacy {
        cfg.protocol.packet.pipeline.engine =
            edgli::PipelineEngine::Tile(edgli::edge_tile_pipeline_config());
    }
}

#[cfg(all(test, feature = "tile-pipeline"))]
mod tests {
    use super::*;
    use edgli::{PipelineEngine, TileMemoryProfile, TilePipelineConfig};

    #[test]
    fn tile_pipeline_flag_enables_edge_profile_without_overwriting_yaml() -> anyhow::Result<()> {
        let mut cfg = HoprLibConfig::default();
        apply_tile_pipeline_flag(&mut cfg, false);
        assert_eq!(cfg.protocol.packet.pipeline.engine, PipelineEngine::Legacy);

        apply_tile_pipeline_flag(&mut cfg, true);
        assert_eq!(
            cfg.protocol.packet.pipeline.engine,
            PipelineEngine::Tile(TilePipelineConfig {
                memory_profile: TileMemoryProfile::Edge,
                ..TilePipelineConfig::default()
            })
        );

        let custom = TilePipelineConfig {
            decode_tiles: Some(2),
            encode_tiles: Some(2),
            memory_profile: TileMemoryProfile::Relay,
            pin_cores: true,
            per_peer_egress_capacity: Some(128),
        };
        let mut yaml_cfg: HoprLibConfig = serde_yaml::from_str(
            r#"
protocol:
  packet:
    pipeline:
      output_concurrency: null
      input_concurrency: null
      ack_config:
        ack_input_concurrency: null
        ack_output_concurrency: null
      engine:
        tile:
          memory_profile: relay
          decode_tiles: 2
          encode_tiles: 2
          pin_cores: true
          per_peer_egress_capacity: 128
"#,
        )?;
        apply_tile_pipeline_flag(&mut yaml_cfg, true);
        assert_eq!(
            yaml_cfg.protocol.packet.pipeline.engine,
            PipelineEngine::Tile(custom)
        );

        let args = CliArgs::try_parse_from([
            "edgli",
            "--identity-password",
            "secret",
            "--identity-file-path",
            "/tmp/id",
            "--config",
            "/tmp/cfg.yaml",
            "--blokli-url",
            "http://127.0.0.1:8080",
            "--tile-pipeline",
        ])?;
        assert!(args.tile_pipeline);
        Ok(())
    }
}
