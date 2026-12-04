//! Core domain types for ShredStream/Geyser ingestion and the Opportunity Bus.
//!
//! Pure 0-slot / 1-slot Pump.fun bonding-curve copy-trading architecture (`E2x1` spec).

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Raw 32-byte Solana public key (zero-allocation Copy key for DashMap lookups).
pub type PubkeyBytes = [u8; 32];

/// Native SOL / WSOL mint (`So11111111111111111111111111111111111111112`).
pub const WSOL_MINT: PubkeyBytes = [
    0x06, 0x9b, 0x88, 0x57, 0xfe, 0xab, 0x81, 0x84,
    0xfb, 0x68, 0x7f, 0x63, 0x46, 0x18, 0xc0, 0x35,
    0xda, 0xc4, 0x39, 0xdc, 0x1a, 0xeb, 0x3b, 0x55,
    0x98, 0xa0, 0xf0, 0x00, 0x00, 0x00, 0x00, 0x01,
];

/// Supported DEX venue (Pump.fun bonding-curve exclusive on execution path;
/// extra variants kept only for wire/UI telemetry compatibility).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Venue {
    #[serde(rename = "Pump.fun")]
    PumpFun,
    #[serde(rename = "PumpSwap")]
    PumpSwap,
    #[serde(rename = "Raydium LaunchLab")]
    RaydiumLaunchLab,
    #[serde(rename = "Raydium CPMM")]
    RaydiumCpmm,
}

/// Strategy identifier mixed into `opportunity_key = sha256(mint || trigger_slot || strategy_id)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum StrategyId {
    KolCopyTrade = 1,
}

/// Deterministic 32-byte opportunity key: `sha256(mint || trigger_slot_le || strategy_id_u8)`.
#[inline]
pub fn compute_opportunity_key(
    mint: &PubkeyBytes,
    trigger_slot: u64,
    strategy_id: StrategyId,
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(mint);
    hasher.update(trigger_slot.to_le_bytes());
    hasher.update([strategy_id as u8]);
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// Active watchlist trader rule synced from the control plane `/api/kols`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KolRule {
    pub id: String,
    pub label: String,
    pub pubkey: PubkeyBytes,
    /// Optional SPL/Token-2022 quote token account tracked in `BalanceCache` when quote != SOL.
    pub quote_token_account: Option<PubkeyBytes>,
    pub is_spl_quote: bool,
    pub margin_lamports: u64,
    /// Fallback buy size if copied tx spend cannot be decoded.
    pub buy_size_lamports: u64,
    pub max_curve_reserve_lamports: u64,
    pub enabled: bool,
}

/// Proportional copy-trading sizing & slippage configuration (`E2x1` spec).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CopyTradeConfig {
    /// Fraction of the copied wallet's SOL spend to mirror (default `0.70`, matching ~70%–77% observed).
    pub copy_ratio: f64,
    /// Floor buy size in lamports (default `0.20 SOL`).
    pub min_buy_lamports: u64,
    /// Ceiling buy size in lamports (default `1.01 SOL`).
    pub max_buy_lamports: u64,
    /// Fallback buy size when copied wallet spend cannot be extracted from opaque router data.
    pub default_buy_lamports: u64,
    /// Pump.fun `buy_exact_sol_in` slippage buffer in bps (default `2500` = 25%, within 20.4%–38.3% observed).
    pub slippage_bps: u64,
}

impl Default for CopyTradeConfig {
    fn default() -> Self {
        Self {
            copy_ratio: 0.70,
            min_buy_lamports: 200_000_000,     // 0.20 SOL
            max_buy_lamports: 1_130_000_000,   // 1.13 SOL (verified across 3,500-tx E2x1 report)
            default_buy_lamports: 500_000_000, // 0.50 SOL
            slippage_bps: 2500,                // 25% slippage buffer
        }
    }
}

impl CopyTradeConfig {
    /// Computes proportional copy-trade SOL spend clamped to `[min_buy_lamports, max_buy_lamports]`.
    #[inline]
    pub fn size_for_spend(&self, copied_spend_lamports: u64, fallback_lamports: u64) -> u64 {
        let raw = if copied_spend_lamports > 0 {
            ((copied_spend_lamports as f64) * self.copy_ratio.clamp(0.05, 5.0)).round() as u64
        } else if fallback_lamports > 0 {
            fallback_lamports
        } else {
            self.default_buy_lamports
        };
        let lo = self.min_buy_lamports.max(10_000_000);
        let hi = self.max_buy_lamports.max(lo);
        raw.clamp(lo, hi)
    }
}

/// Lightweight decoded instruction view extracted from a ShredStream transaction.
#[derive(Debug, Clone)]
pub struct DecodedInstruction {
    pub program_id: PubkeyBytes,
    pub accounts: Vec<PubkeyBytes>,
    pub data: Vec<u8>,
}

/// Lightweight decoded transaction reconstructed from raw Jito shreds.
#[derive(Debug, Clone)]
pub struct DecodedTx {
    pub slot: u64,
    pub received_at_us: u64,
    pub signature: [u8; 64],
    pub signers: Vec<PubkeyBytes>,
    pub instructions: Vec<DecodedInstruction>,
}

/// Watchlist copy-trade buy signal details.
#[derive(Debug, Clone)]
pub enum TriggerKind {
    KolBuy {
        kol_id: String,
        kol_wallet: PubkeyBytes,
        estimated_kol_spend: u64,
        /// Proportional/clamped SOL spend for our `buy_exact_sol_in`.
        buy_size_lamports: u64,
        /// Optional observed token output from the copied tx (used to compute slippage-buffered `min_tokens_out`).
        copied_tokens_out: u64,
    },
}

/// Strongly-typed opportunity published over the bounded `tokio::sync::broadcast` bus.
#[derive(Debug, Clone)]
pub struct TriggerEvent {
    pub opportunity_key: [u8; 32],
    pub strategy_id: StrategyId,
    pub trigger_slot: u64,
    pub detected_at_us: u64,
    pub venue: Venue,
    pub mint: PubkeyBytes,
    pub quote_mint: PubkeyBytes,
    pub pool_pda: PubkeyBytes,
    /// Full Pump.fun instruction account metas captured directly from the copied trader's tx.
    pub dex_accounts: Vec<PubkeyBytes>,
    pub kind: TriggerKind,
}

/// Helper to encode a 32-byte pubkey as base58 for telemetry and logging.
#[inline]
pub fn pubkey_to_bs58(pk: &PubkeyBytes) -> String {
    bs58::encode(pk).into_string()
}

/// Helper to decode a base58 pubkey string into 32 bytes.
pub fn pubkey_from_bs58(s: &str) -> Result<PubkeyBytes, bs58::decode::Error> {
    let mut out = [0u8; 32];
    let n = bs58::decode(s).onto(&mut out)?;
    if n != 32 {
        return Err(bs58::decode::Error::BufferTooSmall);
    }
    Ok(out)
}
