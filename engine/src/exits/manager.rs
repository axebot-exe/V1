//! Lean Position Tracker for Pure Event-Driven Mirror Exits (`E2x1` spec).
//!
//! No TP/SL/TWAP/ladder/time-stop polling rules: positions are opened when a watchlist
//! wallet buys on Pump.fun and exited 100% + `closeAccount` immediately when any watchlist
//! wallet sells that mint (or via manual sell).

use std::sync::Arc;
use dashmap::DashMap;

use crate::ingest::{PubkeyBytes, Venue};

#[derive(Debug, Clone)]
pub struct ManagedPosition {
    pub mint: PubkeyBytes,
    pub pool_or_curve: PubkeyBytes,
    pub bot_token_account: PubkeyBytes,
    pub venue: Venue,
    pub is_token_2022: bool,
    pub opened_at_secs: u64,
    pub opened_slot: u64,
    pub entry_sol: f64,
    pub token_balance: u64,
    pub initial_tokens: f64,
    pub dex_accounts: Vec<PubkeyBytes>,
    pub kol_wallet: Option<PubkeyBytes>,
    pub kol_id: Option<String>,
}

pub struct ExitEngine {
    positions: Arc<DashMap<PubkeyBytes, ManagedPosition>>,
}

impl Default for ExitEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl ExitEngine {
    pub fn new() -> Self {
        Self {
            positions: Arc::new(DashMap::new()),
        }
    }

    pub fn register_position(&self, pos: ManagedPosition) {
        self.positions.insert(pos.mint, pos);
    }

    pub fn get_position(&self, mint: &PubkeyBytes) -> Option<ManagedPosition> {
        self.positions.get(mint).map(|p| p.clone())
    }

    pub fn list_positions(&self) -> Vec<ManagedPosition> {
        self.positions.iter().map(|e| e.value().clone()).collect()
    }

    #[inline]
    pub fn has_open_positions(&self) -> bool {
        !self.positions.is_empty()
    }

    #[inline]
    pub fn set_token_balance(&self, mint: &PubkeyBytes, raw_balance: u64) {
        if let Some(mut pos) = self.positions.get_mut(mint) {
            pos.token_balance = raw_balance;
            if pos.initial_tokens <= 0.0 && raw_balance > 0 {
                pos.initial_tokens = raw_balance as f64 / 1e6;
            }
        }
    }

    /// Updates an open position's raw token balance directly by its ephemeral token account pubkey
    /// (called on Yellowstone Geyser `PROCESSED` token-account pushes for <10ms 1-slot flip readiness).
    #[inline]
    pub fn set_token_balance_by_ata(&self, ata: &PubkeyBytes, raw_balance: u64) {
        if self.positions.is_empty() {
            return;
        }
        for mut entry in self.positions.iter_mut() {
            if &entry.bot_token_account == ata {
                entry.token_balance = raw_balance;
                if entry.initial_tokens <= 0.0 && raw_balance > 0 {
                    entry.initial_tokens = raw_balance as f64 / 1e6;
                }
                break;
            }
        }
    }

    /// Refreshes a Pump.fun position's `creator_vault` (`dex_accounts[9]`) from the live on-chain
    /// bonding curve (`buf[49..81]`) so mid-trade creator/fee-sharing changes never cause Custom(2006) on sells.
    pub fn sync_creator_vault(&self, mint: &PubkeyBytes, live_vault: PubkeyBytes) {
        if live_vault == [0u8; 32] {
            return;
        }
        if let Some(mut entry) = self.positions.get_mut(mint) {
            if entry.dex_accounts.len() > 9 && entry.dex_accounts[9] != live_vault {
                entry.dex_accounts[9] = live_vault;
            }
        }
    }

    pub fn remove_position(&self, mint: &PubkeyBytes) {
        self.positions.remove(mint);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exits::builder::{build_native_sell_instructions, SellTxParams};

    #[test]
    fn native_sell_emits_pumpfun_sell_and_close_account() {
        let ixs = build_native_sell_instructions(&SellTxParams {
            hot_wallet: [0x01; 32],
            bot_token_account: [0x02; 32],
            is_token_2022: true,
            pre_balance: 1_000_000,
            sell_pct: 100,
            min_sol_output: 0,
            current_slot: 476_968_052,
            close_on_full_exit: true,
            cpi_accounts: vec![],
        });
        let labels: Vec<&str> = ixs.iter().map(|i| i.label).collect();
        assert_eq!(labels, vec!["pumpfun_sell", "token_close_account"]);
        assert_eq!(ixs[0].data.len(), 24);
        assert_eq!(u64::from_le_bytes(ixs[0].data[8..16].try_into().unwrap()), 1_000_000);
        assert_eq!(u64::from_le_bytes(ixs[0].data[16..24].try_into().unwrap()), 0);
        assert_eq!(ixs[1].program_id, crate::executor::TOKEN_2022_PROGRAM_ID);
    }
}
