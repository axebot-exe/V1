//! Isolated Rust-Native Shadow (Paper) Trader.
//!
//! Runs ONLY when `shadow_mode == true`, reusing the exact same LocalShred `TriggerEvent`s,
//! `ExitEngine` (`engine/src/exits/manager.rs`), 400ms on-chain `processed` curve/vault poller,
//! and 0-block LocalShred Dev-Dump / KOL-Sell detector as Real SOL — with ZERO signing,
//! ZERO transaction transmission, and ZERO shared state with the live `RUNNING` engine.

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use dashmap::DashMap;
use serde_json::{json, Value};
use tokio::sync::broadcast;
use tracing::{debug, info};

use crate::executor::{ExecutorRuntimeConfig, ExecutorService, TOKEN_2022_PROGRAM_ID};
use crate::exits::{ExitEngine, ManagedPosition};
use crate::ingest::detector::SignalDetector;
use crate::ingest::shredstream::ShredStreamIngestor;
use crate::ingest::types::{PubkeyBytes, TriggerEvent, TriggerKind, Venue, WSOL_MINT};

#[derive(Debug, Clone)]
struct ShadowPosMeta {
    symbol: String,
    entry_sol_with_fees: f64,
    proceeds_sol: f64,
    realized_sol: f64,
    trigger_slot: u64,
    buy_slot: u64,
    last_price_sol: f64,
    last_v_sol: f64,
    last_v_tokens: f64,
    last_sell_at_ms: u64,
    in_flight_sell: bool,
    pending_full_sell: Option<String>,
}

pub struct ShadowTrader {
    exits: Arc<ExitEngine>,
    meta: DashMap<PubkeyBytes, ShadowPosMeta>,
    active: AtomicBool,
    open_lock: Mutex<()>,
    rpc_url: String,
    http: reqwest::Client,
    outbound_tx: broadcast::Sender<Value>,
    shredstream: Arc<ShredStreamIngestor>,
    detector: Arc<SignalDetector>,
    executor: Arc<ExecutorService>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn now_secs() -> u64 {
    now_ms() / 1_000
}

fn bs58_pk(pk: &PubkeyBytes) -> String {
    bs58::encode(pk).into_string()
}

fn decode_b64_account(val: &Value) -> Option<Vec<u8>> {
    let b64 = val.pointer("/data/0").and_then(|v| v.as_str())?;
    base64::engine::general_purpose::STANDARD.decode(b64).ok()
}

fn read_u64_le(buf: &[u8], off: usize) -> Option<u64> {
    if buf.len() < off + 8 {
        return None;
    }
    Some(u64::from_le_bytes(buf[off..off + 8].try_into().ok()?))
}

/// Parses Pump.fun BondingCurve account (`17b7f83760d8ac60`):
/// returns `(v_tokens_ui, v_sol_lamports, real_sol_lamports, complete)`.
fn parse_pumpfun_curve(buf: &[u8]) -> Option<(f64, u64, u64, bool)> {
    const CURVE_DISC: [u8; 8] = [0x17, 0xb7, 0xf8, 0x37, 0x60, 0xd8, 0xac, 0x60];
    if buf.len() < 49 || buf[0..8] != CURVE_DISC {
        return None;
    }
    let v_tokens_raw = read_u64_le(buf, 8)?;
    let v_sol = read_u64_le(buf, 16)?;
    let real_sol = read_u64_le(buf, 32).unwrap_or_else(|| v_sol.saturating_sub(30_000_000_000));
    let complete = buf[48] == 1;
    Some((v_tokens_raw as f64 / 1e6, v_sol, real_sol, complete))
}

/// Parses SPL / Token-2022 account amount at byte offset 64..72.
fn parse_spl_amount(buf: &[u8]) -> Option<u64> {
    if buf.len() < 72 {
        return None;
    }
    read_u64_le(buf, 64)
}

impl ShadowTrader {
    pub fn new(
        exits: Arc<ExitEngine>,
        rpc_url: String,
        outbound_tx: broadcast::Sender<Value>,
        shredstream: Arc<ShredStreamIngestor>,
        detector: Arc<SignalDetector>,
        executor: Arc<ExecutorService>,
    ) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap_or_default();
        Self {
            exits,
            meta: DashMap::new(),
            active: AtomicBool::new(false),
            open_lock: Mutex::new(()),
            rpc_url,
            http,
            outbound_tx,
            shredstream,
            detector,
            executor,
        }
    }

    pub fn exits(&self) -> Arc<ExitEngine> {
        Arc::clone(&self.exits)
    }

    pub fn set_active(&self, active: bool) {
        let prev = self.active.swap(active, Ordering::Relaxed);
        if prev && !active {
            // Leaving SHADOW (to RUNNING / PAUSED / KILLED): clear open shadow positions so
            // RUNNING has strictly 0 shadow RPC polling & 0 shadow shred overhead, and no zombie resurrection.
            let open = self.exits.list_positions();
            for p in open {
                self.exits.remove_position(&p.mint);
                self.meta.remove(&p.mint);
            }
            self.emit_paper_positions(None);
        }
    }

    pub fn has_position(&self, mint: &PubkeyBytes) -> bool {
        self.exits.get_position(mint).is_some()
    }

    /// Called by `ExecutorService::execute_trigger` ONLY when `shadow == true`.
    /// Never blocks the caller or touches any live `RUNNING` state.
    pub fn on_shadow_trigger(
        self: &Arc<Self>,
        trigger: TriggerEvent,
        cfg: ExecutorRuntimeConfig,
        total_variants: usize,
    ) {
        if !self.active.load(Ordering::Relaxed) {
            return;
        }
        // Match Real SOL direct-native SOL-quoted venues (Pump.fun + SOL-quoted PumpSwap only).
        if (trigger.venue != Venue::PumpFun && trigger.venue != Venue::PumpSwap)
            || trigger.quote_mint != WSOL_MINT
            || trigger.mint == WSOL_MINT
        {
            return;
        }
        // Match Real SOL max-5 concurrent open positions cap & no duplicate open mint.
        if self.exits.list_positions().len() >= 5 || self.exits.get_position(&trigger.mint).is_some() {
            return;
        }
        let me = Arc::clone(self);
        tokio::spawn(async move {
            me.simulate_buy(trigger, cfg, total_variants).await;
        });
    }

    async fn fetch_multiple_accounts(&self, pubkeys: &[String]) -> Option<Vec<Value>> {
        if pubkeys.is_empty() {
            return Some(Vec::new());
        }
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "getMultipleAccounts",
            "params": [pubkeys, { "encoding": "base64", "commitment": "processed" }]
        });
        let resp = self.http.post(&self.rpc_url).json(&req).send().await.ok()?;
        let v = resp.json::<Value>().await.ok()?;
        v.pointer("/result/value").and_then(|x| x.as_array()).cloned()
    }

    async fn simulate_buy(
        self: Arc<Self>,
        trigger: TriggerEvent,
        cfg: ExecutorRuntimeConfig,
        total_variants: usize,
    ) {
        struct ClearRecentMintGuard<'a> {
            executor: &'a ExecutorService,
            mint: PubkeyBytes,
            armed: bool,
        }
        impl<'a> Drop for ClearRecentMintGuard<'a> {
            fn drop(&mut self) {
                if self.armed {
                    self.executor.clear_recent_buy_mint(&self.mint);
                }
            }
        }
        let mut clear_guard = ClearRecentMintGuard {
            executor: &self.executor,
            mint: trigger.mint,
            armed: true,
        };
        // Re-check cap in async task in case concurrent triggers raced.
        if self.exits.list_positions().len() >= 5 || self.exits.get_position(&trigger.mint).is_some() {
            return;
        }

        // 1. Shield 1 (Slot TTL): 1:1 parity with live builder.rs (KOL = strict Slot +0, Track B Launch <= +2).
        let max_ttl = match trigger.kind {
            TriggerKind::KolBuy { .. } => 0,
            TriggerKind::ZeroBlockLaunch { .. } => cfg.buy_slot_ttl.min(2),
        };
        let pre_slot = self.shredstream.latest_slot();
        if trigger.trigger_slot > 0 && pre_slot > trigger.trigger_slot.saturating_add(max_ttl) {
            self.executor.clear_recent_buy_mint(&trigger.mint);
            debug!(
                mint = %bs58_pk(&trigger.mint),
                trigger_slot = trigger.trigger_slot,
                latest_slot = pre_slot,
                "Shadow Shield 1 revert: trigger already exceeded slot TTL (0 SOL tip)"
            );
            return;
        }

        // Simulate realistic Amsterdam 2ms spray landing in the same/+1 block (~220ms).
        tokio::time::sleep(Duration::from_millis(220)).await;

        let landed_slot = self.shredstream.latest_slot().max(trigger.trigger_slot);
        if trigger.trigger_slot > 0 && landed_slot > trigger.trigger_slot.saturating_add(max_ttl) {
            self.executor.clear_recent_buy_mint(&trigger.mint);
            debug!(
                mint = %bs58_pk(&trigger.mint),
                trigger_slot = trigger.trigger_slot,
                landed_slot,
                "Shadow Shield 1 revert: tx landed past slot TTL (0 SOL tip)"
            );
            return;
        }

        let (buy_size_lamports, trigger_symbol, creator, kol_id, shield2_kol) = match &trigger.kind {
            TriggerKind::KolBuy {
                kol_id,
                kol_wallet,
                watched_balance_account,
                is_spl_quote,
                pre_balance,
                balance_threshold,
                buy_size_lamports,
                max_curve_reserve_lamports,
                ..
            } => (
                *buy_size_lamports,
                String::new(),
                Some(*kol_wallet),
                Some(kol_id.clone()),
                Some((
                    *watched_balance_account,
                    *is_spl_quote,
                    *pre_balance,
                    *balance_threshold,
                    *max_curve_reserve_lamports,
                )),
            ),
            TriggerKind::ZeroBlockLaunch {
                creator,
                dev_buy_lamports,
                symbol,
                ..
            } => (
                *dev_buy_lamports,
                symbol.clone(),
                Some(*creator),
                None,
                None,
            ),
        };
        let buy_sol = (buy_size_lamports as f64 / 1e9).clamp(0.01, 50.0);

        // 2. Fetch live on-chain `processed` reserves (+ optional Shield 2 KOL account).
        let mut keys: Vec<String> = Vec::with_capacity(3);
        let mut kol_acc_idx: Option<usize> = None;

        match trigger.venue {
            Venue::PumpFun => {
                keys.push(bs58_pk(&trigger.pool_pda));
            }
            Venue::PumpSwap => {
                if trigger.dex_accounts.len() < 9 {
                    return;
                }
                keys.push(bs58_pk(&trigger.dex_accounts[7])); // pool_base_vault
                keys.push(bs58_pk(&trigger.dex_accounts[8])); // pool_quote_vault
            }
            _ => return,
        }

        if let Some((watched_acc, is_spl_quote, pre_bal, bal_thresh, _)) = shield2_kol {
            if bal_thresh > 0
                && pre_bal > bal_thresh
                && (is_spl_quote || trigger.quote_mint == WSOL_MINT)
            {
                kol_acc_idx = Some(keys.len());
                keys.push(bs58_pk(&watched_acc));
            }
        }

        let Some(vals) = self.fetch_multiple_accounts(&keys).await else {
            return;
        };

        // 3. Enforce Shield 2a (KOL on-chain balance drop — 0 SOL tip revert if KOL tx failed/didn't land).
        if let (Some(idx), Some((_, is_spl_quote, pre_bal, bal_thresh, _))) = (kol_acc_idx, shield2_kol) {
            if let Some(acc_val) = vals.get(idx) {
                if is_spl_quote {
                    let cur_amt = decode_b64_account(acc_val).and_then(|b| parse_spl_amount(&b));
                    if let Some(amt) = cur_amt {
                        if amt > bal_thresh {
                            debug!(mint = %bs58_pk(&trigger.mint), amt, bal_thresh, "Shadow Shield 2a revert (SPL KOL did not spend)");
                            return;
                        }
                    }
                } else if let Some(cur_lamports) = acc_val.get("lamports").and_then(|v| v.as_u64()) {
                    let effective_threshold = match trigger.venue {
                        Venue::PumpSwap => pre_bal.saturating_sub(50_000_000),
                        Venue::PumpFun => bal_thresh.max(pre_bal.saturating_sub(50_000_000)),
                        _ => bal_thresh,
                    };
                    if cur_lamports > effective_threshold {
                        debug!(
                            mint = %bs58_pk(&trigger.mint),
                            cur_lamports,
                            effective_threshold,
                            "Shadow Shield 2a revert (KOL SOL balance did not drop)"
                        );
                        return;
                    }
                }
            }
        }

        // 4. Compute exact on-chain AMM `x*y=k` fill + 1.25% Pump.fun / 0.75% PumpSwap fee + slippage cap.
        let (tokens_ui, post_price_sol, post_v_sol, post_v_tokens) = match trigger.venue {
            Venue::PumpFun => {
                let Some(buf) = vals.first().and_then(decode_b64_account) else {
                    return;
                };
                let Some((v_tokens, v_sol_lamports, real_sol_lamports, complete)) = parse_pumpfun_curve(&buf) else {
                    return;
                };
                if complete || v_tokens <= 0.0 || v_sol_lamports == 0 {
                    return;
                }
                // Mode C minimum liquidity floor (configurable, default >= 3.0 SOL real reserves) so empty-curve volume bots never trigger 1.1s Liquidity floor!
                let mode_c_min_real = self.executor.mode_c_min_real_sol_lamports();
                if kol_id.as_deref() == Some("creator_buyback") && real_sol_lamports < mode_c_min_real {
                    self.executor.clear_recent_buy_mint(&trigger.mint);
                    debug!(
                        mint = %bs58_pk(&trigger.mint),
                        real_sol_lamports,
                        mode_c_min_real,
                        "Shadow Mode C skipped: curve real_sol below mode_c_min_real_sol"
                    );
                    return;
                }
                // Shield 2d (Track B Pre-Graduation Curve Cap): never buy a launch whose real_sol already ran past max_real_sol (prevents 1s 94% Pre-graduation TP fee losses).
                let launch_max_real = self.executor.launch_max_real_sol_lamports();
                if matches!(trigger.kind, TriggerKind::ZeroBlockLaunch { .. })
                    && launch_max_real > 0
                    && real_sol_lamports > launch_max_real
                {
                    debug!(
                        mint = %bs58_pk(&trigger.mint),
                        real_sol_lamports,
                        launch_max_real,
                        "Shadow Shield 2d revert (launch curve real_sol exceeded max_real_sol)"
                    );
                    return;
                }
                // Shield 2b: on-chain Pump.fun bonding-curve ceiling.
                if let Some((_, _, _, _, max_curve_lamports)) = shield2_kol {
                    if max_curve_lamports > 0 && v_sol_lamports > max_curve_lamports {
                        debug!(
                            mint = %bs58_pk(&trigger.mint),
                            v_sol_lamports,
                            max_curve_lamports,
                            "Shadow Shield 2b revert (curve exceeded max_curve_reserve_lamports)"
                        );
                        return;
                    }
                }
                let v_sol = v_sol_lamports as f64 / 1e9;
                let base_price = v_sol / v_tokens;
                // Exact Pump.fun 1.25% fee (matches landers.rs:302 9875 / 10_000)
                let net_sol_in = buy_sol * 0.9875;
                let out_tokens = (v_tokens * net_sol_in) / (v_sol + net_sol_in);
                if out_tokens <= 0.0 {
                    return;
                }
                let eff_entry_price = buy_sol / out_tokens;
                let max_slip_bps = (cfg.slippage_bps.clamp(800, 3500)) as f64;
                let actual_slip_bps = ((eff_entry_price - base_price) / base_price) * 10_000.0;
                if actual_slip_bps > max_slip_bps {
                    debug!(
                        mint = %bs58_pk(&trigger.mint),
                        actual_slip_bps,
                        max_slip_bps,
                        "Shadow slippage revert (0 SOL tip)"
                    );
                    return;
                }
                let new_v_sol = v_sol + net_sol_in;
                let new_v_tokens = (v_tokens - out_tokens).max(1.0);
                (out_tokens, new_v_sol / new_v_tokens, new_v_sol, new_v_tokens)
            }
            Venue::PumpSwap => {
                let base_raw = vals.first().and_then(decode_b64_account).and_then(|b| parse_spl_amount(&b));
                let quote_raw = vals.get(1).and_then(decode_b64_account).and_then(|b| parse_spl_amount(&b));
                let (Some(base_raw), Some(quote_raw)) = (base_raw, quote_raw) else {
                    return;
                };
                if base_raw == 0 || quote_raw == 0 {
                    self.executor.clear_recent_buy_mint(&trigger.mint);
                    return;
                }
                let mode_c_min_real = self.executor.mode_c_min_real_sol_lamports();
                if kol_id.as_deref() == Some("creator_buyback") && quote_raw < mode_c_min_real {
                    self.executor.clear_recent_buy_mint(&trigger.mint);
                    debug!(
                        mint = %bs58_pk(&trigger.mint),
                        quote_raw,
                        mode_c_min_real,
                        "Shadow Mode C PumpSwap skipped: quote vault below mode_c_min_real_sol"
                    );
                    return;
                }
                let base_ui = base_raw as f64 / 1e6;
                let quote_sol = quote_raw as f64 / 1e9;
                let base_price = quote_sol / base_ui;
                let net_sol_in = buy_sol * 0.9925; // ~0.75% PumpSwap AMM + creator fee
                let out_tokens = (base_ui * net_sol_in) / (quote_sol + net_sol_in);
                if out_tokens <= 0.0 {
                    return;
                }
                let eff_entry_price = buy_sol / out_tokens;
                let max_slip_bps = (cfg.slippage_bps.clamp(800, 3500)) as f64;
                let actual_slip_bps = ((eff_entry_price - base_price) / base_price) * 10_000.0;
                if actual_slip_bps > max_slip_bps {
                    return;
                }
                let new_quote_sol = quote_sol + net_sol_in;
                let new_base_ui = (base_ui - out_tokens).max(1.0);
                (out_tokens, new_quote_sol / new_base_ui, new_quote_sol, new_base_ui)
            }
            _ => return,
        };

        // 5. Compute exact Real-SOL buy execution fees (Tier A max_tip or Tier B min_tip + priority + duplicate revert base fees).
        let is_slot_zero = landed_slot <= trigger.trigger_slot;
        let tip_lamports = cfg
            .landers
            .iter()
            .filter(|l| l.enabled && l.fanout > 0 && l.id != crate::executor::LanderId::Tpu)
            .map(|l| if is_slot_zero { l.max_tip_lamports } else { l.min_tip_lamports })
            .min()
            .unwrap_or(1_000_000);
        let priority_lamports = cfg.v1_config.priority_fee_lamports;
        let base_and_dupes = 5_000u64.saturating_add(total_variants.saturating_sub(1) as u64 * 6_000);
        let buy_fee_sol = (tip_lamports + priority_lamports + base_and_dupes) as f64 / 1e9;
        let entry_sol = ((buy_sol + buy_fee_sol) * 1e6).round() / 1e6;
        let raw_tokens = (tokens_ui * 1e6).round().max(1.0) as u64;

        let is_token_2022 = match trigger.venue {
            Venue::PumpSwap | Venue::RaydiumLaunchLab => {
                trigger.dex_accounts.get(11) == Some(&TOKEN_2022_PROGRAM_ID)
            }
            _ => trigger.dex_accounts.get(8) == Some(&TOKEN_2022_PROGRAM_ID),
        };

        let mint_str = bs58_pk(&trigger.mint);
        let symbol = if trigger_symbol.is_empty() {
            mint_str[..mint_str.len().min(5)].to_string()
        } else {
            trigger_symbol
        };

        // Atomic cap/duplicate check + insert meta BEFORE exits so monitor/dev-dump never sees an uninitialized meta.
        {
            let _guard = self.open_lock.lock().unwrap_or_else(|e| e.into_inner());
            if !self.active.load(Ordering::Relaxed)
                || self.exits.list_positions().len() >= 5
                || self.exits.get_position(&trigger.mint).is_some()
            {
                return;
            }
            self.meta.insert(
                trigger.mint,
                ShadowPosMeta {
                    symbol: symbol.clone(),
                    entry_sol_with_fees: entry_sol,
                    proceeds_sol: 0.0,
                    realized_sol: 0.0,
                    trigger_slot: trigger.trigger_slot,
                    buy_slot: landed_slot,
                    last_price_sol: post_price_sol,
                    last_v_sol: post_v_sol,
                    last_v_tokens: post_v_tokens,
                    last_sell_at_ms: 0,
                    in_flight_sell: false,
                    pending_full_sell: None,
                },
            );
            let high_conviction = matches!(trigger.kind, TriggerKind::KolBuy { .. });
            clear_guard.armed = false;
            let _ = self.exits.register_position(
                ManagedPosition {
                    mint: trigger.mint,
                    pool_or_curve: trigger.pool_pda,
                    bot_token_account: [0u8; 32],
                    venue: trigger.venue,
                    is_token_2022,
                    opened_at_secs: now_secs(),
                    opened_slot: landed_slot,
                    // Match Live mode 1:1: pass pure `buy_sol` (excluding gas/tip) into ExitEngine so small buys
                    // don't start -6% underwater and falsely trip Fail-fast SL! Full `entry_sol_with_fees` is reported in PnL.
                    entry_price_sol: buy_sol,
                    token_balance: raw_tokens,
                    initial_tokens: tokens_ui,
                    peak_price_sol: post_price_sol,
                    breakeven_armed: false,
                    instant_tp_fired: false,
                    dex_accounts: trigger.dex_accounts.clone(),
                    same_slot_tp_fired: false,
                    fired_steps: vec![],
                    creator,
                    kol_id: kol_id.clone(),
                },
                high_conviction,
            );
        }

        info!(
            mint = %mint_str,
            symbol = %symbol,
            venue = ?trigger.venue,
            buy_sol,
            buy_fee_sol = format!("{:.5}", buy_fee_sol),
            slot_delta = landed_slot.saturating_sub(trigger.trigger_slot),
            "ShadowTrader opened 1:1 Real-SOL paper position"
        );
        self.emit_paper_positions(None);
    }

    /// 0-Block Dev-Dump / KOL Mirror Sell triggered directly from LocalShred (<1ms, Slot +0).
    pub fn on_dev_dump(self: &Arc<Self>, mint: PubkeyBytes) {
        if !self.active.load(Ordering::Relaxed) {
            return;
        }
        let Some(pos) = self.exits.get_position(&mint) else {
            return;
        };
        let reason = if let Some(ref kid) = pos.kol_id {
            if kid == "creator_buyback" {
                if let Some(cr) = pos.creator {
                    self.detector.block_rugged_creator(cr);
                }
                "Dev dump instant exit (0-block)".to_string()
            } else {
                format!("Mirrored KOL sell ({kid}, 0-block)")
            }
        } else {
            if let Some(cr) = pos.creator {
                self.detector.block_rugged_creator(cr);
            }
            "Dev dump instant exit (0-block)".to_string()
        };
        self.spawn_sell(mint, 100, reason);
    }

    /// Manual sell from UI / API (`POST /api/positions/:mint/sell`) when in SHADOW mode.
    pub fn manual_sell(self: &Arc<Self>, mint: PubkeyBytes, pct: u8) -> bool {
        if self.exits.get_position(&mint).is_none() {
            return false;
        }
        let reason = format!("Manual paper sell ({pct}%)");
        self.spawn_sell(mint, pct.clamp(1, 100), reason);
        true
    }

    fn spawn_sell(self: &Arc<Self>, mint: PubkeyBytes, sell_pct: u8, reason: String) {
        if let Some(mut m) = self.meta.get_mut(&mint) {
            if m.in_flight_sell {
                // Never drop an urgent 100% sell (dev-dump, KOL mirror, or manual 100%) while a partial TP is in-flight!
                if sell_pct >= 100 {
                    m.pending_full_sell = Some(reason);
                }
                return;
            }
            m.in_flight_sell = true;
            m.last_sell_at_ms = now_ms();
        } else {
            return;
        }
        let me = Arc::clone(self);
        tokio::spawn(async move {
            me.execute_shadow_sell(mint, sell_pct, reason).await;
        });
    }

    async fn execute_shadow_sell(self: Arc<Self>, mint: PubkeyBytes, mut sell_pct: u8, mut reason: String) {
        loop {
        // Simulate realistic 1-slot (~400ms) on-chain sell landing delay (so fast rugs/dev-dumps incur real slippage!).
        tokio::time::sleep(Duration::from_millis(400)).await;

        let Some(pos) = self.exits.get_position(&mint) else {
            self.meta.remove(&mint);
            return;
        };
        let cur_tokens_ui = pos.token_balance as f64 / 1e6;
        if cur_tokens_ui <= 1e-6 {
            self.exits.remove_position(&mint);
            self.meta.remove(&mint);
            self.emit_paper_positions(None);
            return;
        }

        let is_full = sell_pct >= 100;
        let sell_tokens_ui = if is_full {
            cur_tokens_ui
        } else {
            (cur_tokens_ui * (sell_pct as f64 / 100.0)).min(cur_tokens_ui)
        };

        // Re-read live on-chain `processed` reserves after the 1-slot landing delay.
        let (v_sol_now, v_tokens_now, fee_mult) = match pos.venue {
            Venue::PumpFun => {
                let key = bs58_pk(&pos.pool_or_curve);
                let live = self
                    .fetch_multiple_accounts(&[key])
                    .await
                    .and_then(|vals| vals.first().and_then(decode_b64_account))
                    .and_then(|b| parse_pumpfun_curve(&b));
                if let Some((vt, vs_lam, _rs, complete)) = live {
                    if !complete && vt > 0.0 && vs_lam > 0 {
                        (vs_lam as f64 / 1e9, vt.max(1.0), 0.9875)
                    } else {
                        let fb = self.meta.get(&mint).map(|m| (m.last_v_sol, m.last_v_tokens)).unwrap_or((30.0, 1e9));
                        (fb.0, fb.1.max(1.0), 0.9875)
                    }
                } else {
                    let fb = self.meta.get(&mint).map(|m| (m.last_v_sol, m.last_v_tokens)).unwrap_or((30.0, 1e9));
                    (fb.0, fb.1.max(1.0), 0.9875)
                }
            }
            Venue::PumpSwap => {
                if pos.dex_accounts.len() >= 9 {
                    let keys = vec![bs58_pk(&pos.dex_accounts[7]), bs58_pk(&pos.dex_accounts[8])];
                    let live = self.fetch_multiple_accounts(&keys).await.and_then(|vals| {
                        let b = vals.first().and_then(decode_b64_account).and_then(|x| parse_spl_amount(&x))?;
                        let q = vals.get(1).and_then(decode_b64_account).and_then(|x| parse_spl_amount(&x))?;
                        Some((q as f64 / 1e9, (b as f64 / 1e6).max(1.0)))
                    });
                    if let Some((qs, bu)) = live {
                        (qs, bu, 0.9925)
                    } else {
                        let fb = self.meta.get(&mint).map(|m| (m.last_v_sol, m.last_v_tokens)).unwrap_or((30.0, 1e9));
                        (fb.0, fb.1.max(1.0), 0.9925)
                    }
                } else {
                    let fb = self.meta.get(&mint).map(|m| (m.last_v_sol, m.last_v_tokens)).unwrap_or((30.0, 1e9));
                    (fb.0, fb.1.max(1.0), 0.9925)
                }
            }
            _ => {
                let fb = self.meta.get(&mint).map(|m| (m.last_v_sol, m.last_v_tokens)).unwrap_or((30.0, 1e9));
                (fb.0, fb.1.max(1.0), 0.99)
            }
        };

        if !self.active.load(Ordering::Relaxed) || self.exits.get_position(&mint).is_none() {
            self.meta.remove(&mint);
            return;
        }

        // Exact constant-product AMM sell output minus protocol fee minus real sell SWQoS min_tip + priority fee.
        let gross_sol_out = (v_sol_now * sell_tokens_ui) / (v_tokens_now + sell_tokens_ui);
        let cfg = self.executor.runtime_config();
        let sell_tip_lamports = cfg
            .landers
            .iter()
            .filter(|l| l.enabled && l.fanout > 0 && l.id != crate::executor::LanderId::Tpu)
            .map(|l| l.min_tip_lamports)
            .min()
            .unwrap_or(500_000);
        let sell_prio_lamports = cfg.v1_config.priority_fee_lamports.max(100_000);
        let sell_fee_sol = (sell_tip_lamports + sell_prio_lamports + 5_000) as f64 / 1e9;
        let net_sol_out = (gross_sol_out * fee_mult - sell_fee_sol).max(0.0);

        let rem_tokens_ui = (cur_tokens_ui - sell_tokens_ui).max(0.0);
        let closing = is_full || rem_tokens_ui <= 1e-6;

        if closing {
            let meta_owned = self.meta.remove(&mint).map(|(_, m)| m);
            self.exits.remove_position(&mint);
            let total_proceeds = meta_owned.as_ref().map(|m| m.proceeds_sol).unwrap_or(0.0) + net_sol_out;
            let total_proceeds_r = (total_proceeds * 1e6).round() / 1e6;
            let m_str = bs58_pk(&mint);
            let symbol = meta_owned
                .as_ref()
                .map(|m| m.symbol.clone())
                .unwrap_or_else(|| m_str[..m_str.len().min(5)].to_string());
            let buy_slot = meta_owned.as_ref().map(|m| m.buy_slot).unwrap_or(pos.opened_slot);
            let trigger_slot = meta_owned.as_ref().map(|m| m.trigger_slot).unwrap_or(buy_slot);
            let slot_delta = buy_slot.saturating_sub(trigger_slot);
            let closed_at = now_ms();
            let reported_entry = meta_owned
                .as_ref()
                .map(|m| m.entry_sol_with_fees)
                .unwrap_or(pos.entry_price_sol);
            let closed = json!({
                "id": format!("cl_paper_{}_{:x}", &m_str[..m_str.len().min(10)], closed_at),
                "mint": m_str,
                "symbol": symbol,
                "venue": pos.venue,
                "kolId": pos.kol_id,
                "openedAt": pos.opened_at_secs * 1_000,
                "closedAt": closed_at,
                "entrySol": reported_entry,
                "proceedsSol": total_proceeds_r,
                "solUsd": 0.0,
                "exitReason": reason,
                "buySlot": buy_slot,
                "slotDelta": slot_delta,
            });
            // Record persistent per-mint re-entry cooldown on any loss, SL, Liquidity floor, Time-stop, or Dev-dump exit.
            let is_loss_or_stop = total_proceeds_r < reported_entry
                || reason.contains("Fail-fast")
                || reason.contains("Hard stop")
                || reason.contains("Liquidity floor")
                || reason.contains("Time-stop")
                || reason.contains("Dev dump");
            if is_loss_or_stop {
                self.executor.record_mint_loss_cooldown(mint);
            }
            info!(
                mint = %m_str,
                symbol = %symbol,
                entry_sol = pos.entry_price_sol,
                proceeds_sol = total_proceeds_r,
                reason = %reason,
                "ShadowTrader closed 1:1 Real-SOL paper position"
            );
            self.emit_paper_positions(Some(closed));
            return;
        } else {
            let new_raw = (rem_tokens_ui * 1e6).round().max(1.0) as u64;
            self.exits.set_token_balance(&mint, new_raw);
            let queued_full = if let Some(mut m) = self.meta.get_mut(&mint) {
                m.proceeds_sol = ((m.proceeds_sol + net_sol_out) * 1e6).round() / 1e6;
                m.realized_sol = m.proceeds_sol;
                m.last_price_sol = v_sol_now / v_tokens_now;
                m.last_v_sol = v_sol_now;
                m.last_v_tokens = v_tokens_now;
                let q = m.pending_full_sell.take();
                if q.is_none() {
                    m.in_flight_sell = false;
                }
                q
            } else {
                None
            };
            self.emit_paper_positions(None);
            if let Some(full_reason) = queued_full {
                sell_pct = 100;
                reason = full_reason;
                continue;
            }
            return;
        }
        }
    }

    /// 400ms on-chain `processed` curve/vault monitor loop (exact same cadence & ExitEngine as Real SOL).
    /// Idle (0 RPC calls) whenever no shadow positions are open.
    pub async fn run_monitor_loop(self: Arc<Self>) {
        let mut ticker = tokio::time::interval(Duration::from_millis(400));
        loop {
            ticker.tick().await;
            if !self.active.load(Ordering::Relaxed) {
                continue;
            }
            let positions = self.exits.list_positions();
            if positions.is_empty() {
                continue;
            }
            let mut keys: Vec<String> = Vec::with_capacity(positions.len() * 2);
            let mut key_slices: Vec<(usize, usize)> = Vec::with_capacity(positions.len());
            for pos in &positions {
                let start = keys.len();
                match pos.venue {
                    Venue::PumpFun => {
                        keys.push(bs58_pk(&pos.pool_or_curve));
                        key_slices.push((start, 1));
                    }
                    Venue::PumpSwap if pos.dex_accounts.len() >= 9 => {
                        keys.push(bs58_pk(&pos.dex_accounts[7]));
                        keys.push(bs58_pk(&pos.dex_accounts[8]));
                        key_slices.push((start, 2));
                    }
                    _ => {
                        key_slices.push((start, 0));
                    }
                }
            }
            let Some(vals) = self.fetch_multiple_accounts(&keys).await else {
                continue;
            };
            let ts_secs = now_secs();
            let ts_ms = now_ms();

            for (pos, &(start, count)) in positions.iter().zip(key_slices.iter()) {
                let (price_sol, v_sol_lamports, real_sol_lamports, v_tokens_ui) = match (pos.venue, count) {
                    (Venue::PumpFun, 1) => {
                        let parsed = vals
                            .get(start)
                            .and_then(decode_b64_account)
                            .and_then(|b| parse_pumpfun_curve(&b));
                        if let Some((vt, vs, rs, complete)) = parsed {
                            if complete || vt <= 0.0 || vs == 0 {
                                self.spawn_sell(pos.mint, 100, "Graduated (curve complete)".to_string());
                                continue;
                            }
                            let px = (vs as f64 / 1e9) / vt;
                            (px, vs, rs, vt)
                        } else {
                            continue;
                        }
                    }
                    (Venue::PumpSwap, 2) => {
                        let base_raw = vals.get(start).and_then(decode_b64_account).and_then(|b| parse_spl_amount(&b));
                        let quote_raw = vals.get(start + 1).and_then(decode_b64_account).and_then(|b| parse_spl_amount(&b));
                        if let (Some(b), Some(q)) = (base_raw, quote_raw) {
                            let bu = b as f64 / 1e6;
                            let px = if bu > 0.0 { (q as f64 / 1e9) / bu } else { 0.0 };
                            (px, q, q, bu)
                        } else {
                            continue;
                        }
                    }
                    _ => continue,
                };

                if price_sol <= 0.0 {
                    continue;
                }
                let mut in_flight = false;
                let mut sell_cooling_down = false;
                if let Some(mut m) = self.meta.get_mut(&pos.mint) {
                    m.last_price_sol = price_sol;
                    m.last_v_sol = v_sol_lamports as f64 / 1e9;
                    m.last_v_tokens = v_tokens_ui;
                    in_flight = m.in_flight_sell;
                    sell_cooling_down = ts_ms.saturating_sub(m.last_sell_at_ms) < 1_000;
                }
                if in_flight {
                    continue;
                }

                let ui_tokens = pos.token_balance as f64 / 1e6;
                if let Some(order) = self.exits.on_price_update_with_real_sol(
                    &pos.mint,
                    price_sol,
                    ui_tokens,
                    v_sol_lamports,
                    real_sol_lamports,
                    ts_secs,
                    !sell_cooling_down,
                ) {
                    self.spawn_sell(pos.mint, order.sell_pct.min(100) as u8, order.reason.to_string());
                }
            }
            self.emit_paper_positions(None);
        }
    }

    pub fn emit_paper_positions(&self, closed: Option<Value>) {
        let positions = self.exits.list_positions();
        let ui_positions: Vec<Value> = positions
            .into_iter()
            .map(|pos| {
                let m_str = bs58_pk(&pos.mint);
                let meta = self.meta.get(&pos.mint);
                let symbol = meta
                    .as_ref()
                    .map(|m| m.symbol.clone())
                    .unwrap_or_else(|| m_str[..m_str.len().min(5)].to_string());
                let ui_tokens = pos.token_balance as f64 / 1e6;
                let init_toks = if pos.initial_tokens > 0.0 {
                    pos.initial_tokens
                } else {
                    ui_tokens
                };
                let entry_price = if init_toks > 0.0 {
                    pos.entry_price_sol / init_toks
                } else {
                    pos.entry_price_sol
                };
                let price = meta
                    .as_ref()
                    .map(|m| m.last_price_sol)
                    .filter(|&p| p > 0.0)
                    .unwrap_or(entry_price);
                let proceeds = meta.as_ref().map(|m| m.proceeds_sol).unwrap_or(0.0);
                let realized = meta.as_ref().map(|m| m.realized_sol).unwrap_or(0.0);
                json!({
                    "id": format!("paper_{}", &m_str[..m_str.len().min(12)]),
                    "mint": m_str,
                    "symbol": symbol,
                    "venue": pos.venue,
                    "kolId": pos.kol_id,
                    "openedAt": pos.opened_at_secs * 1_000,
                    "openedSlot": pos.opened_slot,
                    "entrySol": meta.as_ref().map(|m| m.entry_sol_with_fees).unwrap_or(pos.entry_price_sol),
                    "initialTokens": init_toks,
                    "tokens": ui_tokens,
                    "entryPrice": entry_price,
                    "price": price,
                    "realizedSol": realized,
                    "proceedsSol": proceeds,
                    "pendingSell": Value::Null,
                })
            })
            .collect();

        let mut ev = json!({
            "type": "position_updated",
            "ts": now_ms(),
            "paper": true,
            "positions": ui_positions,
        });
        if let Some(cl) = closed {
            ev["closed"] = cl;
        }
        let _ = self.outbound_tx.send(json!({
            "type": "event",
            "event": ev,
        }));
    }
}
