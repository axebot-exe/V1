//! Multi-Lander Concurrent SWQoS Fan-Out Engine.
//!
//! Keeps the existing 9-provider SWQoS landing stack intact (Jito, Temporal/Nozomi, Stellium,
//! LandX, Bloom/BlockRazor, Astralane, Glaive, Speed/FastLanes, Direct TPU) while driving
//! `E2x1`-style shared-nonce native v0 transactions so strictly one racing tx lands per trade.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use serde::{Deserialize, Serialize};
use tokio::task::JoinSet;
use tracing::{debug, info};

use crate::ingest::{CurveCache, PubkeyBytes, TriggerEvent, TriggerKind};
use super::builder::{
    generate_random_ephemeral_seed, BuildVariantParams, BuiltTransaction, TxBuilder,
    V1TransactionConfig, DEFAULT_COMPUTE_UNIT_LIMIT, TOKEN_2022_PROGRAM_ID,
};
use super::nonce::NoncePool;
use super::wire::{serialize_and_sign_tx, HotWalletSigner};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LanderId {
    Jito,
    HeliusSender,
    Nozomi,
    Stellium,
    Landx,
    Bloom,
    Astralane,
    Glaive,
    Fastlanes,
    Tpu,
}

#[derive(Debug, Clone)]
pub struct LanderConfig {
    pub id: LanderId,
    pub enabled: bool,
    pub endpoint_url: String,
    pub auth_token: Option<String>,
    pub tip_accounts: Vec<PubkeyBytes>,
    pub min_tip_lamports: u64,
    pub max_tip_lamports: u64,
    pub fanout: usize,
}

#[derive(Debug, Clone)]
pub struct VariantDispatch {
    pub lander: LanderId,
    pub variant_idx: usize,
    pub endpoint_url: String,
    pub auth_token: Option<String>,
    pub tip_lamports: u64,
    pub delay_ms: u64,
    pub tx: BuiltTransaction,
}

#[derive(Debug, Clone)]
pub struct VariantSubmitResult {
    pub lander: LanderId,
    pub variant_idx: usize,
    pub accepted: bool,
    pub signature: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct BurstDispatchSummary {
    pub slot: u64,
    pub total_sent: usize,
    pub accepted: usize,
    pub winner: Option<LanderId>,
    pub winning_signature: Option<String>,
    pub results: Vec<VariantSubmitResult>,
}

pub struct LanderFanOut {
    builder: Arc<TxBuilder>,
    nonces: NoncePool,
    http: reqwest::Client,
    signer: Option<Arc<HotWalletSigner>>,
    recent_blockhash: Arc<std::sync::RwLock<[u8; 32]>>,
    tip_cursor: AtomicUsize,
}

impl LanderFanOut {
    pub fn new(builder: Arc<TxBuilder>, nonces: NoncePool) -> Self {
        Self::with_signer(builder, nonces, None)
    }

    pub fn with_signer(
        builder: Arc<TxBuilder>,
        nonces: NoncePool,
        signer: Option<Arc<HotWalletSigner>>,
    ) -> Self {
        let http = reqwest::Client::builder()
            .tcp_nodelay(true)
            .tcp_keepalive(std::time::Duration::from_secs(15))
            .pool_idle_timeout(std::time::Duration::from_secs(90))
            .pool_max_idle_per_host(32)
            .timeout(std::time::Duration::from_secs(4))
            .build()
            .unwrap_or_default();
        Self {
            builder,
            nonces,
            http,
            signer,
            recent_blockhash: Arc::new(std::sync::RwLock::new([0u8; 32])),
            tip_cursor: AtomicUsize::new(0),
        }
    }

    pub fn set_recent_blockhash(&self, hash: [u8; 32]) {
        if let Ok(mut g) = self.recent_blockhash.write() {
            *g = hash;
        }
    }

    /// Acquires ONE durable nonce for the entire racing burst (shared across all landers
    /// so the first tx to land advances the nonce and invalidates all losing duplicates).
    fn resolve_shared_nonce_or_blockhash(&self) -> Option<(PubkeyBytes, [u8; 32])> {
        if let Some(n) = self.nonces.next_ready() {
            return Some((n.pubkey, n.nonce_hash));
        }
        let bh = self.recent_blockhash.read().map(|g| *g).unwrap_or([0u8; 32]);
        if bh != [0u8; 32] {
            Some(([0u8; 32], bh))
        } else {
            None
        }
    }

    pub fn nonce_pool(&self) -> NoncePool {
        self.nonces.clone()
    }

    pub fn programs(&self) -> &super::builder::ProgramIds {
        self.builder.programs()
    }

    pub fn http_client(&self) -> reqwest::Client {
        self.http.clone()
    }

    /// Generates distinct-signature native Pump.fun sell variants across ALL enabled landers
    /// (4-way `E2x1` race: Direct SWQoS / TPU at 12M uL/CU with 0 tip + tipped relays
    /// Astralane / Helius Sender / Jito at 1M uL/CU + 0.001–0.0011 SOL tip).
    ///
    /// - Normal exit (`emergency_non_nonce == false`): shares ONE durable nonce across all copies.
    /// - Emergency 1-slot flip (`emergency_non_nonce == true`): omits `advanceNonce` and blasts
    ///   recent-blockhash copies simultaneously so it never stalls on nonce contention.
    #[allow(clippy::too_many_arguments)]
    pub fn build_sell_variants(
        &self,
        sell_ixs: &[super::builder::InstructionSpec],
        landers: &[LanderConfig],
        hot_wallet: PubkeyBytes,
        bot_token_account: PubkeyBytes,
        base_v1_cfg: V1TransactionConfig,
        emergency_non_nonce: bool,
    ) -> Vec<VariantDispatch> {
        let (nonce_pubkey, nonce_hash) = if emergency_non_nonce {
            let bh = self.recent_blockhash.read().map(|g| *g).unwrap_or([0u8; 32]);
            if bh != [0u8; 32] {
                ([0u8; 32], bh)
            } else {
                let Some(pair) = self.resolve_shared_nonce_or_blockhash() else {
                    return Vec::new();
                };
                pair
            }
        } else {
            let Some(pair) = self.resolve_shared_nonce_or_blockhash() else {
                return Vec::new();
            };
            pair
        };

        let cu_limit = if base_v1_cfg.compute_unit_limit > 0 {
            base_v1_cfg.compute_unit_limit
        } else {
            DEFAULT_COMPUTE_UNIT_LIMIT
        };
        let base_micro_lamports = base_v1_cfg
            .priority_fee_lamports
            .max(100_000)
            .saturating_mul(1_000_000)
            / (cu_limit.max(1) as u64);

        let tip_base = self.tip_cursor.fetch_add(1, Ordering::Relaxed);
        let mut variants = Vec::new();
        for (lander_idx, lander) in landers.iter().enumerate() {
            // 4-way E2x1 sell race: Direct SWQoS / TPU (12M uL/CU, 0 tip) + tipped relays (Astralane / Helius / Jito).
            if !lander.enabled || lander.fanout == 0 {
                continue;
            }
            let is_tpu = lander.id == LanderId::Tpu;
            let sell_fanout = if lander.id == LanderId::Jito {
                1
            } else {
                lander.fanout.min(2)
            };
            for idx in 0..sell_fanout {
                let tip_account = if is_tpu || lander.tip_accounts.is_empty() {
                    [0u8; 32]
                } else {
                    lander.tip_accounts[(tip_base + idx) % lander.tip_accounts.len()]
                };
                let tip_lamports = if is_tpu {
                    0
                } else {
                    lander.min_tip_lamports.max(100_000)
                };
                let micro_lamports_per_cu = if is_tpu {
                    12_000_000u64.saturating_add(((lander_idx * 16 + idx) as u64) * 10)
                } else {
                    base_micro_lamports
                        .max(1_000_000)
                        .saturating_add(((lander_idx * 16 + idx) as u64) * 10)
                };

                let tx = self.builder.build_sell_tx(
                    sell_ixs.to_vec(),
                    hot_wallet,
                    bot_token_account,
                    nonce_pubkey,
                    nonce_hash,
                    tip_account,
                    tip_lamports,
                    cu_limit,
                    micro_lamports_per_cu,
                );
                variants.push(VariantDispatch {
                    lander: lander.id,
                    variant_idx: idx,
                    endpoint_url: lander.endpoint_url.clone(),
                    auth_token: lander.auth_token.clone(),
                    tip_lamports,
                    delay_ms: 0,
                    tx,
                });
            }
        }
        variants
    }

    /// Generates distinct-signature native Pump.fun buy variants across all enabled landers
    /// sharing ONE durable nonce and ONE ephemeral 12-char random hex token account seed.
    /// Fires simultaneously at 0ms (`E2x1` 4-way race) with urgency-scaled Direct SWQoS fee tier
    /// (`12M uL/CU` standard, `20.1M uL/CU` high-urgency) and live `CurveCache` slippage floor.
    #[allow(clippy::too_many_arguments)]
    pub fn build_variants(
        &self,
        trigger: &TriggerEvent,
        landers: &[LanderConfig],
        hot_wallet: PubkeyBytes,
        base_v1_cfg: V1TransactionConfig,
        slippage_bps: u64,
        curves: Option<&CurveCache>,
    ) -> Vec<VariantDispatch> {
        // Skip already-graduated Pump.fun curves BEFORE acquiring a nonce (prevents Custom: 6005 wasted fees).
        if curves
            .and_then(|c| c.get(&trigger.pool_pda))
            .is_some_and(|r| r.complete)
        {
            debug!(
                slot = trigger.trigger_slot,
                "Skipping buy: Pump.fun bonding curve already graduated (complete=true)"
            );
            return Vec::new();
        }
        let Some((nonce_pubkey, nonce_hash)) = self.resolve_shared_nonce_or_blockhash() else {
            return Vec::new();
        };
        let ephemeral_seed = generate_random_ephemeral_seed(&trigger.mint, trigger.trigger_slot);
        let is_token_2022_mint = trigger.dex_accounts.get(8) == Some(&TOKEN_2022_PROGRAM_ID);

        // Compute E2x1 slippage-buffered min_tokens_out (20%–38% buffer):
        // 1. Prefer live Yellowstone Geyser `CurveCache` x*y=k spot quote with a single `slippage_bps` buffer
        //    (avoids double-slippage when the copied trader's `buy_exact_sol_in` is already slippage-floored).
        // 2. Fall back to scaled `copied_tokens_out` when the bonding curve isn't cached yet.
        let (buy_size_lamports, estimated_kol_spend, min_tokens_out) = match &trigger.kind {
            TriggerKind::KolBuy {
                estimated_kol_spend,
                buy_size_lamports,
                copied_tokens_out,
                ..
            } => {
                let min_out = if let Some(quoted) = curves.and_then(|c| {
                    c.quote_buy_exact_sol_in(&trigger.pool_pda, *buy_size_lamports, slippage_bps)
                }) {
                    quoted
                } else if *copied_tokens_out > 0 && *estimated_kol_spend > 0 {
                    let scaled = (*copied_tokens_out as u128)
                        .saturating_mul(*buy_size_lamports as u128)
                        / (*estimated_kol_spend as u128);
                    let slip = slippage_bps.clamp(500, 5000) as u128;
                    ((scaled.saturating_mul(10_000 - slip)) / 10_000).max(1) as u64
                } else {
                    1
                };
                (*buy_size_lamports, *estimated_kol_spend, min_out)
            }
        };

        // Urgency-based Direct SWQoS tier (`E2x1` Section 5):
        // Standard = 12M uL/CU (0.001205 SOL, exact parity with Astralane);
        // High-urgency (>= 0.60 SOL our buy or >= 0.80 SOL copied spend) = 20.1M uL/CU (0.002015 SOL).
        let is_high_urgency =
            buy_size_lamports >= 600_000_000 || estimated_kol_spend >= 800_000_000;

        let cu_limit = if base_v1_cfg.compute_unit_limit > 0 {
            base_v1_cfg.compute_unit_limit
        } else {
            DEFAULT_COMPUTE_UNIT_LIMIT
        };
        let base_micro_lamports = base_v1_cfg
            .priority_fee_lamports
            .max(100_000)
            .saturating_mul(1_000_000)
            / (cu_limit.max(1) as u64);

        let tip_base = self.tip_cursor.fetch_add(1, Ordering::Relaxed);
        let mut variants = Vec::new();
        for (lander_idx, lander) in landers.iter().enumerate() {
            if !lander.enabled || lander.fanout == 0 {
                continue;
            }
            for idx in 0..lander.fanout {
                let tip_account = if lander.tip_accounts.is_empty() {
                    [0u8; 32]
                } else {
                    lander.tip_accounts[(tip_base + idx) % lander.tip_accounts.len()]
                };
                let tip_lamports = if lander.id == LanderId::Tpu {
                    0
                } else {
                    lander.max_tip_lamports.max(lander.min_tip_lamports)
                };

                // Simultaneous 0ms race across all enabled channels (Astralane / Helius Sender / Jito / SWQoS)
                let delay_ms = 0;

                // Tipped paths: 1M uL/CU; Direct SWQoS/TPU: 12M uL/CU (standard) or 20.1M uL/CU (high-urgency)
                let micro_lamports_per_cu = if lander.id == LanderId::Tpu {
                    if is_high_urgency {
                        base_micro_lamports.max(20_100_000)
                    } else {
                        base_micro_lamports.max(12_000_000)
                    }
                } else {
                    base_micro_lamports.max(1_000_000)
                }
                .saturating_add(((lander_idx * 16 + idx) as u64) * 10);

                let params = BuildVariantParams {
                    hot_wallet,
                    nonce_account: nonce_pubkey,
                    nonce_hash,
                    tip_account,
                    tip_lamports,
                    compute_unit_limit: cu_limit,
                    micro_lamports_per_cu,
                    is_token_2022_mint,
                    ephemeral_seed: ephemeral_seed.clone(),
                    min_tokens_out,
                };
                let tx = self.builder.build_buy_tx(trigger, &params);
                variants.push(VariantDispatch {
                    lander: lander.id,
                    variant_idx: idx,
                    endpoint_url: lander.endpoint_url.clone(),
                    auth_token: lander.auth_token.clone(),
                    tip_lamports,
                    delay_ms,
                    tx,
                });
            }
        }
        variants
    }

    /// Concurrently fans out all prepared transaction variants across every enabled SWQoS provider.
    pub async fn fan_out(&self, slot: u64, variants: Vec<VariantDispatch>, shadow_mode: bool) -> BurstDispatchSummary {
        let total_sent = variants.len();
        if shadow_mode {
            info!(slot, total_sent, "Shadow mode: burst simulated, nothing transmitted");
            return BurstDispatchSummary {
                slot,
                total_sent,
                accepted: 0,
                winner: None,
                winning_signature: None,
                results: Vec::new(),
            };
        }

        let mut set = JoinSet::new();
        for v in variants {
            let client = self.http.clone();
            let signer = self.signer.clone();
            set.spawn(async move {
                if v.delay_ms > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(v.delay_ms)).await;
                }
                submit_variant(client, signer, v).await
            });
        }

        let mut results = Vec::with_capacity(total_sent);
        let mut winner = None;
        let mut winning_signature = None;
        let mut accepted = 0usize;

        while let Some(joined) = set.join_next().await {
            if let Ok(res) = joined {
                if res.accepted {
                    accepted += 1;
                    if winner.is_none() {
                        winner = Some(res.lander);
                        winning_signature = res.signature.clone();
                    }
                }
                results.push(res);
            }
        }

        let mut by_lander: std::collections::BTreeMap<String, (usize, usize, Option<String>)> =
            std::collections::BTreeMap::new();
        for r in &results {
            let e = by_lander.entry(format!("{:?}", r.lander)).or_insert((0, 0, None));
            if r.accepted {
                e.0 += 1;
            } else {
                e.1 += 1;
                if e.2.is_none() {
                    e.2 = r.error.clone();
                }
            }
        }
        let breakdown: Vec<String> = by_lander
            .into_iter()
            .map(|(k, (ok, err, sample))| match sample {
                Some(s) if err > 0 => format!("{k}={ok}ok/{err}err({s})"),
                _ => format!("{k}={ok}ok/{err}err"),
            })
            .collect();
        info!(
            slot,
            total_sent,
            accepted,
            winner = ?winner,
            landers = %breakdown.join(", "),
            "Burst fan-out lander breakdown"
        );

        BurstDispatchSummary {
            slot,
            total_sent,
            accepted,
            winner,
            winning_signature,
            results,
        }
    }
}

async fn submit_variant(
    client: reqwest::Client,
    signer: Option<Arc<HotWalletSigner>>,
    v: VariantDispatch,
) -> VariantSubmitResult {
    let Some(signer) = signer else {
        return VariantSubmitResult {
            lander: v.lander,
            variant_idx: v.variant_idx,
            accepted: false,
            signature: None,
            error: Some("HotWalletSigner not configured (set WHAL_HOT_WALLET_KEYPAIR)".into()),
        };
    };

    let (wire_bytes, computed_sig) = serialize_and_sign_tx(&v.tx, &signer);
    let encoded_tx = BASE64.encode(&wire_bytes);

    debug!(
        lander = ?v.lander,
        variant = v.variant_idx,
        tip = v.tip_lamports,
        sig = %computed_sig,
        bytes = wire_bytes.len(),
        endpoint = %v.endpoint_url,
        "Submitting signed SWQoS variant"
    );

    let mut target_url = v.endpoint_url.clone();
    let is_blockrazor = target_url.contains("blockrazor.xyz");

    let payload = if is_blockrazor {
        serde_json::json!({
            "transaction": encoded_tx,
            "mode": "fast",
            "revertProtection": false
        })
    } else {
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": v.variant_idx + 1,
            "method": "sendTransaction",
            "params": [
                encoded_tx,
                { "encoding": "base64", "skipPreflight": true, "maxRetries": 0 }
            ]
        })
    };

    static ZEROSLOT_KEY: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    static ASTRALANE_KEY: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    static HELIUS_KEY: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    static NOZOMI_KEY: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    static BLOCKRAZOR_KEY: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

    let effective_tok = v
        .auth_token
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            if target_url.contains("0slot.trade") {
                ZEROSLOT_KEY
                    .get_or_init(|| std::env::var("WHAL_ZEROSLOT_API_KEY").ok().filter(|s| !s.is_empty()))
                    .clone()
            } else if target_url.contains("astralane.io") {
                ASTRALANE_KEY
                    .get_or_init(|| std::env::var("WHAL_ASTRALANE_API_KEY").ok().filter(|s| !s.is_empty()))
                    .clone()
            } else if target_url.contains("helius-rpc.com") || v.lander == LanderId::HeliusSender {
                HELIUS_KEY
                    .get_or_init(|| std::env::var("WHAL_HELIUS_API_KEY").ok().filter(|s| !s.is_empty()))
                    .clone()
            } else if target_url.contains("nozomi.temporal.xyz") {
                NOZOMI_KEY
                    .get_or_init(|| std::env::var("WHAL_NOZOMI_API_KEY").ok().filter(|s| !s.is_empty()))
                    .clone()
            } else if is_blockrazor {
                BLOCKRAZOR_KEY
                    .get_or_init(|| std::env::var("WHAL_BLOCKRAZOR_API_KEY").ok().filter(|s| !s.is_empty()))
                    .clone()
            } else {
                None
            }
        });
    if (target_url.contains("0slot.trade") || target_url.contains("helius-rpc.com")) && !target_url.contains("api-key=") {
        if let Some(ref tok) = effective_tok {
            let sep = if target_url.contains('?') { '&' } else { '?' };
            target_url = format!("{target_url}{sep}api-key={tok}");
        }
    } else if target_url.contains("nozomi.temporal.xyz") && !target_url.contains("c=") {
        if let Some(ref tok) = effective_tok {
            let sep = if target_url.contains('?') { '&' } else { '?' };
            target_url = format!("{target_url}{sep}c={tok}");
        }
    }

    let mut req = client.post(&target_url).json(&payload);
    if let Some(tok) = &effective_tok {
        if is_blockrazor {
            req = req.header("apikey", tok.as_str());
        } else {
            req = req
                .header("Authorization", format!("Bearer {tok}"))
                .header("x-api-key", tok.as_str());
        }
    }

    match req.send().await {
        Ok(resp) if resp.status().is_success() => {
            let body = resp.json::<serde_json::Value>().await.ok();
            let rpc_err = body
                .as_ref()
                .and_then(|j| j.get("error"))
                .filter(|e| !e.is_null() && e.as_str() != Some(""))
                .map(|e| e.to_string());
            if let Some(err) = rpc_err {
                return VariantSubmitResult {
                    lander: v.lander,
                    variant_idx: v.variant_idx,
                    accepted: false,
                    signature: Some(computed_sig),
                    error: Some(err),
                };
            }
            let sig = body
                .as_ref()
                .and_then(|j| {
                    j.get("result")
                        .or_else(|| j.get("signature"))
                        .and_then(|r| r.as_str())
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                })
                .or(Some(computed_sig));
            VariantSubmitResult {
                lander: v.lander,
                variant_idx: v.variant_idx,
                accepted: true,
                signature: sig,
                error: None,
            }
        }
        Ok(resp) => {
            let status = resp.status();
            let txt = resp.text().await.unwrap_or_default();
            let snippet: String = txt.chars().take(120).collect();
            let err_msg = if snippet.is_empty() {
                format!("HTTP {status}")
            } else {
                format!("HTTP {status}: {snippet}")
            };
            VariantSubmitResult {
                lander: v.lander,
                variant_idx: v.variant_idx,
                accepted: false,
                signature: Some(computed_sig),
                error: Some(err_msg),
            }
        }
        Err(e) => VariantSubmitResult {
            lander: v.lander,
            variant_idx: v.variant_idx,
            accepted: false,
            signature: Some(computed_sig),
            error: Some(e.to_string()),
        },
    }
}
