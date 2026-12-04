//! Isolated Rust-Native Shadow (Paper) Trader (`E2x1` Pump.fun copy-trading parity).
//!
//! Runs ONLY when `shadow_mode == true`, reusing the exact same LocalShred `TriggerEvent`s,
//! `ExitEngine`, live Yellowstone Geyser `CurveCache`, and 0-slot / 1-slot mirrored watchlist sell
//! detector as Real SOL — with ZERO signing, ZERO transaction transmission, and ZERO shared state
//! with the live `RUNNING` engine.

use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex, RwLock,
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use dashmap::DashMap;
use serde_json::{json, Value};
use tokio::sync::broadcast;
use tracing::{info, warn};

use crate::executor::{ExecutorRuntimeConfig, TOKEN_2022_PROGRAM_ID};
use crate::exits::{ExitEngine, ManagedPosition};
use crate::ingest::shredstream::ShredStreamIngestor;
use crate::ingest::state::CurveCache;
use crate::ingest::types::{PubkeyBytes, TriggerEvent, TriggerKind, Venue, WSOL_MINT};

#[derive(Debug, Clone)]
struct ShadowPosMeta {
    symbol: String,
    entry_sol: f64,
    last_price_sol: f64,
}

pub struct ShadowTrader {
    exits: Arc<ExitEngine>,
    curves: CurveCache,
    meta: DashMap<PubkeyBytes, ShadowPosMeta>,
    active: AtomicBool,
    next_id: AtomicU64,
    open_lock: Mutex<()>,
    rpc_url: RwLock<String>,
    http: reqwest::Client,
    outbound_tx: broadcast::Sender<Value>,
    shredstream: Arc<ShredStreamIngestor>,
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

fn read_u64_le(buf: &[u8], off: usize) -> Option<u64> {
    if buf.len() < off + 8 {
        return None;
    }
    Some(u64::from_le_bytes(buf[off..off + 8].try_into().ok()?))
}

/// Parses Pump.fun BondingCurve account (`17b7f83760d8ac60`):
/// returns `(v_tokens_ui, v_sol_lamports, complete)`.
fn parse_pumpfun_curve(buf: &[u8]) -> Option<(f64, u64, bool)> {
    const CURVE_DISC: [u8; 8] = [0x17, 0xb7, 0xf8, 0x37, 0x60, 0xd8, 0xac, 0x60];
    if buf.len() < 49 || buf[0..8] != CURVE_DISC {
        return None;
    }
    let v_tokens_raw = read_u64_le(buf, 8)?;
    let v_sol = read_u64_le(buf, 16)?;
    let complete = buf[48] == 1;
    Some((v_tokens_raw as f64 / 1e6, v_sol, complete))
}

impl ShadowTrader {
    pub fn new(
        exits: Arc<ExitEngine>,
        curves: CurveCache,
        rpc_url: String,
        outbound_tx: broadcast::Sender<Value>,
        shredstream: Arc<ShredStreamIngestor>,
    ) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap_or_default();
        Self {
            exits,
            curves,
            meta: DashMap::new(),
            active: AtomicBool::new(false),
            next_id: AtomicU64::new(1),
            open_lock: Mutex::new(()),
            rpc_url: RwLock::new(rpc_url),
            http,
            outbound_tx,
            shredstream,
        }
    }

    pub fn set_rpc_url(&self, url: String) {
        if !url.trim().is_empty() {
            if let Ok(mut g) = self.rpc_url.write() {
                *g = url;
            }
        }
    }

    fn current_rpc_url(&self) -> String {
        self.rpc_url.read().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn exits(&self) -> Arc<ExitEngine> {
        Arc::clone(&self.exits)
    }

    pub fn set_active(&self, active: bool) {
        let prev = self.active.swap(active, Ordering::Relaxed);
        if prev && !active {
            for p in self.exits.list_positions() {
                self.exits.remove_by_ata(&p.bot_token_account);
                self.meta.remove(&p.bot_token_account);
            }
            self.emit_paper_positions(None);
        }
    }

    pub fn on_shadow_trigger(
        self: &Arc<Self>,
        trigger: TriggerEvent,
        _cfg: ExecutorRuntimeConfig,
        _total_variants: usize,
    ) {
        if !self.active.load(Ordering::Relaxed) {
            return;
        }
        if trigger.venue != Venue::PumpFun || trigger.mint == WSOL_MINT {
            return;
        }
        let me = Arc::clone(self);
        tokio::spawn(async move {
            me.simulate_buy(trigger).await;
        });
    }

    /// Reads live bonding-curve reserves from Yellowstone Geyser `CurveCache` first (0-RPC),
    /// falling back to Helius HTTP RPC `getAccountInfo`.
    async fn resolve_curve(&self, pool_pda: &PubkeyBytes) -> Option<(f64, u64, bool)> {
        if let Some(c) = self.curves.get(pool_pda) {
            if c.virtual_token_reserves > 0 && c.virtual_sol_reserves > 0 {
                return Some((
                    c.virtual_token_reserves as f64 / 1e6,
                    c.virtual_sol_reserves,
                    c.complete,
                ));
            }
        }
        let rpc = self.current_rpc_url();
        if rpc.trim().is_empty() {
            return None;
        }
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "getAccountInfo",
            "params": [bs58_pk(pool_pda), { "encoding": "base64", "commitment": "processed" }]
        });
        let resp = self.http.post(&rpc).json(&req).send().await.ok()?;
        let v = resp.json::<Value>().await.ok()?;
        let b64 = v.pointer("/result/value/data/0")?.as_str()?;
        let buf = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
        parse_pumpfun_curve(&buf)
    }

    async fn simulate_buy(self: Arc<Self>, trigger: TriggerEvent) {
        let (kol_id, kol_wallet, buy_lamports) = match &trigger.kind {
            TriggerKind::KolBuy {
                kol_id,
                kol_wallet,
                buy_size_lamports,
                ..
            } => (kol_id.clone(), *kol_wallet, *buy_size_lamports),
        };
        let entry_sol = buy_lamports as f64 / 1e9;
        // Never fall back to a fake 30 SOL initial curve — if live reserves are unavailable, skip
        // to prevent phantom +200% or frozen 0.0% Paper PnL.
        let Some((v_tok, v_sol, complete)) = self.resolve_curve(&trigger.pool_pda).await else {
            warn!(
                mint = %bs58_pk(&trigger.mint),
                pool = %bs58_pk(&trigger.pool_pda),
                "Shadow BUY skipped: live bonding-curve reserves unavailable"
            );
            return;
        };
        if complete || v_tok <= 0.0 || v_sol == 0 {
            return;
        }
        let v_sol_f = v_sol as f64 / 1e9;
        let net_sol = entry_sol * 0.99; // 1% Pump.fun fee
        let tokens_out_ui = (v_tok * net_sol) / (v_sol_f + net_sol);
        let raw_tokens = (tokens_out_ui * 1e6).round().max(1.0) as u64;
        let unit_px = if tokens_out_ui > 0.0 {
            entry_sol / tokens_out_ui
        } else {
            0.0
        };
        let is_token_2022 = trigger.dex_accounts.get(8) == Some(&TOKEN_2022_PROGRAM_ID);
        let mint_s = bs58_pk(&trigger.mint);
        let sym = mint_s[..mint_s.len().min(5)].to_string();

        // Synthesize a unique per-position ephemeral token account key for Shadow pyramiding.
        let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut synthetic_ata = trigger.mint;
        synthetic_ata[0..8].copy_from_slice(&seq.to_le_bytes());

        {
            let _guard = self.open_lock.lock().unwrap();
            self.exits.register_position(ManagedPosition {
                mint: trigger.mint,
                pool_or_curve: trigger.pool_pda,
                bot_token_account: synthetic_ata,
                venue: Venue::PumpFun,
                is_token_2022,
                opened_at_secs: now_secs(),
                opened_slot: self.shredstream.latest_slot().max(trigger.trigger_slot),
                entry_sol,
                token_balance: raw_tokens,
                initial_tokens: tokens_out_ui,
                dex_accounts: trigger.dex_accounts.clone(),
                kol_wallet: Some(kol_wallet),
                kol_id: Some(kol_id),
            });
            self.meta.insert(
                synthetic_ata,
                ShadowPosMeta {
                    symbol: sym,
                    entry_sol,
                    last_price_sol: unit_px,
                },
            );
        }
        info!(
            mint = %mint_s,
            entry_sol = format!("{entry_sol:.4}"),
            "Shadow copy-trade BUY opened (live curve reserves)"
        );
        self.emit_paper_positions(None);
    }

    /// 0-slot / 1-slot mirrored exit in Shadow Mode when the originating watchlist wallet sells.
    pub fn on_mirror_exit(&self, ata: PubkeyBytes) {
        if !self.active.load(Ordering::Relaxed) {
            return;
        }
        let _ = self.close_shadow_position(ata, "Mirror watchlist exit");
    }

    pub fn manual_sell(&self, mint: PubkeyBytes, pct: u8) -> bool {
        self.manual_sell_for_kol(mint, None, pct)
    }

    /// Closes shadow positions on `mint`, optionally scoped to a single `kol_id`
    /// so cross-KOL mirror sells on the same mint never close another wallet's runner.
    pub fn manual_sell_for_kol(&self, mint: PubkeyBytes, kol_id: Option<&str>, _pct: u8) -> bool {
        let positions = self.exits.get_positions_by_mint(&mint);
        let reason = if kol_id.is_some() {
            "Mirror watchlist exit"
        } else {
            "Manual paper sell"
        };
        let mut closed_any = false;
        for pos in positions {
            if let Some(target_kol) = kol_id {
                if pos.kol_id.as_deref() != Some(target_kol) {
                    continue;
                }
            }
            if self.close_shadow_position(pos.bot_token_account, reason) {
                closed_any = true;
            }
        }
        closed_any
    }

    fn close_shadow_position(&self, ata: PubkeyBytes, reason: &str) -> bool {
        let Some(pos) = self.exits.get_by_ata(&ata) else {
            return false;
        };
        let meta = self.meta.remove(&ata).map(|(_, m)| m);
        self.exits.remove_by_ata(&ata);

        // Prefer live Yellowstone Geyser CurveCache spot price at exit (prevents stale -1.0% flat exits)
        let live_px = self.curves.get(&pos.pool_or_curve).and_then(|c| {
            if c.virtual_token_reserves > 0 && c.virtual_sol_reserves > 0 {
                Some((c.virtual_sol_reserves as f64 / 1e9) / (c.virtual_token_reserves as f64 / 1e6))
            } else {
                None
            }
        });
        let cur_px = live_px
            .or_else(|| meta.as_ref().map(|m| m.last_price_sol))
            .unwrap_or(0.0);
        let ui_tokens = pos.token_balance as f64 / 1e6;
        let proceeds = (ui_tokens * cur_px * 0.99).max(0.0);
        let pnl = proceeds - pos.entry_sol;
        let mint_s = bs58_pk(&pos.mint);
        let ata_s = bs58_pk(&ata);

        let closed_rec = json!({
            "id": format!("cl_paper_{}", &ata_s[..ata_s.len().min(12)]),
            "mint": mint_s,
            "symbol": meta.as_ref().map(|m| m.symbol.clone()).unwrap_or_else(|| mint_s[..mint_s.len().min(5)].to_string()),
            "venue": pos.venue,
            "kolId": pos.kol_id,
            "openedAt": pos.opened_at_secs * 1_000,
            "entrySol": pos.entry_sol,
            "proceedsSol": proceeds,
            "exitSol": proceeds,
            "pnlSol": pnl,
            "exitReason": reason,
            "reason": reason,
            "closedAt": now_ms(),
        });
        info!(mint = %mint_s, reason, pnl_sol = format!("{pnl:+.4}"), "Shadow position closed");
        self.emit_paper_positions(Some(closed_rec));
        true
    }

    pub fn emit_paper_positions(&self, closed: Option<Value>) {
        let positions: Vec<Value> = self
            .exits
            .list_positions()
            .into_iter()
            .map(|p| {
                let m = bs58_pk(&p.mint);
                let ata_s = bs58_pk(&p.bot_token_account);
                let meta = self.meta.get(&p.bot_token_account);
                let px = meta.as_ref().map(|x| x.last_price_sol).unwrap_or(0.0);
                let sym = meta
                    .as_ref()
                    .map(|x| x.symbol.clone())
                    .unwrap_or_else(|| m[..m.len().min(5)].to_string());
                let ui_tokens = p.token_balance as f64 / 1e6;
                json!({
                    "id": format!("paper_{}", &ata_s[..ata_s.len().min(12)]),
                    "mint": m,
                    "symbol": sym,
                    "venue": p.venue,
                    "kolId": p.kol_id,
                    "openedAt": p.opened_at_secs * 1_000,
                    "openedSlot": p.opened_slot,
                    "entrySol": p.entry_sol,
                    "initialTokens": p.initial_tokens,
                    "tokens": ui_tokens,
                    "entryPrice": if p.initial_tokens > 0.0 { p.entry_sol / p.initial_tokens } else { 0.0 },
                    "price": px,
                    "realizedSol": 0.0,
                    "pendingSell": Value::Null
                })
            })
            .collect();

        let _ = self.outbound_tx.send(json!({
            "type": "event",
            "event": {
                "type": "paper_positions_updated",
                "ts": now_ms(),
                "positions": positions,
                "closed": closed,
            }
        }));
    }

    /// Batched 1.5s curve mark-to-market updater for UI display in SHADOW mode:
    /// reads Yellowstone Geyser `CurveCache` first, then fetches any remaining curves in a
    /// SINGLE `getMultipleAccounts` RPC call (zero per-position 429 rate limits).
    pub async fn run_monitor_loop(self: Arc<Self>) {
        let mut ticker = tokio::time::interval(Duration::from_millis(1_500));
        loop {
            ticker.tick().await;
            if !self.active.load(Ordering::Relaxed) {
                continue;
            }
            let open = self.exits.list_positions();
            if open.is_empty() {
                continue;
            }

            let mut need_rpc: Vec<ManagedPosition> = Vec::new();
            for pos in open {
                if let Some(c) = self.curves.get(&pos.pool_or_curve) {
                    if c.complete {
                        self.close_shadow_position(pos.bot_token_account, "Curve graduated");
                        continue;
                    }
                    if c.virtual_token_reserves > 0 && c.virtual_sol_reserves > 0 {
                        let px = (c.virtual_sol_reserves as f64 / 1e9)
                            / (c.virtual_token_reserves as f64 / 1e6);
                        if let Some(mut m) = self.meta.get_mut(&pos.bot_token_account) {
                            m.last_price_sol = px;
                        }
                        continue;
                    }
                }
                need_rpc.push(pos);
            }

            if !need_rpc.is_empty() {
                let rpc = self.current_rpc_url();
                if !rpc.trim().is_empty() {
                    let keys: Vec<String> = need_rpc.iter().map(|p| bs58_pk(&p.pool_or_curve)).collect();
                    let body = json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "method": "getMultipleAccounts",
                        "params": [keys, { "encoding": "base64", "commitment": "processed" }]
                    });
                    if let Ok(resp) = self.http.post(&rpc).json(&body).send().await {
                        if let Ok(val) = resp.json::<Value>().await {
                            if let Some(arr) = val.pointer("/result/value").and_then(|v| v.as_array()) {
                                for (pos, entry) in need_rpc.iter().zip(arr.iter()) {
                                    let parsed = entry
                                        .pointer("/data/0")
                                        .and_then(|s| s.as_str())
                                        .and_then(|b64| base64::engine::general_purpose::STANDARD.decode(b64).ok())
                                        .and_then(|buf| parse_pumpfun_curve(&buf));
                                    if let Some((v_tok, v_sol, complete)) = parsed {
                                        if complete {
                                            self.close_shadow_position(pos.bot_token_account, "Curve graduated");
                                            continue;
                                        }
                                        if v_tok > 0.0 && v_sol > 0 {
                                            let px = (v_sol as f64 / 1e9) / v_tok;
                                            if let Some(mut m) = self.meta.get_mut(&pos.bot_token_account) {
                                                m.last_price_sol = px;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            self.emit_paper_positions(None);
        }
    }
}
