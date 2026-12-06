//! Whal Bot Trading Engine binary entry point (`whal-engine`).
//!
//! Pure 0-slot / 1-slot Pump.fun Bonding-Curve Copy-Trading Engine (`E2x1` spec):
//! - ShredStream + Geyser ingestion & pure watchlist `SignalDetector`
//! - Native Solana v0 `TxBuilder` (0 ALTs, 0 custom programs, 100k CU, 182B Token-2022 ephemeral accounts)
//! - Shared-nonce deduplication across the existing 9-provider Multi-Lander SWQoS fan-out stack
//! - Pure event-driven 0-slot / 1-slot 100% mirror exit + `closeAccount` rent reclaim

#[cfg(target_os = "linux")]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

use std::env;
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, Message},
};
use tracing::{error, info, warn};

use whal_engine::executor::{
    build_pumpfun_accounts, ExecutorRuntimeConfig, ExecutorService, ExecutorTelemetryEvent,
    HotWalletSigner, LanderConfig, LanderId, NonceAccount, NoncePool, ProgramIds, TxVersion,
    V1TransactionConfig, DEFAULT_COMPUTE_UNIT_LIMIT, SPL_TOKEN_PROGRAM_ID, TOKEN_2022_PROGRAM_ID,
};
use whal_engine::exits::{ExitEngine, SellTxParams};
use whal_engine::ingest::{
    types::{compute_opportunity_key, pubkey_from_bs58, CopyTradeConfig, StrategyId, TriggerEvent, TriggerKind, WSOL_MINT},
    GeyserConfig, IngestEngine, KolRule, OpportunityBus, PubkeyBytes, ShredStreamConfig,
    SignalDetector, Venue, WatchlistCache,
};
use whal_engine::metrics::EngineMetrics;
use whal_engine::safety::{HardSafetyLimits, SafetyCircuitBreakers};
use whal_engine::treasury::{SweepRecord, SweeperConfig, TreasurySweeper};

#[derive(Debug, Clone)]
struct CliArgs {
    config_path: Option<String>,
    metrics_bind: String,
    bridge_url: String,
    bridge_token: String,
}

fn parse_args() -> CliArgs {
    let mut config_path = env::var("WHAL_CONFIG_PATH").ok();
    let default_port = env::var("PORT").unwrap_or_else(|_| "9100".into());
    let mut metrics_bind = env::var("WHAL_METRICS_BIND")
        .unwrap_or_else(|_| format!("0.0.0.0:{default_port}"));
    let mut bridge_url = env::var("WHAL_BRIDGE_URL")
        .unwrap_or_else(|_| "ws://127.0.0.1:8787/internal/engine".into());
    let bridge_token = env::var("WHAL_ENGINE_BRIDGE_TOKEN").unwrap_or_default();

    let mut it = env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--config" => config_path = it.next(),
            "--metrics-bind" => {
                if let Some(v) = it.next() {
                    metrics_bind = v;
                }
            }
            "--bridge-url" => {
                if let Some(v) = it.next() {
                    bridge_url = v;
                }
            }
            _ => {}
        }
    }

    CliArgs {
        config_path,
        metrics_bind,
        bridge_url,
        bridge_token,
    }
}

fn env_pubkey(name: &str) -> PubkeyBytes {
    match env::var(name) {
        Ok(raw) if !raw.trim().is_empty() => match pubkey_from_bs58(raw.trim()) {
            Ok(pk) => pk,
            Err(e) => {
                warn!(var = name, error = %e, "Invalid base58 pubkey in env; defaulting to zero");
                [0u8; 32]
            }
        },
        _ => [0u8; 32],
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Minimal zero-dependency HTTP server exposing Prometheus `/metrics` and `/health`.
async fn run_metrics_server(bind: String, metrics: Arc<EngineMetrics>) {
    let listener = match TcpListener::bind(&bind).await {
        Ok(l) => l,
        Err(e) => {
            error!(bind = %bind, error = %e, "Failed to bind Prometheus metrics server");
            return;
        }
    };
    info!(bind = %bind, "Prometheus metrics & health server listening");

    loop {
        let Ok((mut stream, _)) = listener.accept().await else {
            continue;
        };
        let metrics = metrics.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 1024];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let (status, content_type, body) = if req.starts_with("GET /health") {
                ("200 OK", "application/json", "{\"ok\":true}\n".to_string())
            } else if req.starts_with("GET /metrics") {
                (
                    "200 OK",
                    "text/plain; version=0.0.4; charset=utf-8",
                    metrics.render_prometheus(),
                )
            } else {
                ("404 Not Found", "text/plain", "not found\n".to_string())
            };
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        });
    }
}

fn serialize_nonce_pool(pool: &NoncePool) -> Vec<Value> {
    pool.snapshot()
        .into_iter()
        .map(|n| {
            json!({
                "pubkey": bs58::encode(&n.pubkey).into_string(),
                "status": if n.ready { "ready" } else { "pending" },
                "balanceSol": 0.0015,
                "lastAdvancedSlot": 0
            })
        })
        .collect()
}

fn emit_nonces_event(pool: &NoncePool, outbound_tx: &broadcast::Sender<Value>) {
    let _ = outbound_tx.send(json!({
        "type": "event",
        "event": {
            "type": "nonces",
            "ts": now_ms(),
            "nonces": serialize_nonce_pool(pool)
        }
    }));
}

fn resolve_effective_rpc_url(cfg: &Value, fallback_rpc: &str) -> String {
    let mut url = cfg
        .pointer("/network/rpc_primary_url")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains("example-provider.com"))
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| fallback_rpc.to_string());
    if let Some(api_key) = cfg
        .pointer("/secrets/network.rpc_api_key")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if url.contains("helius-rpc.com") && !url.contains("api-key=") {
            let sep = if url.contains('?') { '&' } else { '?' };
            url = format!("{url}{sep}api-key={api_key}");
        }
    }
    url
}

/// Parses a `config.apply` JSON payload from the control plane and hot-reloads
/// `ExecutorService`, `NoncePool`, and `CopyTradeConfig`.
fn apply_bridge_config(
    cmd: &Value,
    executor: &ExecutorService,
    detector: &SignalDetector,
    shadow_trader: &whal_engine::safety::ShadowTrader,
    sweeper: &TreasurySweeper,
    signer: Option<Arc<HotWalletSigner>>,
    outbound_tx: &broadcast::Sender<Value>,
    rpc_url: &str,
    default_hot_wallet: PubkeyBytes,
) {
    let cfg = cmd.get("config").unwrap_or(cmd);
    let effective_rpc = resolve_effective_rpc_url(cfg, rpc_url);
    shadow_trader.set_rpc_url(effective_rpc.clone());

    // Hot-reload native SOL -> USDC Treasury Auto-Sweep from control-plane config
    if let Some(tr) = cfg.get("treasury") {
        let sweep_enabled = tr.get("sweep_enabled").and_then(|v| v.as_bool()).unwrap_or(false);
        let threshold_sol = tr.get("trigger_wsol_threshold").and_then(|v| v.as_f64()).unwrap_or(50.0);
        let clip_sol = tr.get("clip_wsol").and_then(|v| v.as_f64()).unwrap_or(10.0);
        let slip_bps = tr.get("slippage_bps").and_then(|v| v.as_u64()).unwrap_or(30) as u16;
        let max_fee = tr.get("max_priority_fee_lamports").and_then(|v| v.as_u64()).unwrap_or(25_000);
        sweeper.update_config(
            sweep_enabled,
            (threshold_sol.max(1.0) * 1_000_000_000.0) as u64,
            (clip_sol.max(0.1) * 1_000_000_000.0) as u64,
            slip_bps,
            max_fee,
            effective_rpc.clone(),
        );
    }
    let hot_wallet = cfg
        .pointer("/wallets/hot_wallet_pubkey")
        .and_then(|v| v.as_str())
        .and_then(|s| pubkey_from_bs58(s).ok())
        .unwrap_or(default_hot_wallet);

    // Durable Nonce Pool (E2x1 12-account default; deterministic auto-create when nonce_accounts is empty)
    let configured_nonces: Vec<NonceAccount> = cfg
        .pointer("/wallets/nonce_accounts")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .filter_map(|s| pubkey_from_bs58(s).ok())
                .map(|pubkey| NonceAccount {
                    pubkey,
                    nonce_hash: [0u8; 32],
                    ready: false,
                })
                .collect()
        })
        .unwrap_or_default();
    let nonce_auto_create = cfg
        .pointer("/wallets/nonce_auto_create")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let nonce_target = cfg
        .pointer("/wallets/nonce_target_pool_size")
        .and_then(|v| v.as_u64())
        .unwrap_or(12) as usize;
    let nonce_min_lamports = cfg
        .pointer("/wallets/nonce_min_balance_sol")
        .and_then(|v| v.as_f64())
        .map(|s| (s * 1_000_000_000.0).max(1_500_000.0) as u64)
        .unwrap_or(1_500_000);

    if !configured_nonces.is_empty() {
        let count = configured_nonces.len();
        let pool = executor.nonce_pool();
        pool.replace(configured_nonces);
        let rpc = effective_rpc.clone();
        let out = outbound_tx.clone();
        tokio::spawn(async move {
            let http = reqwest::Client::new();
            let _ = pool.refresh_from_rpc(&http, &rpc).await;
            emit_nonces_event(&pool, &out);
        });
        info!(count, "Updated durable nonce pool from control-plane config");
    } else if nonce_auto_create && hot_wallet != [0u8; 32] {
        let pool = executor.nonce_pool();
        let rpc = effective_rpc.clone();
        let out = outbound_tx.clone();
        tokio::spawn(async move {
            match pool
                .ensure_seeded_nonces(&rpc, signer, hot_wallet, nonce_target, nonce_min_lamports)
                .await
            {
                Ok(ready) => {
                    info!(ready, target = nonce_target, "Deterministic durable nonce pool ready");
                    emit_nonces_event(&pool, &out);
                }
                Err(e) => warn!(error = %e, "Deterministic durable nonce auto-provisioning failed"),
            }
        });
    }

    // Parse all 10 SWQoS landers (including E2x1 4-way stack: Astralane, Helius Sender, Jito, Direct SWQoS)
    let lander_defs: [(&str, LanderId); 10] = [
        ("jito", LanderId::Jito),
        ("helius_sender", LanderId::HeliusSender),
        ("nozomi", LanderId::Nozomi),
        ("stellium", LanderId::Stellium),
        ("landx", LanderId::Landx),
        ("bloom", LanderId::Bloom),
        ("astralane", LanderId::Astralane),
        ("glaive", LanderId::Glaive),
        ("fastlanes", LanderId::Fastlanes),
        ("tpu", LanderId::Tpu),
    ];

    let mut landers = Vec::new();
    for (key, id) in lander_defs {
        if let Some(l) = cfg
            .pointer(&format!("/landers/providers/{key}"))
            .or_else(|| cfg.pointer(&format!("/landers/{key}")))
        {
            let enabled = l.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false);
            let endpoint_url = l
                .get("endpoint_url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let auth_token = l
                .get("auth_token")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let tip_accounts: Vec<PubkeyBytes> = l
                .get("tip_accounts")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str())
                        .filter_map(|s| pubkey_from_bs58(s).ok())
                        .collect()
                })
                .unwrap_or_default();
            let min_tip_lamports = l
                .get("min_tip_sol")
                .and_then(|v| v.as_f64())
                .map(|s| (s * 1_000_000_000.0).max(0.0) as u64)
                .or_else(|| l.get("min_tip_lamports").and_then(|v| v.as_u64()))
                .unwrap_or(1_000_000);
            let max_tip_lamports = l
                .get("max_tip_sol")
                .and_then(|v| v.as_f64())
                .map(|s| (s * 1_000_000_000.0).max(0.0) as u64)
                .or_else(|| l.get("max_tip_lamports").and_then(|v| v.as_u64()))
                .unwrap_or(1_100_000);
            let fanout = l.get("fanout").and_then(|v| v.as_u64()).unwrap_or(1) as usize;

            landers.push(LanderConfig {
                id,
                enabled,
                endpoint_url,
                auth_token,
                tip_accounts,
                min_tip_lamports,
                max_tip_lamports,
                fanout,
            });
        }
    }

    let slippage_bps = cfg
        .pointer("/strategy/slippage_bps")
        .and_then(|v| v.as_u64())
        .unwrap_or(2500)
        .clamp(500, 5000);
    let cu_limit = cfg
        .pointer("/landers/tx/compute_unit_limit")
        .and_then(|v| v.as_u64())
        .unwrap_or(DEFAULT_COMPUTE_UNIT_LIMIT as u64) as u32;
    let loaded_accounts_limit = cfg
        .pointer("/landers/tx/loaded_accounts_data_size_limit")
        .and_then(|v| v.as_u64())
        .unwrap_or(256 * 1024) as u32;
    let priority_fee_lamports = cfg
        .pointer("/landers/tx/priority_fee_lamports")
        .and_then(|v| v.as_u64())
        .unwrap_or(100_000);

    let mut copy_cfg = CopyTradeConfig::default();
    if let Some(r) = cfg.pointer("/strategy/copy_ratio").and_then(|v| v.as_f64()) {
        copy_cfg.copy_ratio = r.clamp(0.05, 5.0);
    }
    if let Some(sol) = cfg.pointer("/strategy/min_buy_sol").and_then(|v| v.as_f64()) {
        copy_cfg.min_buy_lamports = (sol.clamp(0.01, 50.0) * 1_000_000_000.0) as u64;
    }
    if let Some(sol) = cfg.pointer("/strategy/max_buy_sol").and_then(|v| v.as_f64()) {
        copy_cfg.max_buy_lamports = (sol.clamp(0.01, 100.0) * 1_000_000_000.0) as u64;
    }
    if let Some(sol) = cfg.pointer("/strategy/default_buy_sol").and_then(|v| v.as_f64()) {
        copy_cfg.default_buy_lamports = (sol.clamp(0.01, 50.0) * 1_000_000_000.0) as u64;
    }
    copy_cfg.slippage_bps = slippage_bps;
    detector.update_copy_config(copy_cfg.clone());

    let enabled_count = landers.iter().filter(|l| l.enabled).count();
    executor.hot_reload(ExecutorRuntimeConfig {
        hot_wallet,
        tx_version: TxVersion::V0,
        v1_config: V1TransactionConfig {
            compute_unit_limit: cu_limit,
            loaded_accounts_data_size_limit: loaded_accounts_limit,
            priority_fee_lamports,
        },
        slippage_bps,
        landers,
    });
    info!(
        enabled_landers = enabled_count,
        cu_limit,
        slippage_bps,
        copy_ratio = copy_cfg.copy_ratio,
        "Hot-reloaded E2x1 ExecutorRuntimeConfig & CopyTradeConfig"
    );
}

fn apply_kol_upsert(cmd: &Value, watchlist: &WatchlistCache) -> Result<(), String> {
    let k = cmd.get("kol").unwrap_or(cmd);
    let id = k.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let label = k.get("label").and_then(|v| v.as_str()).unwrap_or(&id).to_string();
    let pubkey_str = k.get("pubkey").and_then(|v| v.as_str()).ok_or("missing kol.pubkey")?;
    let pubkey = pubkey_from_bs58(pubkey_str).map_err(|e| e.to_string())?;
    let buy_size_sol = k.get("buySizeSol").and_then(|v| v.as_f64()).unwrap_or(0.5);
    let max_curve = k.get("maxCurveReserveSol").and_then(|v| v.as_f64()).unwrap_or(85.0);
    let enabled = k.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);

    watchlist.upsert(KolRule {
        id: id.clone(),
        label: label.clone(),
        pubkey,
        quote_token_account: None,
        is_spl_quote: false,
        margin_lamports: 20_000_000,
        buy_size_lamports: (buy_size_sol * 1_000_000_000.0) as u64,
        max_curve_reserve_lamports: (max_curve * 1_000_000_000.0) as u64,
        enabled,
    });
    if enabled {
        info!(
            kol = %label,
            pubkey = %pubkey_str,
            watched_total = watchlist.watched_accounts().len(),
            "Synced enabled watchlist wallet"
        );
    }
    Ok(())
}

struct BridgeContext {
    engine_status: Arc<RwLock<String>>,
    executor: Arc<ExecutorService>,
    exit_engine: Arc<ExitEngine>,
    shadow_trader: Arc<whal_engine::safety::ShadowTrader>,
    sweeper: Arc<TreasurySweeper>,
    breakers: Arc<SafetyCircuitBreakers>,
    watchlist: WatchlistCache,
    detector: Arc<SignalDetector>,
    shredstream: Arc<whal_engine::ingest::ShredStreamIngestor>,
    bus: OpportunityBus,
    signer: Option<Arc<HotWalletSigner>>,
    rpc_url: String,
    default_hot_wallet: PubkeyBytes,
    outbound_tx: broadcast::Sender<Value>,
}

async fn run_bridge_loop(url: String, token: String, ctx: Arc<BridgeContext>) {
    if token.len() < 32 {
        warn!("WHAL_ENGINE_BRIDGE_TOKEN not set (<32 chars); bridge connection disabled");
        return;
    }

    let mut backoff_ms = 500u64;
    loop {
        match connect_bridge_once(&url, &token, &ctx).await {
            Ok(()) => backoff_ms = 500,
            Err(e) => {
                warn!(error = %e, backoff_ms, "Control-plane bridge disconnected; reconnecting");
                tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                backoff_ms = (backoff_ms * 2).min(10_000);
            }
        }
    }
}

async fn connect_bridge_once(
    url: &str,
    token: &str,
    ctx: &Arc<BridgeContext>,
) -> Result<(), String> {
    let mut req = url.into_client_request().map_err(|e| e.to_string())?;
    let auth_val = format!("Bearer {token}")
        .parse()
        .map_err(|e: tokio_tungstenite::tungstenite::http::header::InvalidHeaderValue| e.to_string())?;
    req.headers_mut().insert("Authorization", auth_val);

    let (ws, _) = connect_async(req).await.map_err(|e| e.to_string())?;
    info!(url = %url, "Connected to control-plane bridge (/internal/engine)");
    let (mut sink, mut stream) = ws.split();

    let status = ctx
        .engine_status
        .read()
        .map(|s| s.clone())
        .unwrap_or_else(|_| "PAUSED".into());
    let started = now_ms();
    let nonce_pool = ctx.executor.nonce_pool();
    let nonce_count = nonce_pool.len();
    let nonce_ready = nonce_pool.ready_count();
    let snapshot = json!({
        "type": "snapshot",
        "runtime": {
            "engine": { "status": status, "changedAt": started, "signerLoaded": ctx.signer.is_some() },
            "chain": { "slot": 0, "shredLatencyMs": 0, "nonces": { "ready": nonce_ready, "total": nonce_count }, "ring": { "used": 0, "size": 64 } },
            "balances": { "sol": 0.0, "wsol": 0.0, "usdc": 0.0, "solUsd": 0.0 },
            "feed": [],
            "positions": [],
            "closed": [],
            "kols": ctx.watchlist.list_ids().into_iter().map(|id| json!({ "id": id })).collect::<Vec<_>>(),
            "landers": [],
            "sweeps": [],
            "inventory": [],
            "rent": { "accountsClosed": 0, "reclaimedSol": 0.0, "openSeededAccounts": 0, "rentPerAccountSol": 0.0021576 },
            "session": { "startedAt": started, "bursts": 0, "fills": 0, "txSent": 0, "realizedSol": 0.0 },
            "nonces": serialize_nonce_pool(&nonce_pool)
        }
    });
    sink.send(Message::Text(snapshot.to_string().into()))
        .await
        .map_err(|e| e.to_string())?;
    let mut outbound_rx = ctx.outbound_tx.subscribe();
    ctx.shadow_trader.emit_paper_positions(None);

    loop {
        tokio::select! {
            ev = outbound_rx.recv() => {
                if let Ok(payload) = ev {
                    sink.send(Message::Text(payload.to_string().into()))
                        .await
                        .map_err(|e| e.to_string())?;
                }
            }
            msg = stream.next() => {
                let Some(msg) = msg else { break; };
                match msg {
                    Ok(Message::Text(txt)) => {
                        let parsed: Value = match serde_json::from_str(&txt) {
                            Ok(v) => v,
                            Err(_) => continue,
                        };
                        if parsed.get("type").and_then(|v| v.as_str()) != Some("command") {
                            continue;
                        }
                        let id = parsed.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                        let cmd = parsed.get("command").cloned().unwrap_or(Value::Null);
                        let cmd_type = cmd.get("type").and_then(|v| v.as_str()).unwrap_or("");

                        let (ok, err_msg) = match cmd_type {
                            "control" => {
                                let next = cmd.get("status").and_then(|v| v.as_str()).unwrap_or("PAUSED");
                                if ctx.breakers.is_tripped() && next == "RUNNING" {
                                    ctx.breakers.reset();
                                }
                                ctx.executor.set_shadow_mode(next == "SHADOW");
                                ctx.shadow_trader.set_active(next == "SHADOW");
                                ctx.executor.set_paused(next != "RUNNING" && next != "SHADOW");
                                if let Ok(mut st) = ctx.engine_status.write() {
                                    *st = next.to_string();
                                }
                                let ev = json!({
                                    "type": "event",
                                    "event": { "type": "engine_status", "ts": now_ms(), "status": next, "source": "bridge" }
                                });
                                let _ = sink.send(Message::Text(ev.to_string().into())).await;
                                (true, None)
                            }
                            "kill" => {
                                let reason = cmd.get("reason").and_then(|v| v.as_str()).unwrap_or("Emergency kill");
                                ctx.shadow_trader.set_active(false);
                                ctx.executor.set_paused(true);
                                if let Ok(mut st) = ctx.engine_status.write() {
                                    *st = "KILLED".to_string();
                                }
                                let ev = json!({
                                    "type": "event",
                                    "event": { "type": "engine_status", "ts": now_ms(), "status": "KILLED", "reason": reason, "source": "bridge" }
                                });
                                let _ = sink.send(Message::Text(ev.to_string().into())).await;
                                (true, None)
                            }
                            "config.apply" => {
                                apply_bridge_config(
                                    &cmd,
                                    &ctx.executor,
                                    &ctx.detector,
                                    &ctx.shadow_trader,
                                    &ctx.sweeper,
                                    ctx.signer.clone(),
                                    &ctx.outbound_tx,
                                    &ctx.rpc_url,
                                    ctx.default_hot_wallet,
                                );
                                (true, None)
                            }
                            "kol.upsert" => match apply_kol_upsert(&cmd, &ctx.watchlist) {
                                Ok(()) => (true, None),
                                Err(e) => (false, Some(e)),
                            },
                            "kol.remove" => {
                                if let Some(id) = cmd.get("id").and_then(|v| v.as_str()) {
                                    ctx.watchlist.remove_by_id(id);
                                }
                                if let Some(pk) = cmd.get("pubkey").and_then(|v| v.as_str()).and_then(|s| pubkey_from_bs58(s).ok()) {
                                    ctx.watchlist.remove_by_wallet(&pk);
                                }
                                (true, None)
                            }
                            "nonce" => {
                                let action = cmd.get("action").and_then(|v| v.as_str()).unwrap_or("check").to_string();
                                let req_count = cmd.get("count").and_then(|v| v.as_u64()).unwrap_or(12) as usize;
                                let pool = ctx.executor.nonce_pool();
                                let rpc = ctx.rpc_url.clone();
                                let signer = ctx.signer.clone();
                                let out = ctx.outbound_tx.clone();
                                let hot = ctx.executor.hot_wallet();
                                let target_hot = if hot != [0u8; 32] { hot } else { ctx.default_hot_wallet };
                                tokio::spawn(async move {
                                    if (action == "create" || pool.is_empty()) && target_hot != [0u8; 32] {
                                        let target = if action == "create" {
                                            pool.len().saturating_add(req_count).clamp(1, 32)
                                        } else {
                                            req_count.clamp(1, 32)
                                        };
                                        let _ = pool.ensure_seeded_nonces(&rpc, signer, target_hot, target, 1_500_000).await;
                                    } else {
                                        let http = reqwest::Client::new();
                                        let _ = pool.refresh_from_rpc(&http, &rpc).await;
                                    }
                                    emit_nonces_event(&pool, &out);
                                });
                                (true, None)
                            }
                            "trigger.dispatch" => {
                                let cur_status = ctx
                                    .engine_status
                                    .read()
                                    .map(|s| s.clone())
                                    .unwrap_or_default();
                                if cur_status != "RUNNING" && cur_status != "SHADOW" {
                                    (false, Some("Engine is not RUNNING or SHADOW".into()))
                                } else if let Some(t) = cmd.get("trigger") {
                                    let mint_s = t.get("mint").and_then(|v| v.as_str()).unwrap_or("");
                                    let pool_s = t.get("poolPda").and_then(|v| v.as_str()).unwrap_or(mint_s);
                                    match (pubkey_from_bs58(mint_s), pubkey_from_bs58(pool_s)) {
                                        (Ok(mint), Ok(pool_pda)) => {
                                            let slot = t
                                                .get("slot")
                                                .and_then(|v| v.as_u64())
                                                .filter(|&s| s > 0)
                                                .unwrap_or_else(|| ctx.shredstream.latest_slot());
                                            let buy_size_sol = t.get("buySizeSol").and_then(|v| v.as_f64()).unwrap_or(0.5).clamp(0.01, 50.0);
                                            let dex_accounts: Vec<PubkeyBytes> = t
                                                .get("dexAccounts")
                                                .and_then(|v| v.as_array())
                                                .map(|arr| {
                                                    arr.iter()
                                                        .filter_map(|x| x.as_str().and_then(|s| pubkey_from_bs58(s).ok()))
                                                        .collect()
                                                })
                                                .unwrap_or_default();
                                            let kol_id = t.get("kolId").and_then(|v| v.as_str()).unwrap_or("kol").to_string();
                                            let kol_wallet = t
                                                .get("kolWallet")
                                                .and_then(|v| v.as_str())
                                                .and_then(|s| pubkey_from_bs58(s).ok())
                                                .unwrap_or([0u8; 32]);
                                            let lamports = (buy_size_sol * 1_000_000_000.0) as u64;
                                            let trigger = TriggerEvent {
                                                opportunity_key: compute_opportunity_key(&mint, slot, StrategyId::KolCopyTrade),
                                                strategy_id: StrategyId::KolCopyTrade,
                                                trigger_slot: slot,
                                                detected_at_us: now_ms() * 1_000,
                                                venue: Venue::PumpFun,
                                                mint,
                                                quote_mint: WSOL_MINT,
                                                pool_pda,
                                                dex_accounts,
                                                kind: TriggerKind::KolBuy {
                                                    kol_id,
                                                    kol_wallet,
                                                    estimated_kol_spend: lamports,
                                                    buy_size_lamports: lamports,
                                                    copied_tokens_out: 0,
                                                },
                                            };
                                            ctx.bus.publish(trigger);
                                            (true, None)
                                        }
                                        _ => (false, Some("Invalid mint or poolPda".into())),
                                    }
                                } else {
                                    (false, Some("Missing trigger payload".into()))
                                }
                            }
                            "sell" => {
                                let mint_str = cmd.get("mint").and_then(|v| v.as_str()).unwrap_or("");
                                let pct = cmd.get("pct").and_then(|v| v.as_u64()).unwrap_or(100).clamp(1, 100);
                                let close_on_full = cmd.get("closeAccount").and_then(|v| v.as_bool()).unwrap_or(true);
                                let is_paper_sell = cmd.get("paper").and_then(|v| v.as_bool()).unwrap_or(false);
                                let kol_id_filter = cmd.get("kolId").and_then(|v| v.as_str()).filter(|s| !s.is_empty());
                                match pubkey_from_bs58(mint_str) {
                                    Ok(mint_pk) if is_paper_sell => {
                                        if ctx.shadow_trader.manual_sell_for_kol(mint_pk, kol_id_filter, pct as u8) {
                                            (true, None)
                                        } else {
                                            (false, Some("No open shadow position for mint/kol".into()))
                                        }
                                    }
                                    Ok(mint_pk) => {
                                        let positions: Vec<_> = ctx
                                            .exit_engine
                                            .get_positions_by_mint(&mint_pk)
                                            .into_iter()
                                            .filter(|p| {
                                                kol_id_filter
                                                    .map(|kid| p.kol_id.as_deref() == Some(kid))
                                                    .unwrap_or(true)
                                            })
                                            .collect();
                                        if positions.is_empty() {
                                            (false, Some(format!("No open position for mint {mint_str}")))
                                        } else {
                                            let hot_wallet = ctx.executor.hot_wallet();
                                            for pos in positions {
                                                let token_prog = if pos.is_token_2022 {
                                                    TOKEN_2022_PROGRAM_ID
                                                } else {
                                                    SPL_TOKEN_PROGRAM_ID
                                                };
                                                let exec = ctx.executor.clone();
                                                let exits = ctx.exit_engine.clone();
                                                let shred = ctx.shredstream.clone();
                                                let rpc_url = ctx.rpc_url.clone();
                                                let ata = pos.bot_token_account;
                                                let ata_b58 = bs58::encode(&ata).into_string();
                                                let mint_log = mint_str.to_string();
                                                tokio::spawn(async move {
                                                    let http = reqwest::Client::builder()
                                                        .timeout(Duration::from_secs(3))
                                                        .build()
                                                        .unwrap_or_default();
                                                    let fetch_bal = || {
                                                        let http = http.clone();
                                                        let rpc_url = rpc_url.clone();
                                                        let ata_b58 = ata_b58.clone();
                                                        async move {
                                                            let body = json!({
                                                                "jsonrpc": "2.0",
                                                                "id": 1,
                                                                "method": "getAccountInfo",
                                                                "params": [ata_b58, { "encoding": "base64", "commitment": "processed" }]
                                                            });
                                                            let resp = http.post(&rpc_url).json(&body).send().await.ok()?;
                                                            let val = resp.json::<Value>().await.ok()?;
                                                            let acc = val.pointer("/result/value")?;
                                                            if acc.is_null() {
                                                                return Some(0);
                                                            }
                                                            let s = acc.pointer("/data/0")?.as_str()?;
                                                            let buf = base64::engine::general_purpose::STANDARD.decode(s).ok()?;
                                                            if buf.len() >= 72 {
                                                                Some(u64::from_le_bytes(buf[64..72].try_into().unwrap_or([0; 8])))
                                                            } else {
                                                                Some(0)
                                                            }
                                                        }
                                                    };

                                                    let max_attempts: usize = if pct >= 100 { 4 } else { 1 };
                                                    for attempt in 0..max_attempts {
                                                        let raw_tok_bal = match fetch_bal().await {
                                                            Some(b) => b,
                                                            None => {
                                                                if pos.token_balance > 0 {
                                                                    pos.token_balance
                                                                } else {
                                                                    tokio::time::sleep(Duration::from_millis(600)).await;
                                                                    continue;
                                                                }
                                                            }
                                                        };
                                                        if raw_tok_bal == 0 {
                                                            if pct >= 100 {
                                                                exits.remove_by_ata(&ata);
                                                            }
                                                            return;
                                                        }
                                                        let live_dex_accs = exits
                                                            .get_by_ata(&ata)
                                                            .map(|p| p.dex_accounts)
                                                            .unwrap_or_else(|| pos.dex_accounts.clone());
                                                        let cpi_accounts = build_pumpfun_accounts(
                                                            &live_dex_accs,
                                                            hot_wallet,
                                                            ata,
                                                            token_prog,
                                                        );
                                                        let live_slot = shred.latest_slot();
                                                        info!(
                                                            mint = %mint_log,
                                                            ata = %ata_b58,
                                                            pct,
                                                            raw_tok_bal,
                                                            attempt = attempt + 1,
                                                            "Executing native Pump.fun manual sell (min_sol_output=0)"
                                                        );
                                                        let params = SellTxParams {
                                                            hot_wallet,
                                                            bot_token_account: ata,
                                                            is_token_2022: pos.is_token_2022,
                                                            pre_balance: raw_tok_bal,
                                                            sell_pct: pct,
                                                            min_sol_output: 0,
                                                            current_slot: if live_slot > 0 { live_slot } else { pos.opened_slot },
                                                            close_on_full_exit: close_on_full,
                                                            emergency_non_nonce_blast: false,
                                                            cpi_accounts,
                                                        };
                                                        let _ = exec.execute_sell(params).await;
                                                        if pct >= 100 {
                                                            tokio::time::sleep(Duration::from_millis(1_500)).await;
                                                        }
                                                    }
                                                    if pct >= 100 && fetch_bal().await == Some(0) {
                                                        exits.remove_by_ata(&ata);
                                                    }
                                                });
                                            }
                                            (true, None)
                                        }
                                    }
                                    Err(e) => (false, Some(format!("Invalid mint pubkey: {e}"))),
                                }
                            }
                            _ => (false, Some(format!("Unknown command: {cmd_type}"))),
                        };

                        let ack = json!({ "type": "ack", "id": id, "ok": ok, "error": err_msg });
                        sink.send(Message::Text(ack.to_string().into()))
                            .await
                            .map_err(|e| e.to_string())?;
                    }
                    Ok(Message::Ping(p)) => {
                        let _ = sink.send(Message::Pong(p)).await;
                    }
                    Ok(Message::Close(_)) => return Err("bridge closed by control plane".into()),
                    Err(e) => return Err(e.to_string()),
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args = parse_args();
    let signer = match HotWalletSigner::from_env() {
        Ok(Some(s)) => {
            info!(hot_wallet = %s.pubkey_bs58(), "Loaded HotWalletSigner from environment");
            Some(Arc::new(s))
        }
        Ok(None) => {
            warn!("No WHAL_HOT_WALLET_KEYPAIR set; running in unsigned/shadow-safe mode");
            None
        }
        Err(e) => {
            error!(error = %e, "Failed to parse WHAL_HOT_WALLET_KEYPAIR");
            None
        }
    };
    let hot_wallet_pubkey = signer.as_ref().map(|s| s.pubkey()).unwrap_or([0u8; 32]);

    info!(
        config = ?args.config_path,
        metrics = %args.metrics_bind,
        bridge = %args.bridge_url,
        "Starting whal-engine (E2x1 native Pump.fun copy-trader)"
    );

    let metrics = Arc::new(EngineMetrics::default());
    let breakers = Arc::new(SafetyCircuitBreakers::new(HardSafetyLimits::default()));
    let engine_status = Arc::new(RwLock::new("PAUSED".to_string()));
    let (outbound_tx, _) = broadcast::channel::<Value>(512);

    // Live Ingest (Jito ShredStream + Yellowstone Geyser) & Opportunity Bus
    let ingest = IngestEngine::new(
        ShredStreamConfig {
            endpoint_url: env::var("WHAL_SHREDSTREAM_URL").unwrap_or_default(),
            auth_token: env::var("WHAL_SHREDSTREAM_TOKEN").ok(),
        },
        GeyserConfig {
            grpc_url: env::var("WHAL_GEYSER_URL").unwrap_or_default(),
            x_token: env::var("WHAL_GEYSER_TOKEN").ok(),
        },
        CopyTradeConfig::default(),
        None,
    );
    whal_engine::ingest::shredstream::load_alt_cache_from_disk();
    let _shred_handle = ingest.shredstream.clone().spawn_live();

    let rpc_url = env::var("WHAL_RPC_HTTP_URL")
        .unwrap_or_else(|_| "https://api.mainnet-beta.solana.com".into());

    // Position Tracker & Native v0 Executor
    let exit_engine = Arc::new(ExitEngine::new());
    let nonce_pool = NoncePool::new(vec![]);
    // Attach hot wallet + exit_engine + nonce_pool to Yellowstone Geyser BEFORE spawning so
    // ephemeral token balances & advanced durable nonce hashes arrive at PROCESSED commitment (~400ms).
    ingest
        .geyser
        .attach_hot_wallet_tracker(hot_wallet_pubkey, exit_engine.clone(), nonce_pool.clone());
    let _geyser_handle = ingest.geyser.clone().spawn_live();

    let (exec_tel_tx, mut exec_tel_rx) = mpsc::channel::<ExecutorTelemetryEvent>(256);
    let executor = Arc::new(ExecutorService::with_signer(
        ProgramIds::default(),
        nonce_pool,
        ExecutorRuntimeConfig {
            hot_wallet: hot_wallet_pubkey,
            tx_version: TxVersion::V0,
            v1_config: V1TransactionConfig::default(),
            slippage_bps: 2500,
            landers: vec![],
        },
        exec_tel_tx,
        signer.clone(),
        Some(exit_engine.clone()),
        ingest.curves.clone(),
    ));

    // Isolated Shadow (Paper) Trader — active ONLY when status == SHADOW
    let shadow_exits = Arc::new(ExitEngine::new());
    let shadow_trader = Arc::new(whal_engine::safety::ShadowTrader::new(
        shadow_exits.clone(),
        ingest.curves.clone(),
        rpc_url.clone(),
        outbound_tx.clone(),
        ingest.shredstream.clone(),
    ));
    executor.set_shadow_trader(shadow_trader.clone());
    tokio::spawn(shadow_trader.clone().run_monitor_loop());
    {
        let (shadow_exit_tx, mut shadow_exit_rx) = tokio::sync::mpsc::channel::<(PubkeyBytes, u64)>(32);
        ingest
            .shredstream
            .set_shadow_mirror_exit_watcher(shadow_exits, shadow_exit_tx);
        let st_exit = shadow_trader.clone();
        tokio::spawn(async move {
            while let Some((ata, _sell_slot)) = shadow_exit_rx.recv().await {
                st_exit.on_mirror_exit(ata);
            }
        });
    }

    let _nonce_sync_handle = executor.nonce_pool().spawn_rpc_sync(rpc_url.clone(), 4);
    let _keepalive_handle = executor.clone().spawn_keepalive();
    let _exec_handle = executor.clone().spawn(ingest.bus.subscribe());
    whal_engine::ingest::shredstream::spawn_alt_cache_loader(rpc_url.clone());

    // 0-Slot / 1-Slot Mirrored Watchlist Exit consumer (fires instant 100% Pump.fun sell + closeAccount)
    {
        let (mirror_exit_tx, mut mirror_exit_rx) = tokio::sync::mpsc::channel::<(PubkeyBytes, u64)>(32);
        ingest
            .shredstream
            .set_mirror_exit_watcher(exit_engine.clone(), mirror_exit_tx);
        let dump_exits = exit_engine.clone();
        let dump_balances = ingest.balances.clone();
        let dump_exec = executor.clone();
        let dump_shred = ingest.shredstream.clone();
        let dump_hot = hot_wallet_pubkey;
        let dump_rpc = rpc_url.clone();
        tokio::spawn(async move {
            let http = reqwest::Client::builder()
                .timeout(Duration::from_secs(2))
                .build()
                .unwrap_or_default();
            let mut recent: std::collections::HashMap<PubkeyBytes, u64> = std::collections::HashMap::new();
            while let Some((ata, sell_slot)) = mirror_exit_rx.recv().await {
                let now = now_ms();
                if let Some(&prev) = recent.get(&ata) {
                    if now.saturating_sub(prev) < 2_000 {
                        continue;
                    }
                }
                let Some(mut pos) = dump_exits.get_by_ata(&ata) else { continue; };
                // 0-RPC fast path: check Yellowstone Geyser PROCESSED balance cache first (<10ms)
                if pos.token_balance == 0 {
                    if let Some(bal) = dump_balances.get(&ata).filter(|&b| b > 0) {
                        pos.token_balance = bal;
                        dump_exits.set_token_balance_by_ata(&ata, bal);
                    }
                }
                if pos.token_balance == 0 {
                    // Fallback only if Geyser hasn't pushed yet: poll ephemeral token account up to 6x150ms (900ms)
                    // so 1-slot flips whose buy landed 1 slot after the trigger still catch the token balance.
                    let ata_str = bs58::encode(&ata).into_string();
                    for _ in 0..6 {
                        let req = json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "method": "getAccountInfo",
                            "params": [ata_str, { "encoding": "base64", "commitment": "processed" }]
                        });
                        if let Ok(r) = http.post(&dump_rpc).json(&req).send().await {
                            if let Ok(v) = r.json::<Value>().await {
                                if let Some(b64) = v.pointer("/result/value/data/0").and_then(|x| x.as_str()) {
                                    if let Ok(buf) = base64::engine::general_purpose::STANDARD.decode(b64) {
                                        if buf.len() >= 72 {
                                            let bal = u64::from_le_bytes(buf[64..72].try_into().unwrap_or([0; 8]));
                                            if bal > 0 {
                                                pos.token_balance = bal;
                                                dump_exits.set_token_balance_by_ata(&ata, bal);
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        tokio::time::sleep(Duration::from_millis(150)).await;
                    }
                }
                if pos.token_balance == 0 {
                    continue;
                }
                recent.insert(ata, now);
                let token_prog = if pos.is_token_2022 {
                    TOKEN_2022_PROGRAM_ID
                } else {
                    SPL_TOKEN_PROGRAM_ID
                };
                let live_dex_accs = dump_exits
                    .get_by_ata(&ata)
                    .map(|p| p.dex_accounts)
                    .unwrap_or_else(|| pos.dex_accounts.clone());
                let cpi_accounts = build_pumpfun_accounts(
                    &live_dex_accs,
                    dump_hot,
                    ata,
                    token_prog,
                );
                let emergency_non_nonce_blast = sell_slot <= pos.opened_slot.saturating_add(2);
                info!(
                    mint = %bs58::encode(&pos.mint).into_string(),
                    ata = %bs58::encode(&ata).into_string(),
                    raw_tok_bal = pos.token_balance,
                    emergency_non_nonce_blast,
                    "0-slot / 1-slot WATCHLIST SELL detected -> firing 100% native Pump.fun exit + closeAccount"
                );
                let exec_clone = dump_exec.clone();
                let params = SellTxParams {
                    hot_wallet: dump_hot,
                    bot_token_account: ata,
                    is_token_2022: pos.is_token_2022,
                    pre_balance: pos.token_balance,
                    sell_pct: 100,
                    min_sol_output: 0,
                    current_slot: dump_shred.latest_slot().max(sell_slot),
                    close_on_full_exit: true,
                    emergency_non_nonce_blast,
                    cpi_accounts,
                };
                tokio::spawn(async move {
                    let _ = exec_clone.execute_sell(params).await;
                });
            }
        });
    }

    // 400ms RPC Position Balance + Live `creator_vault` Sync (no TP/SL/TWAP/ladder polling)
    {
        let exit_rpc = rpc_url.clone();
        let exit_mgr = exit_engine.clone();
        let exit_out = outbound_tx.clone();
        tokio::spawn(async move {
            let http = reqwest::Client::builder()
                .timeout(Duration::from_secs(2))
                .build()
                .unwrap_or_default();
            let mut ticker = tokio::time::interval(Duration::from_millis(400));
            let mut zero_ticks: std::collections::HashMap<PubkeyBytes, u8> = std::collections::HashMap::new();
            let mut last_ui: std::collections::HashMap<PubkeyBytes, Value> = std::collections::HashMap::new();
            let mut had_open_positions = false;
            loop {
                ticker.tick().await;
                let open = exit_mgr.list_positions();
                if open.is_empty() {
                    zero_ticks.clear();
                    last_ui.clear();
                    if had_open_positions {
                        had_open_positions = false;
                        let _ = exit_out.send(json!({
                            "type": "event",
                            "event": { "type": "position_updated", "ts": now_ms(), "positions": [] }
                        }));
                    }
                    continue;
                }
                had_open_positions = true;
                let now_secs = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let mut keys: Vec<String> = Vec::with_capacity(open.len() * 2);
                for p in &open {
                    keys.push(bs58::encode(&p.pool_or_curve).into_string());
                    keys.push(bs58::encode(&p.bot_token_account).into_string());
                }
                let req_body = json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "getMultipleAccounts",
                    "params": [keys, { "encoding": "base64", "commitment": "processed" }]
                });
                let vals = match http.post(&exit_rpc).json(&req_body).send().await {
                    Ok(resp) => resp
                        .json::<Value>()
                        .await
                        .ok()
                        .and_then(|b| b.pointer("/result/value").and_then(|v| v.as_array()).cloned())
                        .unwrap_or_default(),
                    Err(_) => continue,
                };
                if vals.len() != keys.len() {
                    continue;
                }
                let mut live_ui_positions: Vec<Value> = Vec::with_capacity(open.len());
                for (i, pos) in open.iter().enumerate() {
                    let ata = pos.bot_token_account;
                    let curve_b64 = vals
                        .get(i * 2)
                        .and_then(|v| v.pointer("/data/0"))
                        .and_then(|v| v.as_str());
                    let price_sol = match curve_b64.and_then(|s| base64::engine::general_purpose::STANDARD.decode(s).ok()) {
                        Some(buf) if buf.len() >= 24 => {
                            // Keep creator_vault synced from live bonding curve (fixes E2x1 Custom: 2006 blind spot)
                            if buf.len() >= 81 {
                                if let Ok(live_creator) = <[u8; 32]>::try_from(&buf[49..81]) {
                                    if live_creator != [0u8; 32] {
                                        let live_vault = whal_engine::ingest::detector::derive_pumpfun_creator_vault(&live_creator);
                                        exit_mgr.sync_creator_vault(&pos.mint, live_vault);
                                    }
                                }
                            }
                            if buf.len() >= 49 && buf[48] == 1 {
                                warn!(
                                    mint = %bs58::encode(&pos.mint).into_string(),
                                    "Pump.fun curve graduated (complete=1) -> releasing monitor slot"
                                );
                                zero_ticks.remove(&ata);
                                last_ui.remove(&ata);
                                exit_mgr.remove_by_ata(&ata);
                                continue;
                            }
                            let v_tokens = u64::from_le_bytes(buf[8..16].try_into().unwrap_or([0; 8])) as f64 / 1e6;
                            let v_sol = u64::from_le_bytes(buf[16..24].try_into().unwrap_or([0; 8]));
                            if v_tokens > 0.0 { (v_sol as f64 / 1e9) / v_tokens } else { 0.0 }
                        }
                        _ => 0.0,
                    };
                    let tok_b64 = vals
                        .get(i * 2 + 1)
                        .and_then(|v| v.pointer("/data/0"))
                        .and_then(|v| v.as_str());
                    let raw_tok_bal: u64 = match tok_b64.and_then(|s| base64::engine::general_purpose::STANDARD.decode(s).ok()) {
                        Some(buf) if buf.len() >= 72 => u64::from_le_bytes(buf[64..72].try_into().unwrap_or([0; 8])),
                        _ => 0,
                    };
                    if raw_tok_bal == 0 {
                        if pos.initial_tokens > 0.0 {
                            let cnt = zero_ticks.entry(ata).or_insert(0);
                            *cnt = cnt.saturating_add(1);
                            if *cnt < 3 {
                                if let Some(prev_val) = last_ui.get(&ata) {
                                    live_ui_positions.push(prev_val.clone());
                                }
                                continue;
                            }
                            zero_ticks.remove(&ata);
                            last_ui.remove(&ata);
                            exit_mgr.remove_by_ata(&ata);
                        } else if now_secs.saturating_sub(pos.opened_at_secs) >= 6 {
                            exit_mgr.remove_by_ata(&ata);
                        }
                        continue;
                    }
                    zero_ticks.remove(&ata);
                    exit_mgr.set_token_balance_by_ata(&ata, raw_tok_bal);
                    let ui_tokens = raw_tok_bal as f64 / 1e6;
                    let init_toks = if pos.initial_tokens > 0.0 { pos.initial_tokens } else { ui_tokens };
                    let ui_price = if price_sol > 0.0 {
                        price_sol
                    } else if init_toks > 0.0 {
                        pos.entry_sol / init_toks
                    } else {
                        0.0
                    };
                    let m = bs58::encode(&pos.mint).into_string();
                    let ata_s = bs58::encode(&ata).into_string();
                    let ui_val = json!({
                        "id": format!("live_{}", &ata_s[..ata_s.len().min(12)]),
                        "mint": m,
                        "symbol": &m[..m.len().min(5)],
                        "venue": pos.venue,
                        "kolId": pos.kol_id,
                        "openedAt": pos.opened_at_secs * 1_000,
                        "openedSlot": pos.opened_slot,
                        "entrySol": pos.entry_sol,
                        "initialTokens": init_toks,
                        "tokens": ui_tokens,
                        "entryPrice": if init_toks > 0.0 { pos.entry_sol / init_toks } else { pos.entry_sol },
                        "price": ui_price,
                        "realizedSol": 0.0,
                        "pendingSell": Value::Null
                    });
                    last_ui.insert(ata, ui_val.clone());
                    live_ui_positions.push(ui_val);
                }
                let _ = exit_out.send(json!({
                    "type": "event",
                    "event": { "type": "position_updated", "ts": now_ms(), "positions": live_ui_positions }
                }));
            }
        });
    }

    // Forward Executor telemetry -> Control Plane bridge
    let exec_out = outbound_tx.clone();
    tokio::spawn(async move {
        while let Some(ev) = exec_tel_rx.recv().await {
            if let Ok(val) = serde_json::to_value(&ev) {
                let _ = exec_out.send(json!({ "type": "event", "event": val }));
            }
        }
    });

    // 30s Signed Jupiter WSOL -> USDC Treasury Sweeper
    let (sweep_tx, mut sweep_rx) = mpsc::channel::<SweepRecord>(64);
    let mut sweeper_cfg = SweeperConfig::default();
    sweeper_cfg.wsol_vault_ata = env_pubkey("WHAL_WSOL_VAULT_ATA");
    sweeper_cfg.hot_wallet_bs58 = signer.as_ref().map(|s| s.pubkey_bs58()).unwrap_or_default();
    sweeper_cfg.rpc_url = rpc_url.clone();
    sweeper_cfg.enabled = signer.is_some() && !sweeper_cfg.hot_wallet_bs58.is_empty();
    let sweeper = Arc::new(TreasurySweeper::with_signer(
        sweeper_cfg,
        ingest.balances.clone(),
        sweep_tx,
        signer.clone(),
    ));
    let _sweep_handle = sweeper.clone().spawn();

    let sweep_out = outbound_tx.clone();
    tokio::spawn(async move {
        while let Some(rec) = sweep_rx.recv().await {
            let _ = sweep_out.send(json!({
                "type": "event",
                "event": { "type": "sweep_executed", "ts": rec.ts, "sweep": rec }
            }));
        }
    });

    // Periodic live slot_tick forwarder
    let slot_out = outbound_tx.clone();
    let shred_ref = ingest.shredstream.clone();
    let geyser_ref = ingest.geyser.clone();
    let slot_nonces = executor.nonce_pool();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(800));
        let mut last_sent = 0u64;
        let mut last_nonce_state: (usize, usize) = (0, 0);
        loop {
            interval.tick().await;
            let nonce_state = (slot_nonces.ready_count(), slot_nonces.len());
            if nonce_state != last_nonce_state && nonce_state.1 > 0 {
                last_nonce_state = nonce_state;
                emit_nonces_event(&slot_nonces, &slot_out);
            }
            let slot = shred_ref.latest_slot().max(geyser_ref.latest_slot());
            if slot > last_sent {
                last_sent = slot;
                let _ = slot_out.send(json!({
                    "type": "event",
                    "event": {
                        "type": "slot_tick",
                        "ts": now_ms(),
                        "chain": {
                            "slot": slot,
                            "shredLatencyMs": 0,
                            "nonces": { "ready": nonce_state.0, "total": nonce_state.1 },
                            "ring": { "used": 0, "size": 64 }
                        }
                    }
                }));
            }
        }
    });

    // 4s Recent Blockhash RPC fallback refresher
    if !rpc_url.is_empty() {
        let bh_exec = executor.clone();
        let bh_rpc = rpc_url.clone();
        tokio::spawn(async move {
            let http = reqwest::Client::new();
            let mut interval = tokio::time::interval(Duration::from_secs(4));
            loop {
                interval.tick().await;
                let body = json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "getLatestBlockhash",
                    "params": [{ "commitment": "processed" }]
                });
                for url in [
                    bh_rpc.as_str(),
                    "https://solana-rpc.publicnode.com",
                    "https://api.mainnet-beta.solana.com",
                ] {
                    if url.trim().is_empty() {
                        continue;
                    }
                    if let Ok(resp) = http.post(url).json(&body).send().await {
                        if !resp.status().is_success() {
                            continue;
                        }
                        if let Ok(v) = resp.json::<Value>().await {
                            if let Some(bh_str) = v.pointer("/result/value/blockhash").and_then(|x| x.as_str()) {
                                if let Ok(bh) = pubkey_from_bs58(bh_str) {
                                    bh_exec.set_recent_blockhash(bh);
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        });
    }

    let bridge_ctx = Arc::new(BridgeContext {
        engine_status,
        executor,
        exit_engine,
        shadow_trader,
        sweeper,
        breakers,
        watchlist: ingest.watchlist.clone(),
        detector: ingest.detector.clone(),
        shredstream: ingest.shredstream.clone(),
        bus: ingest.bus.clone(),
        signer,
        rpc_url,
        default_hot_wallet: hot_wallet_pubkey,
        outbound_tx,
    });
    let metrics_task = tokio::spawn(run_metrics_server(args.metrics_bind, metrics));
    let bridge_task = tokio::spawn(run_bridge_loop(
        args.bridge_url,
        args.bridge_token,
        bridge_ctx,
    ));

    let _ = tokio::signal::ctrl_c().await;
    info!("Received Ctrl+C, shutting down whal-engine");
    metrics_task.abort();
    bridge_task.abort();
}
