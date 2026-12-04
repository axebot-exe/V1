//! Native Solana v0 Transaction Builder, Shared-Nonce Dedupe & Multi-Lander Fan-Out (`/engine/src/executor`).

pub mod builder;
pub mod landers;
pub mod nonce;
pub mod telemetry;
pub mod wire;

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, RwLock,
};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, mpsc};
use tracing::{info, warn};

use crate::ingest::{pubkey_to_bs58, CurveCache, PubkeyBytes, TriggerEvent, TriggerKind};
pub use builder::{
    build_pumpfun_accounts, derive_seeded_pubkey, generate_random_ephemeral_seed, AccountMetaSpec,
    BuildVariantParams, BuiltTransaction, InstructionSpec, ProgramIds, TxBuilder, TxVersion,
    V1TransactionConfig, ASSOCIATED_TOKEN_PROGRAM_ID, DEFAULT_COMPUTE_UNIT_LIMIT,
    SPL_TOKEN_PROGRAM_ID, SYSTEM_PROGRAM_ID, TOKEN_2022_PROGRAM_ID,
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
    pub slippage_bps: u64,
    pub landers: Vec<LanderConfig>,
}

/// Consumes Pump.fun copy-trade `TriggerEvent`s from `OpportunityBus`, builds shared-nonce
/// native v0 transactions, fans out across all enabled SWQoS landers, and emits telemetry.
pub struct ExecutorService {
    fanout: Arc<LanderFanOut>,
    cfg: Arc<RwLock<ExecutorRuntimeConfig>>,
    shadow_mode: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    telemetry_tx: mpsc::Sender<ExecutorTelemetryEvent>,
    exit_engine: Option<Arc<crate::exits::ExitEngine>>,
    curves: CurveCache,
    shadow_trader: RwLock<Option<Arc<crate::safety::ShadowTrader>>>,
}

impl ExecutorService {
    pub fn new(
        programs: ProgramIds,
        nonces: NoncePool,
        cfg: ExecutorRuntimeConfig,
        telemetry_tx: mpsc::Sender<ExecutorTelemetryEvent>,
    ) -> Self {
        Self::with_signer(programs, nonces, cfg, telemetry_tx, None, None, CurveCache::new())
    }

    pub fn with_signer(
        programs: ProgramIds,
        nonces: NoncePool,
        cfg: ExecutorRuntimeConfig,
        telemetry_tx: mpsc::Sender<ExecutorTelemetryEvent>,
        signer: Option<Arc<HotWalletSigner>>,
        exit_engine: Option<Arc<crate::exits::ExitEngine>>,
        curves: CurveCache,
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
            curves,
            shadow_trader: RwLock::new(None),
        }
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

    /// Pre-warms HTTP/TCP/TLS connections to all enabled SWQoS landers every 5s.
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
                                let _ = resp.bytes().await;
                            }
                        });
                    }
                }
            }
        })
    }

    /// Executes a native Pump.fun 100% sell + `closeAccount` across all enabled SWQoS landers
    /// sharing a single durable nonce.
    pub async fn execute_sell(&self, params: crate::exits::SellTxParams) -> BurstDispatchSummary {
        let cfg = self.cfg.read().expect("executor config lock").clone();
        let shadow = self.shadow_mode.load(Ordering::Relaxed);
        let sell_ixs = crate::exits::build_native_sell_instructions(&params);
        let variants = self.fanout.build_sell_variants(
            &sell_ixs,
            &cfg.landers,
            cfg.hot_wallet,
            params.bot_token_account,
            cfg.v1_config,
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

    /// Runs the consumer loop reading `TriggerEvent`s from `OpportunityBus`.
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

        // E2x1 allows re-entry on the same token (e.g. 4x cycles on 9DH6VuBm87op);
        // only block if we currently hold an active open position on this exact mint.
        let shadow = self.shadow_mode.load(Ordering::Relaxed);
        if shadow {
            let already_open = self
                .shadow_trader
                .read()
                .ok()
                .and_then(|g| g.as_ref().cloned())
                .map(|st| st.exits().get_position(&trigger.mint).is_some())
                .unwrap_or(false);
            if already_open {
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
            if exits.get_position(&trigger.mint).is_some() {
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

        let cfg = self.cfg.read().expect("executor config lock").clone();
        let variants = self.fanout.build_variants(
            &trigger,
            &cfg.landers,
            cfg.hot_wallet,
            cfg.v1_config,
            cfg.slippage_bps,
            Some(&self.curves),
        );

        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let burst_id = format!("ev_{:x}_{}", trigger.trigger_slot, ts & 0xFFFF);
        let (kol_id, kol_wallet, size_sol) = match &trigger.kind {
            TriggerKind::KolBuy {
                kol_id,
                kol_wallet,
                buy_size_lamports,
                ..
            } => (
                Some(kol_id.clone()),
                Some(*kol_wallet),
                *buy_size_lamports as f64 / 1_000_000_000.0,
            ),
        };

        let ephemeral_ata = variants
            .first()
            .map(|v| v.tx.ephemeral_token_account)
            .unwrap_or([0u8; 32]);
        let is_token_2022 = trigger.dex_accounts.get(8) == Some(&TOKEN_2022_PROGRAM_ID);

        // Pre-register position BEFORE fan_out so 0-slot / 1-slot mirror exits are armed immediately.
        if !shadow {
            if let Some(exits) = &self.exit_engine {
                exits.register_position(crate::exits::ManagedPosition {
                    mint: trigger.mint,
                    pool_or_curve: trigger.pool_pda,
                    bot_token_account: ephemeral_ata,
                    venue: trigger.venue,
                    is_token_2022,
                    opened_at_secs: ts / 1_000,
                    opened_slot: trigger.trigger_slot,
                    entry_sol: size_sol,
                    token_balance: 0,
                    initial_tokens: 0.0,
                    dex_accounts: trigger.dex_accounts.clone(),
                    kol_wallet,
                    kol_id: kol_id.clone(),
                });
            }
        }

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

        let mint_str = pubkey_to_bs58(&trigger.mint);
        let _ = self.telemetry_tx.try_send(ExecutorTelemetryEvent::BurstDispatched {
            ts,
            burst: BurstFeedPayload {
                id: burst_id.clone(),
                ts,
                slot: trigger.trigger_slot,
                kind: "kol_buy",
                kol_id,
                mint: mint_str.clone(),
                symbol: mint_str[..mint_str.len().min(5)].to_string(),
                venue: trigger.venue,
                size_sol,
                fanout: summary.total_sent,
                winner: summary.winner,
                signature: summary.winning_signature.clone(),
                cu_used: 0,
                reverts: RevertBreakdown::default(),
                outcome,
                note: if shadow {
                    Some("Shadow mode: simulated, nothing sent".into())
                } else {
                    None
                },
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
