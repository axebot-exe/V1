//! Transaction Builder, Dedupe Mutex & Multi-Lander SWQoS Fan-Out (`/engine/src/executor`).

pub mod builder;
pub mod landers;
pub mod nonce;
pub mod quote_pools;
pub mod telemetry;
pub mod wire;

use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, RwLock,
};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, mpsc};
use tracing::{debug, info, warn};

use crate::ingest::{pubkey_to_bs58, PubkeyBytes, TriggerEvent, TriggerKind, Venue};
pub use builder::{
    derive_associated_token_account, derive_ephemeral_seed, derive_seeded_pubkey, AccountMetaSpec,
    BuildVariantParams, BuiltTransaction, InstructionSpec, ProgramIds, TxBuilder, TxVersion,
    V1TransactionConfig, ASSOCIATED_TOKEN_PROGRAM_ID, SPL_TOKEN_PROGRAM_ID, SYSTEM_PROGRAM_ID,
    TOKEN_2022_PROGRAM_ID,
};
pub use landers::{BurstDispatchSummary, LanderConfig, LanderFanOut, LanderId, VariantDispatch};
pub use nonce::{NonceAccount, NoncePool};
pub use telemetry::{BurstFeedPayload, ExecutorTelemetryEvent, RevertBreakdown};
pub use wire::{serialize_and_sign_tx, sign_serialized_tx_base64, HotWalletSigner};

#[derive(Debug, Clone)]
pub struct ExecutorRuntimeConfig {
    pub hot_wallet: PubkeyBytes,
    pub tx_version: TxVersion,
    pub v1_config: V1TransactionConfig,
    pub lookup_tables: Vec<PubkeyBytes>,
    pub buy_slot_ttl: u64,
    pub slippage_bps: u64,
    pub landers: Vec<LanderConfig>,
}

/// Consumes `TriggerEvent`s from Step 7's `OpportunityBus`, builds distinct-signature
/// v1/v0 transactions, fans out concurrently across all enabled SWQoS landers, and
/// emits `burst_dispatched` and `tx_landed` telemetry to Step 3.
pub struct ExecutorService {
    fanout: Arc<LanderFanOut>,
    cfg: Arc<RwLock<ExecutorRuntimeConfig>>,
    shadow_mode: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    telemetry_tx: mpsc::Sender<ExecutorTelemetryEvent>,
    exit_engine: Option<Arc<crate::exits::ExitEngine>>,
    shadow_trader: RwLock<Option<Arc<crate::safety::ShadowTrader>>>,
    recent_buy_mints: dashmap::DashMap<PubkeyBytes, u64>,
    mint_loss_cooldowns: dashmap::DashMap<PubkeyBytes, u64>,
    mint_loss_cooldown_ms: AtomicU64,
    mode_c_min_real_sol_lamports: AtomicU64,
    launch_max_real_sol_lamports: AtomicU64,
}

fn mint_cooldowns_path() -> String {
    std::env::var("WHAL_MINT_COOLDOWNS_FILE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "/opt/whal-bot/.mint_cooldowns.json".to_string())
}

impl ExecutorService {
    pub fn new(
        programs: ProgramIds,
        nonces: NoncePool,
        cfg: ExecutorRuntimeConfig,
        telemetry_tx: mpsc::Sender<ExecutorTelemetryEvent>,
    ) -> Self {
        Self::with_signer(programs, nonces, cfg, telemetry_tx, None, None)
    }

    pub fn with_signer(
        programs: ProgramIds,
        nonces: NoncePool,
        cfg: ExecutorRuntimeConfig,
        telemetry_tx: mpsc::Sender<ExecutorTelemetryEvent>,
        signer: Option<Arc<HotWalletSigner>>,
        exit_engine: Option<Arc<crate::exits::ExitEngine>>,
    ) -> Self {
        let builder = Arc::new(TxBuilder::new(programs));
        let fanout = Arc::new(LanderFanOut::with_signer(builder, nonces, signer));
        Self {
            fanout,
            cfg: Arc::new(RwLock::new(cfg)),
            shadow_mode: Arc::new(AtomicBool::new(false)),
            paused: Arc::new(AtomicBool::new(true)),
            telemetry_tx,
            exit_engine,
            shadow_trader: RwLock::new(None),
            recent_buy_mints: dashmap::DashMap::new(),
            mint_loss_cooldowns: Self::load_mint_cooldowns(),
            mint_loss_cooldown_ms: AtomicU64::new(900_000),
            mode_c_min_real_sol_lamports: AtomicU64::new(3_000_000_000),
            launch_max_real_sol_lamports: AtomicU64::new(30_000_000_000),
        }
    }

    fn load_mint_cooldowns() -> dashmap::DashMap<PubkeyBytes, u64> {
        let map = dashmap::DashMap::new();
        let path = mint_cooldowns_path();
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return map;
        };
        let Ok(parsed) = serde_json::from_str::<std::collections::HashMap<String, u64>>(&raw) else {
            return map;
        };
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        for (k, ts) in parsed {
            if now_ms.saturating_sub(ts) < 7_200_000 {
                if let Ok(bytes) = bs58::decode(&k).into_vec() {
                    if bytes.len() == 32 {
                        let mut pk = [0u8; 32];
                        pk.copy_from_slice(&bytes);
                        map.insert(pk, ts);
                    }
                }
            }
        }
        info!(loaded = map.len(), "Loaded persistent per-mint loss cooldowns");
        map
    }

    fn persist_mint_cooldowns(&self) {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let ttl_ms = self.mint_loss_cooldown_ms.load(Ordering::Relaxed).max(900_000);
        let mut out = std::collections::HashMap::new();
        for entry in self.mint_loss_cooldowns.iter() {
            if now_ms.saturating_sub(*entry.value()) < ttl_ms {
                out.insert(pubkey_to_bs58(entry.key()), *entry.value());
            }
        }
        if let Ok(json) = serde_json::to_string(&out) {
            let path = mint_cooldowns_path();
            let uniq = std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            std::thread::spawn(move || {
                if let Some(parent) = std::path::Path::new(&path).parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let tmp = format!("{path}.{}.{uniq}.tmp", std::process::id());
                if std::fs::write(&tmp, json).is_ok() {
                    let _ = std::fs::rename(&tmp, &path);
                }
            });
        }
    }

    pub fn clear_recent_buy_mint(&self, mint: &PubkeyBytes) {
        self.recent_buy_mints.remove(mint);
    }

    pub fn set_mint_loss_cooldown_secs(&self, secs: u64) {
        self.mint_loss_cooldown_ms
            .store(secs.min(7_200) * 1_000, Ordering::Relaxed);
    }

    pub fn set_mode_c_min_real_sol_lamports(&self, lamports: u64) {
        self.mode_c_min_real_sol_lamports
            .store(lamports, Ordering::Relaxed);
        self.fanout.set_mode_c_min_real_sol_lamports(lamports);
    }

    pub fn mode_c_min_real_sol_lamports(&self) -> u64 {
        self.mode_c_min_real_sol_lamports.load(Ordering::Relaxed)
    }

    pub fn set_launch_max_real_sol_lamports(&self, lamports: u64) {
        self.launch_max_real_sol_lamports
            .store(lamports, Ordering::Relaxed);
        self.fanout.set_launch_max_real_sol_lamports(lamports);
    }

    pub fn launch_max_real_sol_lamports(&self) -> u64 {
        self.launch_max_real_sol_lamports.load(Ordering::Relaxed)
    }

    pub fn record_mint_loss_cooldown(&self, mint: PubkeyBytes) {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        self.mint_loss_cooldowns.insert(mint, now_ms);
        if self.mint_loss_cooldowns.len() > 2_000 {
            let ttl_ms = self.mint_loss_cooldown_ms.load(Ordering::Relaxed).max(900_000);
            self.mint_loss_cooldowns
                .retain(|_, &mut t| now_ms.saturating_sub(t) < ttl_ms);
        }
        self.persist_mint_cooldowns();
    }

    pub fn nonce_pool(&self) -> NoncePool {
        self.fanout.nonce_pool()
    }

    pub fn set_recent_blockhash(&self, hash: [u8; 32]) {
        self.fanout.set_recent_blockhash(hash);
    }

    pub fn programs(&self) -> &ProgramIds {
        self.fanout.programs()
    }

    pub fn hot_wallet(&self) -> PubkeyBytes {
        self.cfg.read().map(|c| c.hot_wallet).unwrap_or([0u8; 32])
    }

    pub fn runtime_config(&self) -> ExecutorRuntimeConfig {
        self.cfg.read().expect("executor config lock").clone()
    }

    pub fn set_shadow_trader(&self, trader: Arc<crate::safety::ShadowTrader>) {
        if let Ok(mut g) = self.shadow_trader.write() {
            *g = Some(trader);
        }
    }

    /// Pre-warms HTTP/TCP/TLS connections to all enabled SWQoS landers every 5s
    /// (`lander.fanout` concurrent sockets per host; Jito capped at 1 for 1 req/s limit)
    /// and ALWAYS drains response bodies so `reqwest`/`hyper` returns warm sockets to the pool.
    pub fn spawn_keepalive(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let client = self.fanout.http_client();
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(5));
            loop {
                ticker.tick().await;
                let targets: Vec<(String, usize)> = self
                    .cfg
                    .read()
                    .map(|c| {
                        c.landers
                            .iter()
                            .filter(|l| l.enabled && l.fanout > 0 && !l.endpoint_url.trim().is_empty() && l.id != LanderId::Jito)
                            .map(|l| (l.endpoint_url.clone(), l.fanout.clamp(1, 5)))
                            .collect()
                    })
                    .unwrap_or_default();
                for (url, conns) in targets {
                    let ping_url = if url.contains("blockrazor.xyz") {
                        url.replace("/sendTransaction", "/health")
                    } else if url.contains("nozomi.temporal.xyz") {
                        let base = url.split('?').next().unwrap_or(&url).trim_end_matches('/');
                        format!("{base}/ping")
                    } else {
                        url
                    };
                    for _ in 0..conns {
                        let c = client.clone();
                        let u = ping_url.clone();
                        tokio::spawn(async move {
                            if let Ok(resp) = c.get(&u).send().await {
                                // CRITICAL: drain body so hyper keeps the TCP/TLS socket alive in the pool.
                                let _ = resp.bytes().await;
                            }
                        });
                    }
                }
            }
        })
    }

    /// Executes a Lighthouse-protected percentage sell (`whal-sell-router` + optional `CloseAccount`)
    /// across all enabled SWQoS landers.
    pub async fn execute_sell(&self, params: crate::exits::SellTxParams) -> BurstDispatchSummary {
        let cfg = self.cfg.read().expect("executor config lock").clone();
        let shadow = self.shadow_mode.load(Ordering::Relaxed);
        let sell_ixs = crate::exits::build_protected_sell_instructions(&params);
        let variants = self.fanout.build_sell_variants(
            &sell_ixs,
            &cfg.landers,
            cfg.hot_wallet,
            params.bot_token_account,
            cfg.tx_version,
            cfg.v1_config,
            &cfg.lookup_tables,
        );
        let summary = self.fanout.fan_out(params.current_slot, variants, shadow).await;
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let outcome = if shadow {
            "shadow"
        } else if summary.winner.is_some() {
            "filled"
        } else {
            "missed"
        };
        let _ = self.telemetry_tx.try_send(ExecutorTelemetryEvent::TxLanded {
            ts,
            burst_id: format!("sell_{:x}_{}", params.current_slot, ts & 0xFFFF),
            slot: params.current_slot,
            outcome,
            lander: summary.winner,
            signature: summary.winning_signature.clone(),
        });
        summary
    }

    pub fn set_shadow_mode(&self, enabled: bool) {
        self.shadow_mode.store(enabled, Ordering::Relaxed);
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
    }

    pub fn hot_reload(&self, next: ExecutorRuntimeConfig) {
        if let Ok(mut g) = self.cfg.write() {
            *g = next;
        }
    }

    /// Runs the consumer loop reading `TriggerEvent`s from the Step 7 `OpportunityBus`.
    pub fn spawn(
        self: Arc<Self>,
        mut rx: broadcast::Receiver<TriggerEvent>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            info!("ExecutorService subscribed to OpportunityBus");
            loop {
                match rx.recv().await {
                    Ok(trigger) => {
                        let svc = self.clone();
                        tokio::spawn(async move { svc.execute_trigger(trigger).await });
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!(skipped, "ExecutorService lagged behind OpportunityBus");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        })
    }

    pub async fn execute_trigger(&self, trigger: TriggerEvent) -> BurstDispatchSummary {
        if self.paused.load(Ordering::Relaxed) {
            return BurstDispatchSummary {
                slot: trigger.trigger_slot,
                total_sent: 0,
                accepted: 0,
                winner: None,
                winning_signature: None,
                results: Vec::new(),
            };
        }
        // Per-mint re-entry cooldown:
        // - Mode C (creator_buyback): 30 min (prevents volume-bot 12s repeat farming like 5rMHZ x4)
        // - Mode A (KOL): 5 min (prevents slow KOL DCA repeat entries like FsptC x5)
        // - Mode B (Launch): 60s
        let dedupe_ms: u64 = match &trigger.kind {
            TriggerKind::KolBuy { kol_id, .. } if kol_id == "creator_buyback" => 1_800_000,
            TriggerKind::KolBuy { .. } => 300_000,
            TriggerKind::ZeroBlockLaunch { .. } => 60_000,
        };
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let loss_cd_ms = self.mint_loss_cooldown_ms.load(Ordering::Relaxed);
        if loss_cd_ms > 0 {
            if let Some(loss_ts) = self.mint_loss_cooldowns.get(&trigger.mint) {
                let elapsed = now_ms.saturating_sub(*loss_ts);
                if elapsed < loss_cd_ms {
                    debug!(
                        mint = %pubkey_to_bs58(&trigger.mint),
                        remaining_secs = (loss_cd_ms - elapsed) / 1_000,
                        "cooldown_blocked"
                    );
                    return BurstDispatchSummary {
                        slot: trigger.trigger_slot,
                        total_sent: 0,
                        accepted: 0,
                        winner: None,
                        winning_signature: None,
                        results: Vec::new(),
                    };
                }
            }
        }
        if let Some(prev) = self.recent_buy_mints.get(&trigger.mint) {
            if now_ms.saturating_sub(*prev) < dedupe_ms {
                return BurstDispatchSummary {
                    slot: trigger.trigger_slot,
                    total_sent: 0,
                    accepted: 0,
                    winner: None,
                    winning_signature: None,
                    results: Vec::new(),
                };
            }
        }
        let shadow = self.shadow_mode.load(Ordering::Relaxed);
        if shadow {
            let shadow_blocked = self
                .shadow_trader
                .read()
                .ok()
                .and_then(|g| g.as_ref().cloned())
                .map(|st| {
                    let ex = st.exits();
                    ex.list_positions().len() >= 5 || ex.get_position(&trigger.mint).is_some()
                })
                .unwrap_or(false);
            if shadow_blocked {
                return BurstDispatchSummary {
                    slot: trigger.trigger_slot,
                    total_sent: 0,
                    accepted: 0,
                    winner: None,
                    winning_signature: None,
                    results: Vec::new(),
                };
            }
        } else if let Some(exits) = &self.exit_engine {
            // Only count on-chain confirmed positions (`token_balance > 0`) toward the max-5 cap
            // so strict Slot-0 Custom(6001) reverts never lock out subsequent launches.
            let confirmed_open = exits
                .list_positions()
                .iter()
                .filter(|p| p.token_balance > 0)
                .count();
            if confirmed_open >= 5 || exits.get_position(&trigger.mint).is_some() {
                return BurstDispatchSummary {
                    slot: trigger.trigger_slot,
                    total_sent: 0,
                    accepted: 0,
                    winner: None,
                    winning_signature: None,
                    results: Vec::new(),
                };
            }
        }
        self.recent_buy_mints.insert(trigger.mint, now_ms);
        if self.recent_buy_mints.len() > 2_000 {
            self.recent_buy_mints.retain(|_, &mut t| now_ms.saturating_sub(t) < 1_800_000);
        }
        let cfg = self.cfg.read().expect("executor config lock").clone();
        let variants = self.fanout.build_variants(
            &trigger,
            &cfg.landers,
            cfg.hot_wallet,
            cfg.tx_version,
            cfg.v1_config,
            &cfg.lookup_tables,
            cfg.buy_slot_ttl,
            cfg.slippage_bps,
        );

        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let burst_id = format!("ev_{:x}_{}", trigger.trigger_slot, ts & 0xFFFF);
        let (kind_str, kol_id, size_sol, trigger_symbol) = match &trigger.kind {
            TriggerKind::KolBuy { kol_id, buy_size_lamports, .. } => (
                "kol_buy",
                Some(kol_id.clone()),
                *buy_size_lamports as f64 / 1_000_000_000.0,
                String::new(),
            ),
            TriggerKind::ZeroBlockLaunch { dev_buy_lamports, symbol, .. } => (
                "launch",
                None,
                *dev_buy_lamports as f64 / 1_000_000_000.0,
                symbol.clone(),
            ),
        };

        let ephemeral_ata = variants
            .first()
            .map(|v| v.tx.ephemeral_token_account)
            .unwrap_or([0u8; 32]);
        // Pre-register position BEFORE fan_out so LocalShred 0-block Dev-Dump protection is active during Slots +1/+2.
        let is_token_2022 = match trigger.venue {
            Venue::PumpSwap | Venue::RaydiumLaunchLab => {
                trigger.dex_accounts.get(11) == Some(&TOKEN_2022_PROGRAM_ID)
            }
            _ => trigger.dex_accounts.get(8) == Some(&TOKEN_2022_PROGRAM_ID),
        };
        let token_program = if is_token_2022 {
            TOKEN_2022_PROGRAM_ID
        } else {
            SPL_TOKEN_PROGRAM_ID
        };
        let tp_order = if !shadow {
            self.exit_engine.as_ref().and_then(|exits| {
                let high_conviction = matches!(trigger.kind, TriggerKind::KolBuy { .. });
                exits.register_position(
                    crate::exits::ManagedPosition {
                        mint: trigger.mint,
                        pool_or_curve: trigger.pool_pda,
                        bot_token_account: ephemeral_ata,
                        venue: trigger.venue,
                        is_token_2022,
                        opened_at_secs: ts / 1_000,
                        opened_slot: trigger.trigger_slot,
                        entry_price_sol: size_sol,
                        token_balance: 0,
                        initial_tokens: 0.0,
                        peak_price_sol: 0.0,
                        breakeven_armed: false,
                        instant_tp_fired: false,
                        dex_accounts: trigger.dex_accounts.clone(),
                        same_slot_tp_fired: false,
                        fired_steps: vec![],
                        creator: match &trigger.kind {
                            TriggerKind::ZeroBlockLaunch { creator, .. } => Some(*creator),
                            TriggerKind::KolBuy { kol_wallet, .. } => Some(*kol_wallet),
                        },
                        kol_id: match &trigger.kind {
                            TriggerKind::KolBuy { kol_id, .. } => Some(kol_id.clone()),
                            TriggerKind::ZeroBlockLaunch { .. } => None,
                        },
                    },
                    high_conviction,
                )
            })
        } else {
            None
        };

        let summary = self.fanout.fan_out(trigger.trigger_slot, variants, shadow).await;
        if shadow {
            if let Ok(g) = self.shadow_trader.read() {
                if let Some(st) = g.as_ref() {
                    st.on_shadow_trigger(trigger.clone(), cfg.clone(), summary.total_sent);
                }
            }
        }
        let outcome = if shadow {
            "shadow"
        } else if summary.winner.is_some() {
            "filled"
        } else {
            "missed"
        };

        if summary.winner.is_none() && !shadow {
            if let Some(exits) = &self.exit_engine {
                exits.remove_position(&trigger.mint);
            }
        }

        if summary.winner.is_some() && !shadow {
            if self.exit_engine.is_some() {
                // Note: live UI `position_updated` is emitted by the 1s on-chain ExitEngine monitor
                // ONLY once `raw_tok_bal > 0` is confirmed on-chain (prevents ghost positions when a Jito TX reverts).

                // Fhbh1D same-slot 25% opening TP1 via Program #4 percentage sell router (skipped in direct native mode until token balance is read)
                static DIRECT_NATIVE_DEX: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                let direct_native = *DIRECT_NATIVE_DEX.get_or_init(|| {
                    std::env::var("WHAL_DIRECT_NATIVE_DEX")
                        .ok()
                        .map(|v| matches!(v.trim(), "1" | "true" | "TRUE"))
                        .unwrap_or(false)
                });
                if !direct_native {
                    if let Some(order) = tp_order {
                        let progs = self.fanout.programs();
                        let target_dex = match trigger.venue {
                            Venue::PumpFun => progs.pumpfun_program,
                            Venue::PumpSwap => progs.pumpswap_program,
                            Venue::RaydiumLaunchLab | Venue::RaydiumCpmm => progs.launchlab_program,
                        };
                        let cpi_accounts = builder::build_venue_cpi_accounts(
                            trigger.venue,
                            &trigger.dex_accounts,
                            cfg.hot_wallet,
                            ephemeral_ata,
                            None,
                            token_program,
                        );
                        let sell_params = crate::exits::SellTxParams {
                            sell_router_program: progs.sell_router_program,
                            target_dex_program: target_dex,
                            venue: trigger.venue,
                            hot_wallet: cfg.hot_wallet,
                            bot_token_account: ephemeral_ata,
                            pool_or_curve: trigger.pool_pda,
                            is_token_2022,
                            pre_balance: 0,
                            sell_pct: order.sell_pct,
                            min_quote_out: 1,
                            min_liquidity_floor_lamports: 5_000_000_000,
                            current_slot: trigger.trigger_slot,
                            close_on_full_exit: order.close_account,
                            cpi_accounts,
                        };
                        let _ = self.execute_sell(sell_params).await;
                    }
                }
            }
        }

        let _ = self.telemetry_tx.try_send(ExecutorTelemetryEvent::BurstDispatched {
            ts,
            burst: BurstFeedPayload {
                id: burst_id.clone(),
                ts,
                slot: trigger.trigger_slot,
                kind: kind_str,
                kol_id,
                mint: pubkey_to_bs58(&trigger.mint),
                symbol: if trigger_symbol.is_empty() {
                    let m = pubkey_to_bs58(&trigger.mint);
                    m[..m.len().min(5)].to_string()
                } else {
                    trigger_symbol.clone()
                },
                venue: trigger.venue,
                size_sol,
                fanout: summary.total_sent,
                winner: summary.winner,
                signature: summary.winning_signature.clone(),
                cu_used: 0,
                reverts: RevertBreakdown::default(),
                outcome,
                note: if shadow { Some("Shadow mode: simulated, nothing sent".into()) } else { None },
            },
        });

        let _ = self.telemetry_tx.try_send(ExecutorTelemetryEvent::TxLanded {
            ts,
            burst_id,
            slot: trigger.trigger_slot,
            outcome,
            lander: summary.winner,
            signature: summary.winning_signature.clone(),
        });

        summary
    }
}
