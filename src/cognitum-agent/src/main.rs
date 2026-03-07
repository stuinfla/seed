//! Cognitum Seed Agent — Rust binary for Pi Zero 2 W.
//!
//! Serves the RVF custody API over TLS on port 8443.
//! Zero external HTTP framework deps — uses std::net + rustls.
//!
//! Usage:
//!   cognitum-agent [OPTIONS]
//!
//! Options:
//!   --bind ADDR       Bind address (default: 0.0.0.0)
//!   --port PORT       Bind port (default: 8443)
//!   --store DIR       RVF store directory (default: /var/lib/cognitum/rvf-store)
//!   --cert FILE       TLS certificate PEM (default: /var/lib/cognitum/tls/cert.pem)
//!   --key FILE        TLS private key PEM (default: /var/lib/cognitum/tls/key.pem)
//!   --device-id FILE  Device ID file (default: /var/lib/cognitum/device-id)
//!   --device-key FILE Device key file (default: /var/lib/cognitum/device-key.pub)
//!   --dimension DIM   Vector dimension (default: 8)
//!   --no-tls          Disable TLS (plain HTTP)
//!   --mtls-ca FILE    CA certificate for mTLS client verification (enables mTLS)
//!   --mtls-required   Require client certs (default: optional if --mtls-ca set)
//!   --virtual         Virtual seed mode (localhost, no gadget)
//!   --cluster         Enable multi-seed clustering via mDNS (ADR-052).
//!                     Seeds advertise on _cognitum._tcp.local (UDP 5353).
//!                     NOTE: port 5353 may conflict with avahi-daemon on the Pi.
//!                     If avahi owns 5353, advertising will be skipped but
//!                     active discovery queries (outbound) still work.
//!   --help            Show this help

#[allow(dead_code)] // ADR-041 Phase 6: actuator outputs (defined, not yet wired)
mod actuator;
mod api;
mod boundary;
#[cfg(feature = "cognitive-container")]
mod cognitive;
#[cfg(feature = "cognitive-container")]
mod cognitive_api;
mod delta_sync;
mod discovery; // ADR-040/052: mDNS peer discovery — wired in via --cluster flag
mod drift;
#[allow(dead_code)] // Hardware sensor drivers (bme280, gpio, i2c, spi, uart) — used on Pi
mod drivers;
mod embedding;
#[allow(dead_code)] // ADR-045: firmware signature verification (used by api.rs handle_firmware_update)
mod firmware_verify;
mod http;
mod knn;
mod mcp;
mod mcp_tools;
mod mcp_transport;
mod measured_boot;
mod mtls;
mod overclock;
#[allow(dead_code)] // Projection matrix and HD gate — used by sensor reflex loop internals
mod projection;
mod quic_lite;
mod rate_limit;
#[allow(dead_code)] // ADR-041 Phase 6: reflex rule engine (defined, not yet wired)
mod reflex;
mod rvf_bridge;
#[allow(dead_code)] // ADR-045: seccomp sandboxing — used on Linux only
mod seccomp;
mod sensor;
mod sensor_api;
mod sensor_config;
#[allow(dead_code)] // ADR-040: shard lease tokens — API integration pending
mod shard_lease;
mod lsh_attention; // ADR-053: sublinear kNN via LSH-bucket attention
mod temporal;
mod temporal_api;
mod temporal_graph;
mod verified; // ADR-049: proof-gated vector operations

use api::DeviceState;
use rvf_bridge::{RvfStateStore, SharedStore};

use std::io::Read;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use rustls::ServerConfig;

/// Maximum concurrent connections. The Pi Zero 2 W has 512 MB RAM and
/// 4 cores — cap threads to avoid OOM under load or attack.
const MAX_CONNECTIONS: usize = 32;

// ── CLI Argument Parsing (no clap dependency) ────────────────────────

struct Args {
    bind: String,
    port: u16,
    store_dir: PathBuf,
    cert_path: PathBuf,
    key_path: PathBuf,
    device_id_path: PathBuf,
    device_key_path: PathBuf,
    dimension: u16,
    no_tls: bool,
    /// CA certificate path for mTLS client verification. When set, enables mTLS.
    mtls_ca_path: Option<PathBuf>,
    /// When true, client certs are required. When false (default), they are optional.
    mtls_required: bool,
    virtual_mode: bool,
    no_overclock: bool,
    no_cognitive: bool,
    /// Enable multi-seed clustering via mDNS (ADR-052).
    cluster: bool,
}

impl Args {
    fn parse() -> Self {
        let args: Vec<String> = std::env::args().collect();

        if args.iter().any(|a| a == "--help" || a == "-h") {
            eprintln!("cognitum-agent {}", env!("CARGO_PKG_VERSION"));
            eprintln!();
            eprintln!("Usage: cognitum-agent [OPTIONS]");
            eprintln!();
            eprintln!("Options:");
            eprintln!("  --bind ADDR       Bind address (default: 0.0.0.0)");
            eprintln!("  --port PORT       Bind port (default: 8443)");
            eprintln!("  --store DIR       RVF store directory");
            eprintln!("  --cert FILE       TLS certificate PEM");
            eprintln!("  --key FILE        TLS private key PEM");
            eprintln!("  --device-id FILE  Device ID file");
            eprintln!("  --device-key FILE Device public key file");
            eprintln!("  --dimension DIM   Vector dimension (default: 8)");
            eprintln!("  --no-tls          Disable TLS");
            eprintln!("  --mtls-ca FILE    CA cert for mTLS client verification");
            eprintln!("  --mtls-required   Require client certs (default: optional)");
            eprintln!("  --virtual         Virtual seed mode (localhost)");
            eprintln!("  --no-overclock    Disable DVFS governor (ADR-043)");
            eprintln!("  --no-cognitive    Disable cognitive container");
            eprintln!("  --cluster         Enable multi-seed clustering via mDNS");
            eprintln!("                    NOTE: may conflict with avahi-daemon on port 5353");
            std::process::exit(0);
        }

        fn arg_val(args: &[String], flag: &str) -> Option<String> {
            args.iter()
                .position(|a| a == flag)
                .and_then(|i| args.get(i + 1).cloned())
        }

        fn env_or(name: &str, default: &str) -> String {
            std::env::var(name).unwrap_or_else(|_| default.to_string())
        }

        let virtual_mode = args.iter().any(|a| a == "--virtual");

        let default_store = if virtual_mode { "./virtual-seed" } else { "/var/lib/cognitum/rvf-store" };
        let default_cert = if virtual_mode { "./cert.pem" } else { "/var/lib/cognitum/tls/cert.pem" };
        let default_key = if virtual_mode { "./key.pem" } else { "/var/lib/cognitum/tls/key.pem" };
        let default_id = if virtual_mode { "./device-id" } else { "/var/lib/cognitum/device-id" };
        let default_pub = if virtual_mode { "./device-key.pub" } else { "/var/lib/cognitum/device-key.pub" };

        Self {
            bind: arg_val(&args, "--bind")
                .unwrap_or_else(|| env_or("BIND_ADDR", "0.0.0.0")),
            port: arg_val(&args, "--port")
                .or_else(|| std::env::var("BIND_PORT").ok())
                .and_then(|s| s.parse().ok())
                .unwrap_or(8443),
            store_dir: PathBuf::from(arg_val(&args, "--store")
                .unwrap_or_else(|| env_or("RVF_STORE", default_store))),
            cert_path: PathBuf::from(arg_val(&args, "--cert")
                .unwrap_or_else(|| env_or("TLS_CERT_FILE", default_cert))),
            key_path: PathBuf::from(arg_val(&args, "--key")
                .unwrap_or_else(|| env_or("TLS_KEY_FILE", default_key))),
            device_id_path: PathBuf::from(arg_val(&args, "--device-id")
                .unwrap_or_else(|| env_or("DEVICE_ID_FILE", default_id))),
            device_key_path: PathBuf::from(arg_val(&args, "--device-key")
                .unwrap_or_else(|| env_or("DEVICE_KEY_FILE", default_pub))),
            dimension: arg_val(&args, "--dimension")
                .and_then(|s| s.parse().ok())
                .unwrap_or(8),
            no_tls: args.iter().any(|a| a == "--no-tls") || virtual_mode,
            mtls_ca_path: arg_val(&args, "--mtls-ca")
                .or_else(|| std::env::var("MTLS_CA_FILE").ok())
                .map(PathBuf::from),
            mtls_required: args.iter().any(|a| a == "--mtls-required"),
            virtual_mode,
            no_overclock: args.iter().any(|a| a == "--no-overclock"),
            no_cognitive: args.iter().any(|a| a == "--no-cognitive"),
            cluster: args.iter().any(|a| a == "--cluster"),
        }
    }
}

// ── Main ─────────────────────────────────────────────────────────────

fn main() {
    let args = Args::parse();

    eprintln!("cognitum-agent v{}", env!("CARGO_PKG_VERSION"));
    eprintln!("  mode: {}", if args.virtual_mode { "virtual" } else { "seed" });
    eprintln!("  store: {}", args.store_dir.display());
    eprintln!("  bind: {}:{}", args.bind, args.port);
    eprintln!("  tls: {}", if args.no_tls { "disabled" } else { "enabled" });

    // ── mTLS auto-detection ─────────────────────────────────────────
    // If --mtls-ca is not set, check the well-known CA cert path.
    // This allows mTLS to activate automatically when the CA cert is
    // provisioned, without requiring a flag change.
    let default_client_ca = if args.virtual_mode {
        PathBuf::from("./client-ca.pem")
    } else {
        PathBuf::from("/var/lib/cognitum/tls/client-ca.pem")
    };
    let effective_mtls_ca: Option<PathBuf> = if let Some(ref explicit) = args.mtls_ca_path {
        // Explicit --mtls-ca flag takes priority
        Some(explicit.clone())
    } else if default_client_ca.exists() {
        // Auto-detect: CA cert exists at well-known path
        eprintln!("  mtls: auto-detected {}", default_client_ca.display());
        Some(default_client_ca)
    } else {
        None
    };
    let mtls_active = effective_mtls_ca.is_some();

    if let Some(ref ca_path) = effective_mtls_ca {
        let mode_str = if args.mtls_required { "required" } else { "optional" };
        if args.mtls_ca_path.is_some() {
            eprintln!("  mtls: enabled (client certs {}, CA: {})", mode_str, ca_path.display());
        } else {
            eprintln!("  mtls: enabled (auto-detected client-ca.pem, client certs {})", mode_str);
        }
    } else {
        eprintln!("  mtls: disabled (no client CA found)");
    }

    // Open or create RVF store
    let store = match RvfStateStore::open_or_create(&args.store_dir, args.dimension) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("FATAL: failed to open store: {e}");
            std::process::exit(1);
        }
    };
    let status = store.status();
    eprintln!("  store: {} vectors, epoch {}, dim {}", status.total_vectors, status.epoch, status.dimension);

    // Load device identity
    let device_id = read_file_or(&args.device_id_path, "00000000-0000-0000-0000-000000000000");
    let device_key_pub_raw = read_file_or(&args.device_key_path, "virtual-key");
    // SAFETY: Never expose private key material via API. Validate the loaded key.
    let device_key_pub = if device_key_pub_raw.contains("PRIVATE KEY") {
        eprintln!("  WARNING: {} contains a private key! Refusing to load — regenerate with: openssl pkey -in device-key -pubout -out device-key.pub", args.device_key_path.display());
        "ERROR: private key detected, refusing to expose. Regenerate device-key.pub".to_string()
    } else {
        device_key_pub_raw
    };
    eprintln!("  device: {}", device_id.trim());

    // Load sensor config (ADR-041)
    let sensor_config_path = if args.virtual_mode {
        args.store_dir.join("sensor-config.json")
    } else {
        PathBuf::from("/var/lib/cognitum/sensor-config.json")
    };
    let sensor_cfg = match sensor_config::SensorConfig::load(&sensor_config_path) {
        Ok(cfg) => {
            eprintln!("  sensors: loaded config from {}", sensor_config_path.display());
            cfg
        }
        Err(_) => {
            let cfg = sensor_config::SensorConfig::default_synthetic();
            eprintln!("  sensors: using default synthetic config ({} channels)", cfg.total_channels());
            // Save default config for next startup
            let _ = cfg.save(&sensor_config_path);
            cfg
        }
    };

    // Build sensor subsystem state (ADR-041)
    let sensor_state = if sensor_cfg.enabled {
        Some(sensor_api::SensorState::new(sensor_cfg))
    } else {
        None
    };

    // Build temporal coherence state (ADR-042)
    let temporal_state = {
        let config = temporal_api::TemporalConfig::default();
        if config.enabled {
            eprintln!("  temporal: enabled ({}ms slices, max {})", config.slice_window_ms, config.max_slices);
            Some(temporal_api::TemporalState::new(config))
        } else {
            None
        }
    };

    // Build overclock governor state (ADR-043)
    let overclock_state = if !args.no_overclock {
        let saved = overclock::load_silicon_profile(args.virtual_mode);
        let (silicon, dvfs) = match saved {
            Some((s, d)) => {
                eprintln!("  governor: loaded profile (max_stable={}MHz, boots={})",
                    s.max_stable_mhz, d.stable_boots);
                (Some(s), Some(d))
            }
            None => {
                eprintln!("  governor: no saved profile, starting at stock");
                (None, None)
            }
        };
        let mut governor = overclock::OverclockGovernor::new(
            overclock::GovernorConfig::default(),
            silicon,
        );
        if let Some(d) = dvfs {
            governor.dvfs_profile = d;
        }
        eprintln!("  governor: enabled (max_step={}, max_stable={}MHz)",
            governor.freq_table.max_step, governor.freq_table.max_stable_mhz);
        Some(Arc::new(overclock::OverclockState::new(governor)))
    } else {
        eprintln!("  governor: disabled (--no-overclock)");
        None
    };

    // Build cognitive container state (feature-gated)
    #[cfg(feature = "cognitive-container")]
    let cognitive_state = if !args.no_cognitive {
        let data_dir = args.store_dir.parent().unwrap_or(args.store_dir.as_path());
        let config_path = data_dir.join("cognitive-config.json");
        let cog_cfg = match cognitive::CognitiveConfig::load(&config_path) {
            Ok(cfg) => {
                eprintln!("  cognitive: loaded config from {}", config_path.display());
                cfg
            }
            Err(_) => {
                let cfg = cognitive::CognitiveConfig::default();
                eprintln!("  cognitive: using defaults ({}KB slab, tick every {})",
                    cfg.slab_size / 1024, cfg.tick_every_n_cycles);
                let _ = cfg.save(&config_path);
                cfg
            }
        };
        if cog_cfg.enabled {
            match cognitive::CognitiveState::new(cog_cfg, device_id.trim(), data_dir) {
                Ok(s) => {
                    eprintln!("  cognitive: container initialized");
                    Some(s)
                }
                Err(e) => {
                    eprintln!("  cognitive: init FAILED: {e} — continuing without");
                    None
                }
            }
        } else {
            eprintln!("  cognitive: disabled in config");
            None
        }
    } else {
        eprintln!("  cognitive: disabled (--no-cognitive)");
        None
    };

    // Collect measured boot chain (ADR-045)
    let data_dir = args.store_dir.parent().unwrap_or(args.store_dir.as_path()).to_path_buf();
    let boot_chain = measured_boot::collect_measurements(&data_dir, args.virtual_mode);
    if boot_chain.virtual_mode {
        eprintln!("  measured boot: virtual mode (agent binary only)");
    } else {
        let measured_count = boot_chain.measurements.iter().filter(|m| m.measured).count();
        let total = boot_chain.measurements.len();
        eprintln!("  measured boot: {}/{} components measured, chain={}",
            measured_count, total, &boot_chain.chain_hash[..16]);
        if !boot_chain.tamper_detected.is_empty() {
            eprintln!("  WARNING: tamper detected in: {:?}", boot_chain.tamper_detected);
        }
    }

    // Load build key for firmware signature verification (tries production + dev paths)
    let build_key = firmware_verify::load_build_key_auto();

    // Build shared state
    let state = Arc::new(DeviceState {
        store: SharedStore::new(store),
        device_id: device_id.trim().to_string(),
        device_key_pub: device_key_pub.trim().to_string(),
        start_time: Instant::now(),
        paired: AtomicBool::new({
            if args.virtual_mode {
                // Virtual mode: auto-pair for dev convenience
                eprintln!("  paired: auto-paired (virtual mode)");
                true
            } else {
                // Seed mode: only start paired if the persistent pairing file exists.
                // New installs start UNPAIRED — requires POST /pair during a pairing window.
                let paired_path = args.store_dir.parent()
                    .unwrap_or(args.store_dir.as_path())
                    .join("paired");
                let was_paired = paired_path.exists();
                if was_paired {
                    eprintln!("  paired: restored from persistent state");
                } else {
                    eprintln!("  paired: unpaired (POST /pair to pair — open window first)");
                }
                was_paired
            }
        }),
        // In virtual mode, keep pairing window permanently open for dev convenience.
        // In seed mode, window starts closed — must be opened via POST /pair/window (localhost only).
        pair_window_until: AtomicU64::new(if args.virtual_mode { u64::MAX } else { 0 }),
        last_optimize: AtomicU64::new(0),
        optimize_count: AtomicU64::new(0),
        boundary_report: std::sync::Mutex::new(None),
        boundary_recompute: AtomicBool::new(false),
        changes_since_boundary: AtomicU32::new(0),
        sensor_state,
        temporal_state,
        overclock_state,
        #[cfg(feature = "cognitive-container")]
        cognitive_state,
        data_dir: data_dir.clone(),
        rate_limiter: rate_limit::RateLimiter::new(),
        mtls_active,
        boot_measurements: std::sync::Mutex::new(Some(boot_chain)),
        discovery_state: discovery::DiscoveryState::new(),
        delta_sync_state: delta_sync::DeltaSyncState::new(device_id.trim().to_string()),
        signing_key: std::sync::Arc::new(
            shard_lease::generate_keypair_from_seed(device_id.trim().as_bytes())
                .expect("failed to derive Ed25519 signing key from device ID")
        ),
        build_key,
        clients: std::sync::RwLock::new(api::load_clients(&data_dir)),
    });

    // Log loaded client count (ADR-048)
    {
        let client_count = state.clients.read().unwrap().len();
        eprintln!("  auth: {} paired client(s) loaded", client_count);
    }

    // Load delta sync peer states from disk (ADR-040)
    delta_sync::load_peer_states(&state.delta_sync_state, &data_dir);
    {
        let peer_count = state.delta_sync_state.all_peer_states().len();
        eprintln!("  delta-sync: {} peer state(s) loaded", peer_count);
    }

    // Start boot confirmation timer (ADR-045 A/B OTA rollback).
    // After 60s of healthy operation, confirm the boot as successful
    // (clears rollback_pending in boot config).
    {
        let confirm_state = Arc::clone(&state);
        let is_virtual = args.virtual_mode;
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(60));
            if is_virtual {
                eprintln!("[boot] virtual mode — skipping boot confirmation");
                return;
            }
            let boot_cfg_path = std::path::Path::new(measured_boot::BOOT_CFG_PATH);
            match measured_boot::confirm_boot_success(boot_cfg_path) {
                Ok(true) => {
                    eprintln!("[boot] OTA confirmed — rollback_pending cleared, slot marked good");
                }
                Ok(false) => {
                    eprintln!("[boot] no rollback pending — boot already confirmed");
                }
                Err(e) => {
                    eprintln!("[boot] WARNING: failed to confirm boot: {e}");
                }
            }
            let _ = confirm_state; // prevent drop before timer fires
        });
    }

    // Shutdown flag — set by SIGTERM/SIGINT handler
    let shutdown = Arc::new(AtomicBool::new(false));

    // Register signal handler for graceful shutdown
    {
        let shutdown = Arc::clone(&shutdown);
        let state = Arc::clone(&state);
        let _ = unsafe {
            // SIGTERM (systemd stop) and SIGINT (Ctrl+C)
            register_signal_handler(move || {
                eprintln!("[shutdown] signal received, flushing store...");
                // Flush store to disk before exit
                if let Ok(mut store) = state.store.try_write() {
                    let _ = store.flush();
                    eprintln!("[shutdown] store flushed.");
                }
                shutdown.store(true, Ordering::SeqCst);
            })
        };
    }

    // Start background optimizer thread
    let opt_state = Arc::clone(&state);
    let opt_shutdown = Arc::clone(&shutdown);
    std::thread::spawn(move || optimizer_loop(opt_state, opt_shutdown));

    // Start sensor reflex loop thread (ADR-041)
    if state.sensor_state.is_some() {
        let sensor_state_ref = Arc::clone(&state);
        let sensor_shutdown = Arc::clone(&shutdown);
        std::thread::spawn(move || sensor_reflex_loop(sensor_state_ref, sensor_shutdown));
        eprintln!("  sensor reflex loop: started");
    }

    // Start mDNS peer discovery/advertising (ADR-052)
    if args.cluster {
        // Advertise loop: responds to mDNS queries on port 5353 (Linux only).
        // On non-Linux (dev build), only active discovery queries work.
        #[cfg(target_os = "linux")]
        {
            let disc_device_id = state.device_id.clone();
            let disc_port = args.port;
            let disc_state = Arc::clone(&state);
            let disc_shutdown = Arc::clone(&shutdown);
            std::thread::spawn(move || {
                discovery::advertise_loop(
                    &disc_device_id,
                    disc_port,
                    &disc_state.discovery_state,
                    &disc_state.store,
                    &disc_shutdown,
                );
            });
        }
        #[cfg(not(target_os = "linux"))]
        {
            eprintln!("  cluster: mDNS advertise loop skipped (Linux only)");
        }
        eprintln!("  cluster: mDNS discovery enabled (service: _cognitum._tcp.local)");

        // Auto-sync loop: periodically checks for new peers and pulls delta.
        let sync_state = Arc::clone(&state);
        let sync_shutdown = Arc::clone(&shutdown);
        std::thread::spawn(move || {
            cluster_sync_loop(sync_state, sync_shutdown);
        });
        eprintln!("  cluster: auto-sync enabled (checks every 60s)");
    }

    // SECURITY: QUIC-lite UDP fast-path disabled (Security Audit 2026-02-24, NET-001/002/003).
    // The HMAC key is derived from the public TLS certificate (not a secret), falls back to
    // all-zeros on cert load failure, and the UDP path bypasses rate limiting and mTLS.
    // Re-enable only after fixing: derive key from private key, enforce rate limiting, add replay protection.
    #[cfg(feature = "quic-udp")]
    {
        let hmac_key = quic_lite::derive_hmac_key(&args.cert_path);
        let udp_state = Arc::clone(&state);
        let udp_shutdown = Arc::clone(&shutdown);
        let udp_bind = args.bind.clone();
        let udp_port = args.port;
        std::thread::spawn(move || {
            quic_lite::run_udp_fast_path(&udp_bind, udp_port, udp_state, hmac_key, udp_shutdown);
        });
    }

    // Bind TCP listener (main — HTTPS or HTTP depending on TLS config)
    let addr = format!("{}:{}", args.bind, args.port);
    let listener = match TcpListener::bind(&addr) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("FATAL: bind {addr}: {e}");
            std::process::exit(1);
        }
    };
    listener.set_nonblocking(false).ok();
    eprintln!("  listening on {addr}");

    // ── HTTP companion listener on USB interface ────────────────────
    // Serves plain HTTP on 169.254.42.1:80 so USB drive HTML can
    // auto-detect the Seed without self-signed certificate warnings.
    // Only starts when TLS is active (no point in two HTTP listeners).
    let http_port: u16 = 80;
    let usb_http_addr = format!("169.254.42.1:{http_port}");
    if !args.no_tls && !args.virtual_mode {
        let http_state = Arc::clone(&state);
        let http_shutdown = Arc::clone(&shutdown);
        let http_sem = Arc::new(Semaphore::new(8)); // lighter limit for HTTP
        let http_addr_copy = usb_http_addr.clone();
        match TcpListener::bind(&usb_http_addr) {
            Ok(http_listener) => {
                eprintln!("  listening on {usb_http_addr} (HTTP, USB auto-detect)");
                std::thread::spawn(move || {
                    for stream in http_listener.incoming() {
                        if http_shutdown.load(Ordering::Relaxed) { break; }
                        let stream = match stream {
                            Ok(s) => s,
                            Err(_) => continue,
                        };
                        let permit = Arc::clone(&http_sem);
                        if !permit.try_acquire() {
                            let _ = http::Response::error(503, "busy")
                                .write_to_close(&mut &stream);
                            continue;
                        }
                        let st = Arc::clone(&http_state);
                        std::thread::spawn(move || {
                            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                let _ = handle_connection(stream, &st, None);
                            }));
                            permit.release();
                        });
                    }
                });
            }
            Err(e) => {
                eprintln!("  http: could not bind {http_addr_copy}: {e} (USB HTTP disabled)");
            }
        }
    }

    // ── MCP Streamable HTTP listener (ADR-047) ───────────────────────
    let mcp_server = Arc::new(mcp::McpServer::new(Arc::clone(&state)));
    let mcp_port = mcp_transport::MCP_DEFAULT_PORT;
    let mcp_handler: Arc<dyn mcp_transport::McpHandler> = Arc::clone(&mcp_server) as Arc<dyn mcp_transport::McpHandler>;
    let mcp_shutdown = Arc::clone(&shutdown);
    // MCP always binds to localhost — prevents unencrypted WiFi exposure (NET-004/005).
    // MCP is plain HTTP (no TLS), so it must not be reachable from the network.
    // Clients access MCP via SSH tunnel or from the Pi itself.
    match mcp_transport::start_mcp_http_listener(
        &args.bind,
        mcp_port,
        mcp_handler,
        mcp_shutdown,
        true,  // always localhost_only — MCP has no TLS
    ) {
        Ok(()) => {}
        Err(e) => {
            eprintln!("  mcp: could not bind port {mcp_port}: {e} (MCP HTTP disabled)");
        }
    }

    eprintln!("  ready.");

    // TLS config (optional, with mTLS support)
    // Uses effective_mtls_ca which merges --mtls-ca flag with auto-detection.
    let tls_config = if !args.no_tls {
        if let Some(ref ca_path) = effective_mtls_ca {
            // mTLS mode: verify client certificates against the CA
            let mode = if args.mtls_required {
                mtls::ClientCertMode::Required
            } else {
                mtls::ClientCertMode::Optional
            };
            match mtls::build_tls_config_mtls(&args.cert_path, &args.key_path, ca_path, mode) {
                Ok(cfg) => {
                    eprintln!("  tls: mTLS config loaded (client cert {})",
                        if args.mtls_required { "required" } else { "optional" });
                    Some(Arc::new(cfg))
                }
                Err(e) => {
                    eprintln!("WARNING: mTLS setup failed ({e}), falling back to standard TLS");
                    match load_tls_config(&args.cert_path, &args.key_path) {
                        Ok(cfg) => Some(Arc::new(cfg)),
                        Err(e2) => {
                            eprintln!("WARNING: TLS setup also failed ({e2}), falling back to plain HTTP");
                            None
                        }
                    }
                }
            }
        } else {
            // Standard TLS without client cert verification
            match load_tls_config(&args.cert_path, &args.key_path) {
                Ok(cfg) => Some(Arc::new(cfg)),
                Err(e) => {
                    eprintln!("WARNING: TLS setup failed ({e}), falling back to plain HTTP");
                    None
                }
            }
        }
    } else {
        None
    };

    // Install seccomp-BPF syscall filter (defense in depth).
    // Done after bind/TLS setup so all initial file descriptors are open.
    // Filter denies execve, ptrace, mount, etc. — disallowed syscalls get EPERM.
    match seccomp::install_seccomp_filter() {
        Ok(()) => {
            let n = seccomp::allowlist_count();
            eprintln!("  seccomp: installed ({n} syscalls allowed, deny=EPERM)");
        }
        Err(e) => {
            eprintln!("  seccomp: filter not installed: {e} (continuing without sandbox)");
        }
    }

    // Connection semaphore — limits concurrent handler threads
    let semaphore = Arc::new(Semaphore::new(MAX_CONNECTIONS));

    // Accept connections
    // Use a short SO_TIMEOUT so we can periodically check the shutdown flag
    listener.set_nonblocking(false).ok();
    // On Unix this uses SO_RCVTIMEO; on Windows it's roughly equivalent
    // We'll just accept blocking and rely on the signal handler to exit
    for stream in listener.incoming() {
        if shutdown.load(Ordering::Relaxed) {
            eprintln!("[shutdown] accept loop exiting");
            break;
        }

        let stream = match stream {
            Ok(s) => s,
            Err(e) => {
                if shutdown.load(Ordering::Relaxed) { break; }
                eprintln!("accept error: {e}");
                continue;
            }
        };

        // Acquire semaphore slot (blocks if at MAX_CONNECTIONS)
        let permit = Arc::clone(&semaphore);
        if !permit.try_acquire() {
            // At capacity — reject with 503
            let _ = http::Response::error(503, "too many connections")
                .write_to_close(&mut &stream);
            continue;
        }

        let state = Arc::clone(&state);
        let tls_config = tls_config.clone();

        std::thread::spawn(move || {
            // Catch panics so a handler crash doesn't poison the mutex
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if let Err(_e) = handle_connection(stream, &state, tls_config.as_deref()) {
                    // Connection errors are normal (client disconnect, TLS handshake fail)
                }
            }));
            permit.release();
        });
    }

    // Graceful shutdown: flush store one final time
    eprintln!("[shutdown] final store flush...");
    {
        let mut store = state.store.write();
        let _ = store.flush();
    }

    // Persist delta sync peer states (ADR-040)
    delta_sync::save_peer_states(&state.delta_sync_state, &data_dir);
    eprintln!("[shutdown] delta-sync peer states saved.");

    eprintln!("[shutdown] done.");
}

// ── Rate-limited dispatch ────────────────────────────────────────────

/// Apply rate limiting, dispatch the request, and track auth failures.
fn rate_limit_dispatch(
    req: &http::Request,
    peer_addr: &Option<String>,
    state: &DeviceState,
) -> http::Response {
    if let Some(ref addr) = peer_addr {
        let ip = rate_limit::extract_ip(addr);
        // mTLS-authenticated clients get the same rate limit tier as paired clients
        let is_paired = state.is_authorized(req);

        // Rate limit check
        match state.rate_limiter.check(ip, is_paired) {
            rate_limit::RateCheck::Limited { retry_after_us } => {
                let secs = (retry_after_us / 1_000_000) + 1;
                let mut resp = http::Response::error(429, &format!("rate limited — retry after {secs}s"));
                resp.extra_headers.push(("Retry-After".to_string(), secs.to_string()));
                return resp;
            }
            rate_limit::RateCheck::Blocked { blocked_secs } => {
                let mut resp = http::Response::error(403, &format!("blocked for {blocked_secs}s due to auth failures"));
                resp.extra_headers.push(("Retry-After".to_string(), blocked_secs.to_string()));
                return resp;
            }
            rate_limit::RateCheck::Allowed => {}
        }

        // Dispatch
        let resp = api::dispatch(req, state);

        // Track auth failures/successes for adaptive blocking.
        // Only count actual auth failures (missing/invalid token), not
        // business-logic 403s (pairing window closed, max clients, etc.).
        if resp.status == 403 {
            let body_str = String::from_utf8_lossy(&resp.body);
            let is_auth = body_str.contains("Not authorized")
                || body_str.contains("pairing required")
                || body_str.contains("Bearer token required");
            if is_auth {
                state.rate_limiter.record_auth_failure(ip);
            }
        } else if resp.status == 200 {
            state.rate_limiter.record_auth_success(ip);
        }

        resp
    } else {
        api::dispatch(req, state)
    }
}

// ── Connection handler ───────────────────────────────────────────────

fn handle_connection(
    stream: std::net::TcpStream,
    state: &DeviceState,
    tls_config: Option<&ServerConfig>,
) -> Result<(), Box<dyn std::error::Error>> {
    let peer_addr = stream.peer_addr().ok().map(|a| a.to_string());
    stream.set_read_timeout(Some(std::time::Duration::from_secs(30)))?;
    stream.set_write_timeout(Some(std::time::Duration::from_secs(30)))?;

    // Keep-alive timeout: how long we wait for the next request on an idle
    // connection. Short to avoid holding threads on abandoned sockets.
    let keepalive_timeout = std::time::Duration::from_secs(15);

    if let Some(config) = tls_config {
        let conn = rustls::ServerConnection::new(Arc::new(config.clone()))?;
        let mut tls_stream = rustls::StreamOwned::new(conn, stream);

        // Extract mTLS client CN once after the TLS handshake completes.
        // The first read triggers the handshake; we extract CN after that.
        let mut client_cn: Option<String> = None;
        let mut cn_extracted = false;

        // Keep-alive loop: reuse TLS connection for multiple requests.
        // This eliminates the ~60ms TLS handshake on subsequent requests.
        loop {
            let mut buf = Vec::new();
            let mut tmp = [0u8; 8192];
            loop {
                match tls_stream.read(&mut tmp) {
                    Ok(0) => return Ok(()), // Client closed
                    Ok(n) => {
                        buf.extend_from_slice(&tmp[..n]);

                        // After first successful read, the TLS handshake is complete.
                        // Extract client certificate CN for mTLS auth.
                        if !cn_extracted {
                            cn_extracted = true;
                            client_cn = mtls::extract_client_cn(&tls_stream.conn);
                            if let Some(ref cn) = client_cn {
                                eprintln!("[mtls] client cert CN={:?} from {:?}", cn, peer_addr);
                            }
                        }

                        if request_complete(&buf) { break; }
                        if buf.len() > 65_536 { break; } // 64 KB consistent with http.rs
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut => return Ok(()),
                    Err(_) => return Ok(()),
                }
            }

            match http::parse_request(&mut buf.as_slice()) {
                Some(mut req) => {
                    req.peer_addr = peer_addr.clone();
                    req.client_cn = client_cn.clone();
                    let keep_alive = http::wants_keep_alive(&req);

                    // Rate limit check + dispatch + auth failure tracking
                    let resp = rate_limit_dispatch(&req, &peer_addr, state);

                    if keep_alive {
                        resp.write_to(&mut tls_stream)?;
                        // Tighten read timeout for next request on kept-alive conn
                        tls_stream.sock.set_read_timeout(Some(keepalive_timeout))?;
                    } else {
                        resp.write_to_close(&mut tls_stream)?;
                        return Ok(());
                    }
                }
                None => return Ok(()),
            }
        }
    } else {
        // Plain HTTP — also supports keep-alive
        let mut stream_rw = stream;
        loop {
            match http::parse_request(&mut (&stream_rw as &std::net::TcpStream)) {
                Some(mut req) => {
                    req.peer_addr = peer_addr.clone();
                    let keep_alive = http::wants_keep_alive(&req);

                    // Rate limit check + dispatch + auth failure tracking
                    let resp = rate_limit_dispatch(&req, &peer_addr, state);

                    if keep_alive {
                        resp.write_to(&mut stream_rw)?;
                        stream_rw.set_read_timeout(Some(keepalive_timeout))?;
                    } else {
                        resp.write_to_close(&mut stream_rw)?;
                        return Ok(());
                    }
                }
                None => return Ok(()),
            }
        }
    }
}

/// Check if the buffer contains a complete HTTP request.
fn request_complete(buf: &[u8]) -> bool {
    if let Some(header_end) = find_header_end(buf) {
        let headers = &buf[..header_end];
        let headers_str = String::from_utf8_lossy(headers);
        if let Some(cl_line) = headers_str.lines().find(|l| l.to_lowercase().starts_with("content-length:")) {
            if let Some(len_str) = cl_line.split(':').nth(1) {
                if let Ok(len) = len_str.trim().parse::<usize>() {
                    return buf.len() >= header_end + 4 + len;
                }
            }
        }
        // No Content-Length — headers-only request (GET)
        true
    } else {
        false
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

// ── TLS ──────────────────────────────────────────────────────────────

fn load_tls_config(cert_path: &PathBuf, key_path: &PathBuf) -> Result<ServerConfig, String> {
    let cert_data = std::fs::read(cert_path)
        .map_err(|e| format!("read cert {}: {e}", cert_path.display()))?;
    let key_data = std::fs::read(key_path)
        .map_err(|e| format!("read key {}: {e}", key_path.display()))?;

    let certs: Vec<rustls::pki_types::CertificateDer<'static>> =
        rustls_pemfile::certs(&mut cert_data.as_slice())
            .filter_map(|r| r.ok())
            .collect();

    if certs.is_empty() {
        return Err("no certificates found in PEM file".into());
    }

    let key = rustls_pemfile::private_key(&mut key_data.as_slice())
        .map_err(|e| format!("parse key: {e}"))?
        .ok_or("no private key found in PEM file")?;

    let config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key.into())
        .map_err(|e| format!("TLS config: {e}"))?;

    Ok(config)
}

// ── Background optimizer ─────────────────────────────────────────────

/// Minimum change count before event-gated boundary recompute triggers.
/// Small threshold keeps structural awareness fresh without wasting cycles.
const BOUNDARY_CHANGE_THRESHOLD: u32 = 50;

fn optimizer_loop(state: Arc<DeviceState>, shutdown: Arc<AtomicBool>) {
    let compaction_interval = std::time::Duration::from_secs(3600);
    let compaction_threshold = 0.2;
    let mut compact_elapsed = std::time::Duration::ZERO;
    let mut knn_built = false;
    let mut temporal_slices_pushed: u64 = 0;

    // Governor tick interval: 1 Hz (10 ticks per 10-second optimizer cycle)
    let has_governor = state.overclock_state.is_some();

    loop {
        // ── Governor-aware sleep: 10x 1-second ticks instead of 1x 10-second sleep ──
        for _tick in 0..10 {
            std::thread::sleep(std::time::Duration::from_secs(1));
            if shutdown.load(Ordering::Relaxed) { return; }

            // Governor tick (1 Hz)
            if has_governor {
                if let Some(ref oc) = state.overclock_state {
                    let mut gov = oc.governor.lock().unwrap_or_else(|p| p.into_inner());
                    gov.demand = overclock::assess_structural_demand(&state);
                    gov.tick();
                }
            }
        }

        // ── kNN graph: build incrementally, yielding lock between batches ──
        if !knn_built {
            let n = state.store.read().status().total_vectors as usize;
            if n > 0 {
                eprintln!("[optimizer] building kNN graph for {} vectors (batched)...", n);
                let start = std::time::Instant::now();
                // Reset graph
                { state.store.write().knn = crate::knn::KnnGraph::new(); }

                // Build in batches of 512 — release write lock between batches
                // so queries can proceed during startup kNN construction.
                const KNN_BUILD_BATCH: usize = 512;
                let mut built = 0;
                let mut slot = 0;
                while slot < n {
                    if shutdown.load(Ordering::Relaxed) { return; }
                    let batch_end = (slot + KNN_BUILD_BATCH).min(n);
                    {
                        let mut store = state.store.write();
                        for s in slot..batch_end {
                            if store.is_live(s) {
                                store.knn_add_slot_public(s);
                                built += 1;
                            }
                        }
                    }
                    // Yield to let queries through
                    slot = batch_end;
                    if slot < n {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                }
                let ms = start.elapsed().as_millis();
                eprintln!("[optimizer] kNN graph built in {}ms ({} nodes, k={})", ms, built, knn::K);
                knn_built = true;

                // Auto-trigger first boundary analysis
                state.boundary_recompute.store(true, Ordering::Relaxed);
            }
        }

        // ── Boundary sensor: event-gated ────────────────────────────
        // Recompute only when:
        //   (a) explicit request (POST /boundary/recompute), OR
        //   (b) enough ingest/delete events have accumulated
        let explicit = state.boundary_recompute.swap(false, Ordering::Relaxed);
        let changes = state.changes_since_boundary.load(Ordering::Relaxed);
        if explicit || changes >= BOUNDARY_CHANGE_THRESHOLD {
            state.changes_since_boundary.store(0, Ordering::Relaxed);
            run_boundary_analysis(&state);
        }

        // ── Temporal coherence: collect slice (ADR-042) ────────────
        if let Some(ref temporal_state) = state.temporal_state {
            let config = temporal_state.config.lock().unwrap_or_else(|p| p.into_inner()).clone();
            if config.enabled && knn_built {
                let store = state.store.read();
                let n = store.knn.len();
                if n >= 4 {
                    let epoch = store.epoch();
                    temporal_slices_pushed += 1;
                    let now_us = sensor::now_us();

                    // Build a TimeSlice from recently-ingested vectors.
                    // Group by epoch range: each slice covers epochs_per_slice epochs.
                    // Use the current epoch as the slice's end epoch.
                    let eps = config.epochs_per_slice.max(1);
                    let slice_start_epoch = epoch.saturating_sub(eps);
                    let live_slots = store.live_slots();

                    // Collect slots whose IDs fall in the current epoch range.
                    // Vector IDs are monotonically increasing, so we use the
                    // epoch-aligned ID window as a proxy for temporal grouping.
                    let slice_slots: Vec<usize> = live_slots.iter()
                        .filter(|&&slot| {
                            let id = store.slot_to_id(slot);
                            id >= slice_start_epoch as u64 && id < epoch as u64 + 1
                        })
                        .copied()
                        .collect();

                    let time_slice = temporal::TimeSlice {
                        index: temporal_slices_pushed as u32,
                        mono_start_us: now_us.saturating_sub(config.slice_window_ms * 1000),
                        mono_end_us: now_us,
                        wall_start_us: now_us.saturating_sub(config.slice_window_ms * 1000),
                        wall_end_us: now_us,
                        start_epoch: slice_start_epoch,
                        end_epoch: epoch,
                        slots: slice_slots,
                    };

                    // Push slice into the real TemporalWindow
                    let mut window = temporal_state.window.lock().unwrap_or_else(|p| p.into_inner());

                    // Lazily initialize the real temporal window
                    if window.real_window.is_none() {
                        let real_config = temporal::TemporalConfig {
                            enabled: config.enabled,
                            slice_mode: temporal::SliceMode::FixedWindow { window_ms: config.slice_window_ms },
                            max_slices: config.max_slices,
                            recompute_threshold: config.recompute_threshold,
                            alpha: config.alpha,
                            tau: config.tau,
                            k_temporal: config.k_temporal as usize,
                            sim_gate: config.sim_gate,
                            phase_confidence_threshold: config.phase_confidence_threshold,
                            persistence_threshold: config.persistence_threshold,
                            cold_start_min_slices: config.cold_start_min_slices,
                            max_hot_nodes: config.max_hot_nodes,
                            compute_budget_ms: 1000,
                        };
                        window.real_window = Some(temporal::TemporalWindow::new(real_config));
                        eprintln!("[temporal] real TemporalWindow initialized (max_slices={}, k_temporal={})",
                            config.max_slices, config.k_temporal);
                    }

                    // Push the slice — the real window handles graph construction,
                    // prefix-accumulation profiles, and phase boundary detection
                    // internally via recompute_profile() after recompute_threshold slices.
                    if let Some(ref mut rw) = window.real_window {
                        rw.push_slice(time_slice, &store);
                    }
                    window.slice_count = window.real_window.as_ref()
                        .map(|rw| rw.graph().node_count().min(config.max_slices))
                        .unwrap_or(0);

                    // If the real window produced a profile, also push it to
                    // the history ring buffer for the /profile/history endpoint.
                    if let Some(ref rw) = window.real_window {
                        if let Some(real_profile) = rw.profile() {
                            // Only push if this is a new profile (check compute_ms or slice_count)
                            let history_len = {
                                let h = temporal_state.profile_history.lock().unwrap_or_else(|p| p.into_inner());
                                h.len()
                            };
                            let should_push = if history_len == 0 { true } else {
                                let last = temporal_state.profile_history.lock().unwrap_or_else(|p| p.into_inner());
                                last.last().map(|l| l.slice_count != real_profile.slice_count || l.compute_ms != real_profile.compute_ms).unwrap_or(true)
                            };
                            if should_push {
                                // Convert and push
                                let api_profile = temporal_api::CoherenceProfile {
                                    fragility_profile: real_profile.fragility_profile.clone(),
                                    slice_indices: real_profile.slice_indices.clone(),
                                    mono_timestamps_us: real_profile.mono_timestamps_us.clone(),
                                    wall_timestamps_us: real_profile.wall_timestamps_us.clone(),
                                    phase_boundaries: real_profile.phase_boundaries.iter().map(|b| temporal_api::PhaseBoundary {
                                        slice_index: b.slice_index,
                                        mono_timestamp_us: b.mono_timestamp_us,
                                        wall_timestamp_us: b.wall_timestamp_us,
                                        fragility: b.fragility,
                                        delta_fragility: b.delta_fragility,
                                        partition_before_count: b.partition_before_count,
                                        partition_after_count: b.partition_after_count,
                                        confidence: b.confidence,
                                        persistence_count: b.persistence_count,
                                    }).collect(),
                                    pending_boundaries: real_profile.pending_boundaries.iter().map(|b| temporal_api::PhaseBoundary {
                                        slice_index: b.slice_index,
                                        mono_timestamp_us: b.mono_timestamp_us,
                                        wall_timestamp_us: b.wall_timestamp_us,
                                        fragility: b.fragility,
                                        delta_fragility: b.delta_fragility,
                                        partition_before_count: b.partition_before_count,
                                        partition_after_count: b.partition_after_count,
                                        confidence: b.confidence,
                                        persistence_count: b.persistence_count,
                                    }).collect(),
                                    temporal_coherence: real_profile.temporal_coherence,
                                    coherence_trend: real_profile.coherence_trend,
                                    global_rupture: real_profile.global_rupture.as_ref().map(|r| temporal_api::GlobalRupture {
                                        cut_value: r.cut_value,
                                        fragility: r.fragility,
                                        partition_size: r.partition_size,
                                        compute_ms: r.compute_ms,
                                    }),
                                    slice_count: real_profile.slice_count,
                                    is_partial: real_profile.is_partial,
                                    compute_ms: real_profile.compute_ms,
                                    epoch_range: real_profile.epoch_range,
                                };
                                drop(window);
                                // Feed phase boundaries into governor's temporal coherence tracker
                                if let Some(ref oc) = state.overclock_state {
                                    let boundaries: Vec<u32> = api_profile.phase_boundaries.iter()
                                        .map(|b| b.slice_index as u32)
                                        .collect();
                                    let mut gov = oc.governor.lock().unwrap_or_else(|p| p.into_inner());
                                    gov.update_temporal_boundaries(&boundaries);
                                }
                                temporal_state.push_profile(api_profile);
                            } else {
                                drop(window);
                            }
                        } else {
                            drop(window);
                        }

                        // Compute temporal orphans using the real temporal graph
                        {
                            let w = temporal_state.window.lock().unwrap_or_else(|p| p.into_inner());
                            if let Some(ref rw) = w.real_window {
                                let window_slots = rw.window_slots();
                                let orphan_threshold = config.orphan_threshold;
                                let orphan_slots = temporal::detect_temporal_orphans(
                                    &live_slots,
                                    rw.graph(),
                                    &window_slots,
                                    orphan_threshold,
                                );
                                let orphan_ids: Vec<u64> = orphan_slots.iter()
                                    .map(|&slot| store.slot_to_id(slot))
                                    .collect();
                                let mut cached = temporal_state.cached_orphans
                                    .lock().unwrap_or_else(|p| p.into_inner());
                                *cached = orphan_ids;
                            }
                        }
                    } else {
                        drop(window);
                    }

                    // Periodic logging
                    if temporal_slices_pushed % 50 == 0 {
                        let profile = temporal_state.latest_profile();
                        let orphan_count = temporal_state.cached_orphans
                            .lock().unwrap_or_else(|p| p.into_inner()).len();
                        if let Some(ref p) = profile {
                            eprintln!("[temporal] slice #{}: coherence={:.3}, trend={:.4}, phases={}, pending={}, orphans={}, {}ms",
                                temporal_slices_pushed,
                                p.temporal_coherence, p.coherence_trend,
                                p.phase_boundaries.len(), p.pending_boundaries.len(),
                                orphan_count, p.compute_ms);
                        } else {
                            eprintln!("[temporal] slice #{}: no profile yet, orphans={}",
                                temporal_slices_pushed, orphan_count);
                        }
                    }

                    drop(store);
                }
            }
        }

        // ── Cognitive container tick (feature-gated) ────────────────
        #[cfg(feature = "cognitive-container")]
        {
            if let Some(ref cog) = state.cognitive_state {
                if let Some(result) = cog.maybe_tick() {
                    match result {
                        Ok(tick) => {
                            // Bridge witness chains: store cognitive receipt hash as
                            // metadata on a sentinel RVF entry, linking the two chains.
                            if let Some(ref receipt_hash_hex) = Some(&tick.receipt_hash) {
                                let meta = vec![
                                    crate::rvf_bridge::MetadataEntry {
                                        field_id: 255, // sentinel field for cognitive receipt
                                        value: crate::rvf_bridge::MetadataValue::String(
                                            format!("cognitive:epoch={},hash={}", tick.epoch, receipt_hash_hex)
                                        ),
                                    },
                                ];
                                let dim = state.store.read().dimension() as usize;
                                let sentinel_vec = vec![0.0f32; dim];
                                let mut store = state.store.write();
                                // ADR-049: proof-gated cognitive sentinel ingest
                                if let Ok((pid, att)) = crate::verified::verified_dim_check(dim as u32, &sentinel_vec) {
                                    let _ = store.store_pattern_content_hash_verified(&sentinel_vec, meta, pid, &att);
                                }
                            }

                            eprintln!("[cognitive] tick: epoch={}, decision={}, {}us",
                                tick.epoch, tick.decision, tick.tick_time_us);
                        }
                        Err(e) => eprintln!("[cognitive] tick error: {e}"),
                    }
                }
            }
        }

        // ── Compaction: periodic ────────────────────────────────────
        compact_elapsed += std::time::Duration::from_secs(10);
        if compact_elapsed < compaction_interval { continue; }
        compact_elapsed = std::time::Duration::ZERO;

        let should_compact = {
            let store = state.store.read();
            store.status().dead_space_ratio > compaction_threshold
        };

        if should_compact {
            let mut store = state.store.write();
            match store.compact() {
                Ok(result) => {
                    state.last_optimize.store(rvf_bridge::now_secs(), Ordering::Relaxed);
                    state.optimize_count.fetch_add(1, Ordering::Relaxed);
                    eprintln!(
                        "[optimizer] compacted: reclaimed {} bytes, {} live vectors, epoch {}",
                        result.reclaimed_bytes, result.vectors_compacted, result.epoch
                    );
                    // Rebuild kNN after compaction (slots changed)
                    knn_built = false;
                }
                Err(e) => eprintln!("[optimizer] compaction failed: {e}"),
            }
        }
    }
}

/// Switch CPU governor to `performance` for compute burst, then back to `powersave`.
/// Only effective on Linux (Pi Zero 2 W). No-op on other platforms.
fn set_cpu_governor(governor: &str) {
    #[cfg(target_os = "linux")]
    {
        // Try each CPU core — Pi Zero 2 W has 4 cores
        for cpu in 0..4 {
            let path = format!("/sys/devices/system/cpu/cpu{cpu}/cpufreq/scaling_governor");
            let _ = std::fs::write(&path, governor);
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = governor; // suppress unused warning on Windows/Mac
    }
}

/// Run boundary analysis on the hot subgraph.
///
/// Implements three optimizations from ADR-039:
/// 1. Performance governor spiking — boost CPU during compute only
/// 2. Deterministic checksum guard — SHA-256 on witness head pre/post, fail closed on mismatch
/// 3. Event-gated invocation — caller only runs this when change threshold is met
fn run_boundary_analysis(state: &DeviceState) {
    // Flush pending kNN insertions and rebuild deterministic hot set (needs write lock)
    {
        let mut store = state.store.write();
        store.flush_knn_pending();
        store.rebuild_hot_set();
    }

    let store = state.store.read();
    let n = store.knn.len();
    if n < 4 {
        eprintln!("[boundary] too few nodes ({}) for analysis", n);
        return;
    }

    // ── Checksum guard: snapshot witness head before compute ─────
    let witness_pre = store.witness_head();

    // Extract hot subgraph from deterministic hot set
    let seeds: Vec<usize> = if store.hot_slots.is_empty() {
        // No hot slots yet — use first N live slots
        (0..n.min(boundary::MAX_SUBGRAPH_NODES))
            .filter(|&s| store.is_live(s))
            .collect()
    } else {
        store.hot_slots.clone()
    };

    let subgraph = store.knn.extract_subgraph(
        &seeds,
        boundary::MAX_SUBGRAPH_NODES,
        &|slot| store.is_live(slot),
    );

    let epoch = store.epoch();
    // Release read lock before computation
    drop(store);

    eprintln!("[boundary] analyzing {} nodes, {} edges...",
        subgraph.slots.len(), subgraph.edges.len());

    // ── Governor spike: boost CPU for compute window ─────────────
    // If overclock governor is active, it already manages frequency;
    // otherwise fall back to legacy set_cpu_governor() toggle.
    let has_governor = state.overclock_state.is_some();
    if !has_governor {
        set_cpu_governor("performance");
    }

    let store_ref = state.store.read();
    let result = boundary::compute_boundary(
        &subgraph,
        &|slot| store_ref.slot_to_id(slot),
        epoch,
    );

    // ── Governor restore: back to powersave ──────────────────────
    if !has_governor {
        set_cpu_governor("powersave");
    }

    // ── Checksum guard: verify witness head unchanged ────────────
    let witness_post = store_ref.witness_head();
    if witness_pre != witness_post {
        eprintln!("[boundary] CHECKSUM MISMATCH: witness head changed during compute — discarding result (silent corruption?)");
        return;
    }

    match result {
        Ok(mut report) => {
            // ── Affinity scan: cluster the zeros ─────────────────
            // Thresholds: orphan < 0.1 sim (13/127), boundary < 0.5 sim (64/127)
            let affinity = store_ref.knn.scan_affinity(
                &|slot| store_ref.is_live(slot),
                13,  // ~0.10 similarity — below this is structurally orphaned
                64,  // ~0.50 similarity — below this is weakly attached
            );
            report.orphan_ids = affinity.orphans.iter()
                .map(|&s| store_ref.slot_to_id(s as usize))
                .collect();
            report.boundary_ids = affinity.boundary.iter()
                .map(|&s| store_ref.slot_to_id(s as usize))
                .collect();
            report.mean_affinity = affinity.mean_max_sim;

            eprintln!(
                "[boundary] cut={:.4}, fragility={:.3}, edges={}, orphans={}, boundary={}, mean_affinity={:.3}, {}ms",
                report.cut_value, report.fragility,
                report.boundary_edge_count,
                report.orphan_ids.len(),
                report.boundary_ids.len(),
                report.mean_affinity,
                report.compute_ms,
            );
            // Populate temporal coherence fields for federated exchange (ADR-042)
            if let Some(ref temporal_state) = state.temporal_state {
                if let Some(profile) = temporal_state.latest_profile() {
                    report.temporal_coherence = Some(profile.temporal_coherence);
                    report.coherence_trend = Some(profile.coherence_trend);
                    report.phase_boundary_count = Some(profile.phase_boundaries.len());
                    report.latest_phase_confidence = profile.phase_boundaries.last()
                        .map(|b| b.confidence);
                }
            }

            drop(store_ref);
            let mut br = state.boundary_report.lock().unwrap_or_else(|p| p.into_inner());
            *br = Some(report);
        }
        Err(e) => {
            eprintln!("[boundary] analysis skipped: {e}");
        }
    }
}

// ── Sensor reflex loop (ADR-041) ─────────────────────────────────────

/// Background thread: reads synthetic sensors, extracts features, embeds,
/// checks drift, evaluates reflex rules, updates SensorState for API.
/// Runs at configured reflex_hz (default 10 Hz = 100ms windows).
fn sensor_reflex_loop(state: Arc<DeviceState>, shutdown: Arc<AtomicBool>) {
    let sensor_state = match &state.sensor_state {
        Some(s) => s,
        None => return,
    };

    // Read config snapshot
    let config = sensor_state.config.lock().unwrap_or_else(|p| p.into_inner()).clone();
    let interval = std::time::Duration::from_millis(1000 / config.reflex_hz.max(1) as u64);
    let channel_count = config.total_channels();

    if channel_count == 0 {
        eprintln!("[sensor] no channels configured, reflex loop idle");
        return;
    }

    // Initialize synthetic sensor drivers
    let mut synthetic = drivers::synthetic::SyntheticDriver::new(
        drivers::synthetic::SyntheticScenario::Stable,
    );
    let _ = sensor::SensorDriver::init(&mut synthetic);

    // Use actual driver channel count (synthetic has 6 channels, config may say 10)
    let channel_count = sensor::SensorDriver::channel_count(&synthetic) as usize;

    // Initialize embedding pipeline
    let window_size = (config.window_ms as usize * config.reflex_hz as usize) / 1000;
    let window_size = window_size.max(10);
    let mut window_buf = embedding::SensorWindowBuffer::new(
        channel_count,
        window_size,
        config.window_overlap,
    );
    let mut normalizer = embedding::EmaNormalizer::new(
        channel_count,
        config.normalization.ema_alpha,
        config.normalization.warmup_samples,
        vec![None; channel_count], // No physical bounds for synthetic
    );

    // Initialize projection
    let device_seed = {
        use sha2::{Sha256, Digest};
        let hash = Sha256::digest(state.device_id.as_bytes());
        u64::from_le_bytes(hash[..8].try_into().unwrap())
    };

    // Initialize drift detectors
    let mut drift_bank = drift::DriftDetectorBank::new(
        channel_count,
        config.drift.page_hinkley_lambda,
        config.drift.page_hinkley_delta,
        config.drift.adwin_confidence,
        256, // max ADWIN buckets
        device_seed,
        config.drift.reservoir_spectral_radius,
        config.drift.reservoir_rls_lambda,
    );

    // Initialize HD baseline
    let hd_proj = projection::HdProjection::from_seed(device_seed, channel_count * 5);
    let mut hd_baseline = projection::HdBaseline::new(config.hd_gate_threshold);

    // Initialize entropy monitors (anti-spoofing)
    let mut entropy_monitors: Vec<sensor::ChannelEntropyMonitor> = (0..channel_count)
        .map(|_| sensor::ChannelEntropyMonitor::new(
            config.anti_spoofing.min_entropy_bits,
            config.anti_spoofing.streak_threshold,
        ))
        .collect();

    let mut loop_count: u64 = 0;
    let mut last_fragility_log: u64 = 0;

    eprintln!("[sensor] reflex loop running: {} channels, {}Hz, {}ms window",
        channel_count, config.reflex_hz, config.window_ms);

    loop {
        if shutdown.load(Ordering::Relaxed) { break; }
        let window_start = Instant::now();
        loop_count += 1;

        // 0. SAFETY-FIRST: check critical fragility BEFORE processing (Rev 2)
        //    Only log once per 100 loops (~10s at 10Hz) to avoid log spam.
        {
            let br = state.boundary_report.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(ref report) = *br {
                let fragility = report.fragility as f32;
                if fragility < 0.2 && loop_count - last_fragility_log >= 100 {
                    eprintln!("[sensor] CRITICAL fragility {:.3} — safety-first reflex", fragility);
                    last_fragility_log = loop_count;
                }
            }
        }

        // 1. Read sensors
        let samples = match sensor::SensorDriver::read(&mut synthetic) {
            Ok(s) => s,
            Err(_) => {
                sensor_state.sensor_healthy.store(false, Ordering::Relaxed);
                std::thread::sleep(interval);
                continue;
            }
        };
        sensor_state.sensor_healthy.store(true, Ordering::Relaxed);

        // Update latest readings
        {
            let mut readings = sensor_state.latest_readings.lock().unwrap_or_else(|p| p.into_inner());
            readings.clear();
            readings.push(sensor_api::LatestReading {
                name: "synthetic".into(),
                channels: samples.iter().map(|s| sensor_api::ChannelReading {
                    name: format!("ch{}", s.channel),
                    value: s.value,
                    raw_value: s.value,
                    quality: s.quality,
                }).collect(),
                timestamp_us: samples.first().map(|s| s.timestamp_us).unwrap_or(0),
                healthy: true,
            });
        }

        // 2. Push samples to window buffer
        window_buf.push_samples(&samples);

        // 3. Check if window is ready for feature extraction
        if !window_buf.is_ready() {
            let elapsed = window_start.elapsed();
            if elapsed < interval { std::thread::sleep(interval - elapsed); }
            continue;
        }

        // 4. Extract features
        let raw_features = window_buf.extract_features();

        // 5. Anti-spoofing: per-channel entropy check
        let mut any_injection = false;
        if config.anti_spoofing.enabled {
            for (i, sample) in samples.iter().enumerate() {
                if i < entropy_monitors.len() {
                    entropy_monitors[i].observe(sample.value);
                }
            }
            // Check entropy every window
            for mon in &mut entropy_monitors {
                if matches!(mon.check_and_reset(), sensor::SensorQuality::SuspectedInjection) {
                    any_injection = true;
                }
            }
        }

        if any_injection {
            eprintln!("[sensor] entropy collapse — suspected injection, skipping embed");
            window_buf.advance();
            let elapsed = window_start.elapsed();
            if elapsed < interval { std::thread::sleep(interval - elapsed); }
            continue;
        }

        // 6. Normalize
        let features = normalizer.normalize(&raw_features);

        // 7. Update drift detectors
        let drift_events = drift_bank.update(&features);
        if !drift_events.is_empty() {
            eprintln!("[sensor] drift detected: {} events", drift_events.len());
        }

        // Update drift state for API
        {
            let states = drift_bank.states();
            let mut ds = sensor_state.drift_status.lock().unwrap_or_else(|p| p.into_inner());
            ds.detectors_active = (channel_count * 2 + 1) as u32; // PH + ADWIN per channel + 1 reservoir
            ds.detections_total += drift_events.len() as u64;
            ds.current_drift_score = states.reservoir_anomaly_score as f64;
            if !drift_events.is_empty() {
                ds.last_detection_us = sensor::now_us();
            }
            let mut dh = sensor_state.drift_history.lock().unwrap_or_else(|p| p.into_inner());
            for de in &drift_events {
                if dh.len() >= 100 { dh.pop_front(); }
                dh.push_back(sensor_api::DriftEvent {
                    detector: format!("{:?}", de.detector),
                    channel_name: format!("ch{}", de.channel),
                    timestamp_us: de.timestamp_us,
                    severity: de.score,
                    message: format!("{:?} on ch{}", de.detector, de.channel),
                });
            }
        }

        // 8. HD gate
        let hd_hash = hd_proj.encode(&features);
        let hd_distance = hd_baseline.hamming_distance(&hd_hash);
        let gate_pass = hd_distance > config.hd_gate_threshold || !drift_events.is_empty();

        // 9. If gate passes: embed into store
        if gate_pass {
            // Use raw features as the embedding (already normalized, suitable dimension)
            let mut emb = features.clone();
            projection::l2_normalize(&mut emb);

            // Update latest embedding for API
            {
                let mut le = sensor_state.latest_embedding.lock().unwrap_or_else(|p| p.into_inner());
                *le = Some(sensor_api::LatestEmbedding {
                    vector: emb.clone(),
                    timestamp_us: sensor::now_us(),
                    hd_distance,
                    gate_passed: true,
                });
            }

            // Store in kNN graph
            let meta = vec![
                rvf_bridge::MetadataEntry {
                    field_id: 10,
                    value: rvf_bridge::MetadataValue::String("sensor".into()),
                },
                rvf_bridge::MetadataEntry {
                    field_id: 13,
                    value: rvf_bridge::MetadataValue::F64(hd_distance as f64),
                },
            ];
            let mut store = state.store.write();
            // ADR-049: proof-gated sensor embedding ingest
            if let Ok((pid, att)) = crate::verified::verified_dim_check(store.dimension() as u32, &emb) {
                let _ = store.store_pattern_content_hash_verified(&emb, meta, pid, &att);
            }
            state.changes_since_boundary.fetch_add(1, Ordering::Relaxed);
        }

        // 10. Update HD baseline
        hd_baseline.update(&hd_hash);

        // 11. Advance window
        window_buf.advance();

        if loop_count % 100 == 0 {
            eprintln!("[sensor] loop #{}, hd_dist={}, gate={}", loop_count, hd_distance, gate_pass);
        }

        // 12. Sleep remainder
        let elapsed = window_start.elapsed();
        if elapsed < interval { std::thread::sleep(interval - elapsed); }
    }

    eprintln!("[sensor] reflex loop exiting");
}

// ── Signal handler ───────────────────────────────────────────────────

/// Register a handler for SIGTERM and SIGINT (platform-independent).
///
/// On Unix: catches SIGTERM (systemd stop) and SIGINT (Ctrl+C).
/// On Windows: catches Ctrl+C via SetConsoleCtrlHandler.
///
/// # Safety
/// Sets global signal handlers — only call once from main.
unsafe fn register_signal_handler<F: Fn() + Send + Sync + 'static>(handler: F) -> Result<(), String> {
    let handler = Arc::new(handler);

    #[cfg(unix)]
    {
        use std::sync::Once;
        static INIT: Once = Once::new();
        // Store handler in a static for the signal callback
        static mut HANDLER: Option<Arc<dyn Fn() + Send + Sync>> = None;

        let h = handler.clone();
        INIT.call_once(|| {
            unsafe { HANDLER = Some(h); }

            extern "C" fn signal_cb(_sig: libc::c_int) {
                unsafe {
                    if let Some(ref h) = HANDLER { h(); }
                }
                // Re-raise to get default behavior (process exit)
                std::process::exit(0);
            }

            unsafe {
                libc::signal(libc::SIGTERM, signal_cb as libc::sighandler_t);
                libc::signal(libc::SIGINT, signal_cb as libc::sighandler_t);
            }
        });
    }

    #[cfg(windows)]
    {
        use std::sync::Once;
        static INIT: Once = Once::new();
        static mut HANDLER: Option<Arc<dyn Fn() + Send + Sync>> = None;

        let h = handler.clone();
        INIT.call_once(|| {
            unsafe { HANDLER = Some(h); }
            // SetConsoleCtrlHandler via std — simplified approach
            let _ = ctrlc_windows();
        });

        fn ctrlc_windows() {
            // On Windows, Ctrl+C already causes process exit.
            // For a proper handler we'd need winapi SetConsoleCtrlHandler.
            // The store flush happens in the main() shutdown path.
        }
    }

    Ok(())
}

// ── Cluster sync loop (ADR-052) ──────────────────────────────────────

/// Background thread: every 60 seconds, scan known peers and pull delta
/// from any peer whose epoch exceeds our last synced epoch for them.
fn cluster_sync_loop(state: Arc<DeviceState>, shutdown: Arc<AtomicBool>) {
    // Track per-peer last-synced epoch to avoid re-syncing unchanged peers.
    let last_synced: std::sync::Mutex<std::collections::HashMap<String, u32>> =
        std::sync::Mutex::new(std::collections::HashMap::new());

    // Initialise last_sync_attempt tracker in shared state
    state.discovery_state.last_sync_attempt.store(0, Ordering::Relaxed);

    const SYNC_INTERVAL_SECS: u64 = 60;

    loop {
        // Sleep in 1-second intervals so shutdown signal is checked promptly.
        for _ in 0..SYNC_INTERVAL_SECS {
            if shutdown.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        if shutdown.load(Ordering::Relaxed) {
            return;
        }

        let now = rvf_bridge::now_secs();
        state.discovery_state.last_sync_attempt.store(now, Ordering::Relaxed);

        // Snapshot peer list (avoids holding the Mutex during network I/O)
        let peers = state.discovery_state.list_peers();
        if peers.is_empty() {
            continue;
        }

        // Our current epoch
        let our_epoch = state.store.read().epoch();

        let mut synced = last_synced.lock().unwrap_or_else(|p| p.into_inner());

        for peer in &peers {
            // Skip peers whose known epoch is not ahead of what we last synced.
            let last_epoch_for_peer = synced.get(&peer.device_id).copied().unwrap_or(0);
            if peer.epoch <= last_epoch_for_peer {
                continue;
            }

            // Also skip if the peer's epoch is not ahead of ours — nothing new.
            if peer.epoch <= our_epoch {
                synced.insert(peer.device_id.clone(), peer.epoch);
                continue;
            }

            eprintln!(
                "[cluster] syncing from peer {} ({}:{}) epoch {} > our last-sync epoch {}",
                &peer.device_id[..8.min(peer.device_id.len())],
                peer.ip, peer.port, peer.epoch, last_epoch_for_peer,
            );

            // Pull delta status from peer: GET /api/v1/sync/delta
            match peer_http_get(&peer.ip, peer.port, "/api/v1/sync/delta") {
                Ok(body) => {
                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&body) {
                        let remote_epoch = val.get("epoch")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0) as u32;
                        eprintln!(
                            "[cluster] pulled delta from peer {}, remote_epoch={}",
                            &peer.device_id[..8.min(peer.device_id.len())],
                            remote_epoch,
                        );
                        if remote_epoch > 0 {
                            synced.insert(peer.device_id.clone(), remote_epoch);
                        }
                    }
                }
                Err(e) => {
                    eprintln!(
                        "[cluster] sync failed for peer {} ({}:{}): {}",
                        &peer.device_id[..8.min(peer.device_id.len())],
                        peer.ip, peer.port, e,
                    );
                }
            }
        }
    }
}

// ── Minimal HTTPS peer client (ADR-052) ──────────────────────────────
//
// All Cognitum seeds use self-signed TLS certificates, so we must accept
// them without verification. This is intentional — see AcceptAnyCert doc.

/// Send an HTTP GET request to a peer seed over HTTPS.
/// Accepts self-signed certificates (all seeds use self-signed).
///
/// Returns the response body as a UTF-8 string, or an error string.
fn peer_http_get(ip: &str, port: u16, path: &str) -> Result<String, String> {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::time::Duration;

    let addr = format!("{ip}:{port}");
    let stream = TcpStream::connect(&addr)
        .map_err(|e| format!("connect {addr}: {e}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| format!("set_read_timeout: {e}"))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| format!("set_write_timeout: {e}"))?;

    let tls_config = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(std::sync::Arc::new(AcceptAnyCert))
        .with_no_client_auth();

    // rustls accepts IP strings as ServerName since 0.23+
    let server_name: rustls::pki_types::ServerName<'static> =
        rustls::pki_types::ServerName::try_from(ip.to_string())
            .unwrap_or_else(|_| {
                rustls::pki_types::ServerName::try_from("cognitum.local".to_string())
                    .expect("static hostname always valid")
            });

    let conn = rustls::ClientConnection::new(std::sync::Arc::new(tls_config), server_name)
        .map_err(|e| format!("TLS client init: {e}"))?;
    let mut tls_stream = rustls::StreamOwned::new(conn, stream);

    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {ip}\r\nConnection: close\r\nUser-Agent: cognitum-cluster/1.0\r\n\r\n"
    );
    tls_stream.write_all(request.as_bytes())
        .map_err(|e| format!("write request: {e}"))?;

    let mut response = Vec::new();
    tls_stream.read_to_end(&mut response)
        .map_err(|e| format!("read response: {e}"))?;

    let response_str = String::from_utf8_lossy(&response).to_string();
    if let Some(body_start) = response_str.find("\r\n\r\n") {
        Ok(response_str[body_start + 4..].to_string())
    } else {
        Err("no HTTP header separator in response".to_string())
    }
}

/// Send an HTTP POST request to a peer seed over HTTPS with a JSON body.
/// Accepts self-signed certificates.
#[allow(dead_code)] // Available for future push-based sync
fn peer_http_post(ip: &str, port: u16, path: &str, body: &[u8]) -> Result<String, String> {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::time::Duration;

    let addr = format!("{ip}:{port}");
    let stream = TcpStream::connect(&addr)
        .map_err(|e| format!("connect {addr}: {e}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| format!("set_read_timeout: {e}"))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| format!("set_write_timeout: {e}"))?;

    let tls_config = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(std::sync::Arc::new(AcceptAnyCert))
        .with_no_client_auth();

    let server_name: rustls::pki_types::ServerName<'static> =
        rustls::pki_types::ServerName::try_from(ip.to_string())
            .unwrap_or_else(|_| {
                rustls::pki_types::ServerName::try_from("cognitum.local".to_string())
                    .expect("static hostname always valid")
            });

    let conn = rustls::ClientConnection::new(std::sync::Arc::new(tls_config), server_name)
        .map_err(|e| format!("TLS client init: {e}"))?;
    let mut tls_stream = rustls::StreamOwned::new(conn, stream);

    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: {ip}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\nUser-Agent: cognitum-cluster/1.0\r\n\r\n",
        body.len()
    );
    tls_stream.write_all(request.as_bytes())
        .map_err(|e| format!("write request headers: {e}"))?;
    tls_stream.write_all(body)
        .map_err(|e| format!("write request body: {e}"))?;

    let mut response = Vec::new();
    tls_stream.read_to_end(&mut response)
        .map_err(|e| format!("read response: {e}"))?;

    let response_str = String::from_utf8_lossy(&response).to_string();
    if let Some(body_start) = response_str.find("\r\n\r\n") {
        Ok(response_str[body_start + 4..].to_string())
    } else {
        Err("no HTTP header separator in response".to_string())
    }
}

/// A rustls certificate verifier that accepts any server certificate.
///
/// Intentional for Cognitum peer-to-peer clustering: all seeds use
/// self-signed certificates. Transport encryption is still provided.
/// Once mTLS is provisioned (ADR-040 future), proper CA verification
/// would be added.
#[derive(Debug)]
struct AcceptAnyCert;

impl rustls::client::danger::ServerCertVerifier for AcceptAnyCert {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        vec![
            rustls::SignatureScheme::RSA_PKCS1_SHA256,
            rustls::SignatureScheme::RSA_PKCS1_SHA384,
            rustls::SignatureScheme::RSA_PKCS1_SHA512,
            rustls::SignatureScheme::ECDSA_NISTP256_SHA256,
            rustls::SignatureScheme::ECDSA_NISTP384_SHA384,
            rustls::SignatureScheme::ED25519,
        ]
    }
}

// ── Semaphore ────────────────────────────────────────────────────────

/// Simple counting semaphore for connection limiting.
struct Semaphore {
    count: std::sync::Mutex<usize>,
    max: usize,
}

impl Semaphore {
    fn new(max: usize) -> Self {
        Self { count: std::sync::Mutex::new(0), max }
    }

    fn try_acquire(&self) -> bool {
        let mut count = self.count.lock().unwrap();
        if *count < self.max {
            *count += 1;
            true
        } else {
            false
        }
    }

    fn release(&self) {
        let mut count = self.count.lock().unwrap();
        *count = count.saturating_sub(1);
    }
}

// ── Utility ──────────────────────────────────────────────────────────

fn read_file_or(path: &PathBuf, default: &str) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|_| default.to_string())
}
