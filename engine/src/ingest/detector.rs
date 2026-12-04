//! Ultra-low-latency 0-slot / 1-slot Pump.fun Bonding-Curve Copy-Trading Detector (`E2x1` spec).
//!
//! Pure watchlist signal source:
//! - Detects direct & router-wrapped Pump.fun (`6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P`) buys
//!   by any enabled watchlist wallet.
//! - Sizes each buy proportionally to the copied wallet's SOL spend (`copy_ratio`, clamped to
//!   `[min_buy_lamports, max_buy_lamports]`).
//! - Detects direct & router-wrapped Pump.fun sells by any enabled watchlist wallet for immediate
//!   0-slot / 1-slot 100% mirror exits.

use std::sync::RwLock;
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use tracing::info;

use super::state::WatchlistCache;
use super::types::{
    compute_opportunity_key, CopyTradeConfig, DecodedInstruction, DecodedTx, PubkeyBytes,
    StrategyId, TriggerEvent, TriggerKind, Venue, WSOL_MINT,
};

/// Pump.fun Bonding Curve Program ID (`6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P`).
pub const PUMPFUN_PROGRAM_ID: PubkeyBytes = [
    0x01, 0x56, 0xe0, 0xf6, 0x93, 0x66, 0x5a, 0xcf,
    0x44, 0xdb, 0x15, 0x68, 0xbf, 0x17, 0x5b, 0xaa,
    0x51, 0x89, 0xcb, 0x97, 0xf5, 0xd2, 0xff, 0x3b,
    0x65, 0x5d, 0x2b, 0xb6, 0xfd, 0x6d, 0x18, 0xb0,
];

/// 8-byte Anchor discriminators for Pump.fun buy & sell instructions.
pub const DISC_PUMPFUN_BUY: [u8; 8] = [0x66, 0x06, 0x3d, 0x12, 0x01, 0xda, 0xeb, 0xea];
pub const DISC_PUMPFUN_BUY_V2: [u8; 8] = [0xb8, 0x17, 0xee, 0x61, 0x67, 0xc5, 0xd3, 0x3d];
pub const DISC_PUMPFUN_BUY_V3: [u8; 8] = [0x07, 0x05, 0x1d, 0xc4, 0xf5, 0x17, 0x65, 0x50];
pub const DISC_PUMPFUN_BUY_EXACT_QUOTE_V3: [u8; 8] = [0xc6, 0x2e, 0x15, 0x52, 0xb4, 0xd9, 0xe8, 0x70];
pub const DISC_PUMPFUN_BUY_EXACT_QUOTE_IN_V2: [u8; 8] = [0xc2, 0xab, 0x1c, 0x46, 0x68, 0x4d, 0x5b, 0x2f];
pub const DISC_PUMPFUN_BUY_EXACT_QUOTE_IN_V3: [u8; 8] = [0xe1, 0xf7, 0x50, 0x1e, 0xd5, 0xb3, 0x84, 0x88];
pub const DISC_PUMPFUN_BUY_EXACT_SOL_IN: [u8; 8] = [0x38, 0xfc, 0x74, 0x08, 0x9e, 0xdf, 0xcd, 0x5f];
pub const DISC_PUMPFUN_BUY_EXACT_SOL_IN_V2: [u8; 8] = [0x5e, 0x8f, 0xa6, 0x98, 0x98, 0x76, 0x18, 0x2a];
pub const DISC_PUMPFUN_BUY_EXACT_SOL_IN_V3: [u8; 8] = [0x2a, 0x39, 0xbe, 0xb0, 0x4b, 0x3d, 0x9e, 0x7f];

pub const DISC_PUMPFUN_SELL: [u8; 8] = [0x33, 0xe6, 0x85, 0xa4, 0x01, 0x7f, 0x83, 0xad];
pub const DISC_PUMPFUN_SELL_V2: [u8; 8] = [0x5d, 0xf6, 0x82, 0x3c, 0xe7, 0xe9, 0x40, 0xb2];
pub const DISC_PUMPFUN_SELL_V3: [u8; 8] = [0x1c, 0x92, 0xde, 0x77, 0x26, 0xc4, 0x69, 0xd5];

// Verified mainnet Pump.fun static accounts for zero-RPC 18-account Pump.fun Buy assembly.
const PUMP_GLOBAL: PubkeyBytes = [0x3a, 0x86, 0x5e, 0x69, 0xee, 0x0f, 0x54, 0x80, 0xca, 0xbc, 0xf6, 0x63, 0x57, 0xe4, 0xdc, 0x2f, 0x18, 0xd5, 0x8d, 0x45, 0xc1, 0xea, 0x74, 0x89, 0xfb, 0x37, 0x23, 0xd9, 0x79, 0x3c, 0x72, 0xa6];
const PUMP_FEE_STD: PubkeyBytes = [0x17, 0x6c, 0xb2, 0x84, 0xb5, 0xbc, 0x50, 0x95, 0xcc, 0x34, 0x30, 0x16, 0x93, 0xe2, 0xcf, 0x68, 0xe2, 0x22, 0x4b, 0x41, 0x8c, 0x63, 0x9c, 0x45, 0xc8, 0xa6, 0x85, 0x58, 0x68, 0x5a, 0x08, 0x6d];
const PUMP_FEE_MAYHEM: PubkeyBytes = [0xe8, 0x93, 0x14, 0x1f, 0xb1, 0x8e, 0x9f, 0x15, 0x74, 0xd8, 0x10, 0xe1, 0x78, 0xe1, 0x9e, 0x30, 0x60, 0x4e, 0x31, 0x75, 0xaa, 0x2e, 0x4a, 0x32, 0xdf, 0xc8, 0x60, 0x07, 0x27, 0xd1, 0x07, 0x09];
const PUMP_EVENT_AUTH: PubkeyBytes = [0xac, 0xf1, 0x36, 0xeb, 0x01, 0xfc, 0x1c, 0x4e, 0x88, 0x3d, 0x23, 0xc8, 0xb5, 0x84, 0x4a, 0xb5, 0x9a, 0x37, 0xf6, 0x6a, 0xdd, 0x57, 0xc5, 0xe9, 0xac, 0x3b, 0x53, 0xe0, 0x59, 0xd3, 0x5c, 0x64];
const PUMP_GLOBAL_VOL: PubkeyBytes = [0xfa, 0x09, 0x11, 0xa5, 0x48, 0x63, 0x41, 0x2d, 0x63, 0x1f, 0x4e, 0x07, 0x87, 0x03, 0x29, 0x6c, 0x03, 0x5f, 0x0d, 0x13, 0x33, 0xa0, 0xd9, 0xc8, 0x83, 0x8d, 0x73, 0xb7, 0x10, 0xfe, 0x6e, 0x2d];
const PUMP_FEE_CFG: PubkeyBytes = [0x6f, 0x9a, 0xb4, 0xa4, 0xf1, 0x95, 0x8d, 0xc0, 0xa9, 0xc9, 0x4c, 0x3f, 0xb7, 0x2c, 0x07, 0x99, 0x58, 0x43, 0xed, 0xa4, 0x85, 0xe3, 0xa2, 0x4f, 0x10, 0xc6, 0x93, 0x99, 0xf8, 0x19, 0x94, 0x0f];
const PUMP_FEE_PROG: PubkeyBytes = [0x0c, 0x35, 0xff, 0xa9, 0x05, 0x5a, 0x8e, 0x56, 0x8d, 0xa8, 0xf7, 0xbc, 0x07, 0x56, 0x15, 0x27, 0x4c, 0xf1, 0xc9, 0x2c, 0xa4, 0x1f, 0x40, 0x00, 0x9c, 0x51, 0x6a, 0xa4, 0x14, 0xc2, 0x7c, 0x70];
const PUMP_BUYBACK_0: PubkeyBytes = [0x43, 0x9e, 0x65, 0x10, 0xc0, 0x3d, 0x65, 0xfa, 0xd9, 0x31, 0xe8, 0x9d, 0x04, 0xbe, 0x0b, 0xb7, 0x0d, 0x51, 0x97, 0x1f, 0x51, 0xc4, 0x15, 0xfb, 0x34, 0x4c, 0x07, 0xdb, 0x41, 0x9f, 0x21, 0x22];
const ATA_PROGRAM_ID: PubkeyBytes = [0x8c, 0x97, 0x25, 0x8f, 0x4e, 0x24, 0x89, 0xf1, 0xbb, 0x3d, 0x10, 0x29, 0x14, 0x8e, 0x0d, 0x83, 0x0b, 0x5a, 0x13, 0x99, 0xda, 0xff, 0x10, 0x84, 0x04, 0x8e, 0x7b, 0xd8, 0xdb, 0xe9, 0xf8, 0x59];
const SYSTEM_PROGRAM_ID: PubkeyBytes = [0u8; 32];

fn find_pda(seeds: &[&[u8]], program_id: &PubkeyBytes) -> PubkeyBytes {
    const PDA_MARKER: &[u8] = b"ProgramDerivedAddress";
    for bump in (0u8..=255).rev() {
        let mut h = Sha256::new();
        for s in seeds {
            h.update(s);
        }
        h.update([bump]);
        h.update(program_id);
        h.update(PDA_MARKER);
        let digest = h.finalize();
        let mut cand = [0u8; 32];
        cand.copy_from_slice(&digest);
        if ed25519_dalek::VerifyingKey::from_bytes(&cand).is_err() {
            return cand;
        }
    }
    [0u8; 32]
}

/// Derives Pump.fun's `creator_vault` PDA (`["creator-vault", creator]`) for live sell refreshes.
pub fn derive_pumpfun_creator_vault(creator: &PubkeyBytes) -> PubkeyBytes {
    find_pda(&[b"creator-vault", creator], &PUMPFUN_PROGRAM_ID)
}

/// Zero-RPC, zero-ALT 18-account Pump.fun Buy account assembly.
fn build_local_pumpfun_buy_accounts(
    mint: PubkeyBytes,
    bonding_curve: PubkeyBytes,
    creator_fallback: PubkeyBytes,
    is_token_2022: bool,
    is_mayhem: bool,
    source_accounts: &[PubkeyBytes],
) -> Vec<PubkeyBytes> {
    let is_classic_layout = source_accounts.get(2) == Some(&mint)
        && source_accounts.get(3) == Some(&bonding_curve);
    let pick = |idx: usize, fallback: PubkeyBytes| -> PubkeyBytes {
        if !is_classic_layout {
            return fallback;
        }
        source_accounts
            .get(idx)
            .copied()
            .filter(|k| *k != [0u8; 32])
            .unwrap_or(fallback)
    };
    let token_prog = pick(
        8,
        if is_token_2022 {
            crate::executor::TOKEN_2022_PROGRAM_ID
        } else {
            crate::executor::SPL_TOKEN_PROGRAM_ID
        },
    );
    let fee_recipient = pick(1, if is_mayhem { PUMP_FEE_MAYHEM } else { PUMP_FEE_STD });
    let assoc_curve = pick(4, find_pda(&[&bonding_curve, &token_prog, &mint], &ATA_PROGRAM_ID));
    let derived_cv = find_pda(&[b"creator-vault", &creator_fallback], &PUMPFUN_PROGRAM_ID);
    let creator_vault = if source_accounts.is_empty() {
        derived_cv
    } else {
        pick(9, derived_cv)
    };
    let bc_v2 = pick(16, find_pda(&[b"bonding-curve-v2", &mint], &PUMPFUN_PROGRAM_ID));
    vec![
        PUMP_GLOBAL,        // [0] global
        fee_recipient,      // [1] fee_recipient
        mint,               // [2] mint
        bonding_curve,      // [3] bonding_curve
        assoc_curve,        // [4] associated_bonding_curve
        [0u8; 32],          // [5] assoc_user (substituted with ephemeral token account in builder)
        [0u8; 32],          // [6] user (substituted with hot_wallet in builder)
        SYSTEM_PROGRAM_ID,  // [7] system_program
        token_prog,         // [8] token_program (Token-2022 or SPL)
        creator_vault,      // [9] creator_vault
        PUMP_EVENT_AUTH,    // [10] event_authority
        PUMPFUN_PROGRAM_ID, // [11] program
        PUMP_GLOBAL_VOL,    // [12] global_volume_accumulator
        [0u8; 32],          // [13] user_volume_accumulator (substituted in builder)
        PUMP_FEE_CFG,       // [14] fee_config
        PUMP_FEE_PROG,      // [15] fee_program
        bc_v2,              // [16] bonding_curve_v2
        PUMP_BUYBACK_0,     // [17] buyback_fee_recipient
    ]
}

#[inline]
fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

#[inline]
fn read_u64(data: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_le_bytes(data.get(off..off + 8)?.try_into().ok()?))
}

#[inline]
pub fn is_pumpfun_buy_disc(disc: &[u8]) -> bool {
    disc == DISC_PUMPFUN_BUY
        || disc == DISC_PUMPFUN_BUY_V2
        || disc == DISC_PUMPFUN_BUY_V3
        || disc == DISC_PUMPFUN_BUY_EXACT_SOL_IN
        || disc == DISC_PUMPFUN_BUY_EXACT_SOL_IN_V2
        || disc == DISC_PUMPFUN_BUY_EXACT_SOL_IN_V3
        || disc == DISC_PUMPFUN_BUY_EXACT_QUOTE_V3
        || disc == DISC_PUMPFUN_BUY_EXACT_QUOTE_IN_V2
        || disc == DISC_PUMPFUN_BUY_EXACT_QUOTE_IN_V3
}

#[inline]
pub fn is_pumpfun_sell_disc(disc: &[u8]) -> bool {
    disc == DISC_PUMPFUN_SELL || disc == DISC_PUMPFUN_SELL_V2 || disc == DISC_PUMPFUN_SELL_V3
}

struct ParsedPumpFunBuy {
    mint: PubkeyBytes,
    pool_pda: PubkeyBytes,
    estimated_spend: u64,
    copied_tokens_out: u64,
    ix_accounts: Vec<PubkeyBytes>,
}

fn parse_pumpfun_buy_ix(ix: &DecodedInstruction) -> Option<ParsedPumpFunBuy> {
    if ix.program_id != PUMPFUN_PROGRAM_ID {
        return None;
    }
    let disc: [u8; 8] = ix.data.get(0..8)?.try_into().ok()?;
    let is_exact_in = disc == DISC_PUMPFUN_BUY_EXACT_QUOTE_V3
        || disc == DISC_PUMPFUN_BUY_EXACT_QUOTE_IN_V2
        || disc == DISC_PUMPFUN_BUY_EXACT_QUOTE_IN_V3
        || disc == DISC_PUMPFUN_BUY_EXACT_SOL_IN
        || disc == DISC_PUMPFUN_BUY_EXACT_SOL_IN_V2
        || disc == DISC_PUMPFUN_BUY_EXACT_SOL_IN_V3;
    let is_amount_max_sol =
        disc == DISC_PUMPFUN_BUY || disc == DISC_PUMPFUN_BUY_V2 || disc == DISC_PUMPFUN_BUY_V3;
    if !is_exact_in && !is_amount_max_sol {
        return None;
    }

    let is_v2_layout = ix.accounts.get(2) == Some(&WSOL_MINT);
    let (mint, pool_pda) = if is_v2_layout {
        let m = *ix.accounts.get(1)?;
        let curve = find_pda(&[b"bonding-curve", &m], &PUMPFUN_PROGRAM_ID);
        (m, curve)
    } else {
        (*ix.accounts.get(2)?, *ix.accounts.get(3)?)
    };

    let (estimated_spend, copied_tokens_out) = if is_exact_in {
        let sol_in = read_u64(&ix.data, 8)?;
        let min_tok = read_u64(&ix.data, 16).unwrap_or(0);
        (sol_in, min_tok)
    } else {
        let tok_amt = read_u64(&ix.data, 8)?;
        let max_sol = read_u64(&ix.data, 16).unwrap_or(0);
        // Estimate actual spend conservatively from max_sol (typical ~20% slippage -> ~83% of max_sol)
        let est = if max_sol > 0 {
            (max_sol as u128 * 83 / 100) as u64
        } else {
            0
        };
        (est, tok_amt)
    };

    Some(ParsedPumpFunBuy {
        mint,
        pool_pda,
        estimated_spend,
        copied_tokens_out,
        ix_accounts: ix.accounts.clone(),
    })
}

/// Estimates SOL spend from non-tip SystemProgram::Transfer instructions in a router-wrapped tx.
fn estimate_router_sol_spend(tx: &DecodedTx) -> u64 {
    tx.instructions
        .iter()
        .filter_map(|ix| {
            if ix.program_id == SYSTEM_PROGRAM_ID && ix.data.len() >= 12 && ix.data[0..4] == [2, 0, 0, 0] {
                let lam = read_u64(&ix.data, 4)?;
                if lam >= 50_000_000 {
                    return Some(lam);
                }
            }
            None
        })
        .max()
        .unwrap_or(0)
}

/// Pure watchlist Pump.fun copy-trading signal detector (`E2x1` spec).
pub struct SignalDetector {
    watchlist: WatchlistCache,
    copy_cfg: RwLock<CopyTradeConfig>,
}

impl SignalDetector {
    pub fn new(watchlist: WatchlistCache, copy_cfg: CopyTradeConfig) -> Self {
        Self {
            watchlist,
            copy_cfg: RwLock::new(copy_cfg),
        }
    }

    #[inline]
    pub fn watchlist(&self) -> &WatchlistCache {
        &self.watchlist
    }

    pub fn update_copy_config(&self, next: CopyTradeConfig) {
        if let Ok(mut guard) = self.copy_cfg.write() {
            *guard = next;
        }
    }

    pub fn copy_config(&self) -> CopyTradeConfig {
        self.copy_cfg.read().map(|g| g.clone()).unwrap_or_default()
    }

    /// Inspects a decoded ShredStream transaction and returns Pump.fun copy-trade buy triggers
    /// whenever an enabled watchlist wallet buys on Pump.fun (`6EF8rrecth...`).
    pub fn inspect_tx(&self, tx: &DecodedTx) -> Vec<TriggerEvent> {
        let Some(kol) = tx.signers.iter().find_map(|s| self.watchlist.match_signer(s)) else {
            return Vec::new();
        };

        let detected_at_us = now_us();
        let copy_cfg = self.copy_config();
        let mut out = Vec::new();
        let mut found_direct = false;

        // 1. Direct Pump.fun buy instructions
        for ix in &tx.instructions {
            if let Some(buy) = parse_pumpfun_buy_ix(ix) {
                found_direct = true;
                let dex_accounts = if buy.ix_accounts.get(2) == Some(&WSOL_MINT) {
                    // Normalize 2026 Pump.fun V2/V3 layout into canonical 18-account classic layout
                    let Some(&cv) = buy.ix_accounts.get(10) else {
                        continue;
                    };
                    if cv == [0u8; 32] {
                        continue;
                    }
                    let is_t22 = buy.ix_accounts.get(3) == Some(&crate::executor::TOKEN_2022_PROGRAM_ID)
                        || buy.ix_accounts.contains(&crate::executor::TOKEN_2022_PROGRAM_ID);
                    let is_mayhem = buy.ix_accounts.contains(&PUMP_FEE_MAYHEM);
                    let mut norm = build_local_pumpfun_buy_accounts(
                        buy.mint,
                        buy.pool_pda,
                        kol.pubkey,
                        is_t22,
                        is_mayhem,
                        &[],
                    );
                    if let Some(&abc) = buy.ix_accounts.get(6) {
                        if abc != [0u8; 32] {
                            norm[4] = abc;
                        }
                    }
                    norm[9] = cv;
                    norm
                } else if buy.ix_accounts.len() < 18 {
                    let is_t22 = buy.ix_accounts.get(8) == Some(&crate::executor::TOKEN_2022_PROGRAM_ID);
                    let is_mayhem = buy.ix_accounts.get(1) == Some(&PUMP_FEE_MAYHEM);
                    build_local_pumpfun_buy_accounts(
                        buy.mint,
                        buy.pool_pda,
                        kol.pubkey,
                        is_t22,
                        is_mayhem,
                        &buy.ix_accounts,
                    )
                } else {
                    buy.ix_accounts
                };

                let buy_size_lamports =
                    copy_cfg.size_for_spend(buy.estimated_spend, kol.buy_size_lamports);
                let opportunity_key =
                    compute_opportunity_key(&buy.mint, tx.slot, StrategyId::KolCopyTrade);
                info!(
                    slot = tx.slot,
                    kol = %kol.label,
                    copied_sol = format!("{:.4}", buy.estimated_spend as f64 / 1e9),
                    our_sol = format!("{:.4}", buy_size_lamports as f64 / 1e9),
                    "0-slot Pump.fun copy-trade BUY detected (direct)"
                );
                out.push(TriggerEvent {
                    opportunity_key,
                    strategy_id: StrategyId::KolCopyTrade,
                    trigger_slot: tx.slot,
                    detected_at_us,
                    venue: Venue::PumpFun,
                    mint: buy.mint,
                    quote_mint: WSOL_MINT,
                    pool_pda: buy.pool_pda,
                    dex_accounts,
                    kind: TriggerKind::KolBuy {
                        kol_id: kol.id.clone(),
                        kol_wallet: kol.pubkey,
                        estimated_kol_spend: buy.estimated_spend,
                        buy_size_lamports,
                        copied_tokens_out: buy.copied_tokens_out,
                    },
                });
            }
        }

        // 2. Router-wrapped Pump.fun buys (Axiom / Photon / Trojan / Bloom / FlashX / Padre)
        let has_sell_or_close = tx.instructions.iter().any(|ix| {
            (ix.data.len() >= 8 && is_pumpfun_sell_disc(&ix.data[0..8]))
                || ((ix.program_id == crate::executor::SPL_TOKEN_PROGRAM_ID
                    || ix.program_id == crate::executor::TOKEN_2022_PROGRAM_ID)
                    && ix.data.len() == 1
                    && ix.data[0] == 9)
        });

        if !found_direct && !has_sell_or_close {
            let est_spend = estimate_router_sol_spend(tx);
            'router_scan: for ix in &tx.instructions {
                let accs = &ix.accounts;
                if accs.len() < 16 || !accs.contains(&PUMPFUN_PROGRAM_ID) {
                    continue;
                }
                for start in 0..=accs.len().saturating_sub(16) {
                    if accs[start] != PUMP_GLOBAL {
                        continue;
                    }
                    // Layout B (V2 / FlashX / Axiom / Padre routers):
                    // [0]=Global, [1]=Mint, [2]=WSOL, [3]=TokenProg, [5]=Curve, [6]=AssocCurve, [10]=CreatorVault
                    if accs[start + 2] == WSOL_MINT
                        && accs[start + 1] != [0u8; 32]
                        && accs[start + 1] != WSOL_MINT
                    {
                        let cand_mint = accs[start + 1];
                        let cand_curve = accs[start + 5];
                        if find_pda(&[b"bonding-curve", &cand_mint], &PUMPFUN_PROGRAM_ID) == cand_curve
                        {
                            if accs[start + 10] == [0u8; 32] {
                                continue;
                            }
                            let is_t22 = accs[start + 3] == crate::executor::TOKEN_2022_PROGRAM_ID;
                            let is_mayhem = accs.contains(&PUMP_FEE_MAYHEM);
                            let mut dex_slice = build_local_pumpfun_buy_accounts(
                                cand_mint,
                                cand_curve,
                                kol.pubkey,
                                is_t22,
                                is_mayhem,
                                &[],
                            );
                            if accs[start + 6] != [0u8; 32] {
                                dex_slice[4] = accs[start + 6];
                            }
                            dex_slice[9] = accs[start + 10];
                            let buy_size_lamports =
                                copy_cfg.size_for_spend(est_spend, kol.buy_size_lamports);
                            let opportunity_key = compute_opportunity_key(
                                &cand_mint,
                                tx.slot,
                                StrategyId::KolCopyTrade,
                            );
                            info!(
                                slot = tx.slot,
                                kol = %kol.label,
                                our_sol = format!("{:.4}", buy_size_lamports as f64 / 1e9),
                                "0-slot Pump.fun copy-trade BUY detected (router V2)"
                            );
                            out.push(TriggerEvent {
                                opportunity_key,
                                strategy_id: StrategyId::KolCopyTrade,
                                trigger_slot: tx.slot,
                                detected_at_us,
                                venue: Venue::PumpFun,
                                mint: cand_mint,
                                quote_mint: WSOL_MINT,
                                pool_pda: cand_curve,
                                dex_accounts: dex_slice,
                                kind: TriggerKind::KolBuy {
                                    kol_id: kol.id.clone(),
                                    kol_wallet: kol.pubkey,
                                    estimated_kol_spend: est_spend,
                                    buy_size_lamports,
                                    copied_tokens_out: 0,
                                },
                            });
                            break 'router_scan;
                        }
                    }

                    // Layout A (Classic Pump.fun router): [0]=Global, [1]=Fee, [2]=Mint, [3]=Curve
                    let cand_mint = accs[start + 2];
                    let cand_curve = accs[start + 3];
                    if cand_mint != [0u8; 32]
                        && cand_mint != WSOL_MINT
                        && find_pda(&[b"bonding-curve", &cand_mint], &PUMPFUN_PROGRAM_ID) == cand_curve
                    {
                        let slice_end = (start + 18).min(accs.len());
                        let mut dex_slice = accs[start..slice_end].to_vec();
                        let is_t22 =
                            dex_slice.get(8) == Some(&crate::executor::TOKEN_2022_PROGRAM_ID);
                        let is_mayhem = dex_slice.get(1) == Some(&PUMP_FEE_MAYHEM);
                        if dex_slice.len() < 18 {
                            dex_slice = build_local_pumpfun_buy_accounts(
                                cand_mint,
                                cand_curve,
                                kol.pubkey,
                                is_t22,
                                is_mayhem,
                                &dex_slice,
                            );
                        }
                        let buy_size_lamports =
                            copy_cfg.size_for_spend(est_spend, kol.buy_size_lamports);
                        let opportunity_key =
                            compute_opportunity_key(&cand_mint, tx.slot, StrategyId::KolCopyTrade);
                        info!(
                            slot = tx.slot,
                            kol = %kol.label,
                            our_sol = format!("{:.4}", buy_size_lamports as f64 / 1e9),
                            "0-slot Pump.fun copy-trade BUY detected (router classic)"
                        );
                        out.push(TriggerEvent {
                            opportunity_key,
                            strategy_id: StrategyId::KolCopyTrade,
                            trigger_slot: tx.slot,
                            detected_at_us,
                            venue: Venue::PumpFun,
                            mint: cand_mint,
                            quote_mint: WSOL_MINT,
                            pool_pda: cand_curve,
                            dex_accounts: dex_slice,
                            kind: TriggerKind::KolBuy {
                                kol_id: kol.id.clone(),
                                kol_wallet: kol.pubkey,
                                estimated_kol_spend: est_spend,
                                buy_size_lamports,
                                copied_tokens_out: 0,
                            },
                        });
                        break 'router_scan;
                    }
                }
            }
        }

        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::types::KolRule;

    #[test]
    fn proportional_copy_buy_clamps_to_e2x1_bounds() {
        let watchlist = WatchlistCache::new();
        let kol_pk = [0xAA; 32];
        watchlist.upsert(KolRule {
            id: "grozoe2".into(),
            label: "Grozoe2".into(),
            pubkey: kol_pk,
            quote_token_account: None,
            is_spl_quote: false,
            margin_lamports: 20_000_000,
            buy_size_lamports: 500_000_000,
            max_curve_reserve_lamports: 85_000_000_000,
            enabled: true,
        });
        let detector = SignalDetector::new(watchlist, CopyTradeConfig::default());

        let mint = [0x11; 32];
        let curve = find_pda(&[b"bonding-curve", &mint], &PUMPFUN_PROGRAM_ID);
        let mut data = Vec::with_capacity(25);
        data.extend_from_slice(&DISC_PUMPFUN_BUY_EXACT_SOL_IN);
        data.extend_from_slice(&612_427_000u64.to_le_bytes()); // ~0.6124 SOL (Grozoe2 example)
        data.extend_from_slice(&1_000_000u64.to_le_bytes());
        data.push(1);

        let mut accs = vec![[0x22; 32]; 18];
        accs[0] = PUMP_GLOBAL;
        accs[1] = PUMP_FEE_STD;
        accs[2] = mint;
        accs[3] = curve;
        accs[8] = crate::executor::TOKEN_2022_PROGRAM_ID;

        let tx = DecodedTx {
            slot: 476_968_052,
            received_at_us: 1,
            signature: [0u8; 64],
            signers: vec![kol_pk],
            instructions: vec![DecodedInstruction {
                program_id: PUMPFUN_PROGRAM_ID,
                accounts: accs,
                data,
            }],
        };

        let events = detector.inspect_tx(&tx);
        assert_eq!(events.len(), 1);
        match &events[0].kind {
            TriggerKind::KolBuy { buy_size_lamports, estimated_kol_spend, .. } => {
                assert_eq!(*estimated_kol_spend, 612_427_000);
                // 70% of 0.612427 SOL ≈ 0.4286989 SOL
                assert_eq!(*buy_size_lamports, 428_698_900);
            }
        }
    }
}
