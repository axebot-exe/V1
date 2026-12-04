//! Lean Position Tracker for Pure Event-Driven Mirror Exits & Multi-Position Pyramiding (`E2x1` spec).
//!
//! Keyed by `bot_token_account` (ephemeral Token-2022 account pubkey) so the bot can hold
//! multiple independent stacked/pyramided positions on the same mint simultaneously and close
//! each one independently when the tracked wallet that opened it sells.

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
    /// Keyed by `bot_token_account` (unique per ephemeral position, enabling pyramiding on the same mint).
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
        self.positions.insert(pos.bot_token_account, pos);
    }

    #[inline]
    pub fn get_by_ata(&self, ata: &PubkeyBytes) -> Option<ManagedPosition> {
        self.positions.get(ata).map(|p| p.clone())
    }

    /// Returns all open pyramided positions for `mint`.
    pub fn get_positions_by_mint(&self, mint: &PubkeyBytes) -> Vec<ManagedPosition> {
        self.positions
            .iter()
            .filter(|e| &e.value().mint == mint)
            .map(|e| e.value().clone())
            .collect()
    }

    /// Returns all open positions on `mint` opened by `wallet` (or any position on `mint` if `kol_wallet` is None).
    pub fn get_positions_for_wallet_and_mint(
        &self,
        wallet: &PubkeyBytes,
        mint: &PubkeyBytes,
    ) -> Vec<ManagedPosition> {
        self.positions
            .iter()
            .filter(|e| {
                let p = e.value();
                &p.mint == mint && (p.kol_wallet.as_ref() == Some(wallet) || p.kol_wallet.is_none())
            })
            .map(|e| e.value().clone())
            .collect()
    }

    pub fn list_positions(&self) -> Vec<ManagedPosition> {
        self.positions.iter().map(|e| e.value().clone()).collect()
    }

    #[inline]
    pub fn has_open_positions(&self) -> bool {
        !self.positions.is_empty()
    }

    /// O(1) balance update by ephemeral token account (called by Yellowstone Geyser `PROCESSED` push & RPC sync).
    #[inline]
    pub fn set_token_balance_by_ata(&self, ata: &PubkeyBytes, raw_balance: u64) {
        if let Some(mut pos) = self.positions.get_mut(ata) {
            pos.token_balance = raw_balance;
            if pos.initial_tokens <= 0.0 && raw_balance > 0 {
                pos.initial_tokens = raw_balance as f64 / 1e6;
            }
        }
    }

    /// Refreshes `creator_vault` (`dex_accounts[9]`) across all open positions for `mint`
    /// from the live on-chain bonding curve (`buf[49..81]`) to prevent `Custom: 2006` on sells.
    pub fn sync_creator_vault(&self, mint: &PubkeyBytes, live_vault: PubkeyBytes) {
        if live_vault == [0u8; 32] {
            return;
        }
        for mut entry in self.positions.iter_mut() {
            if &entry.mint == mint && entry.dex_accounts.len() > 9 && entry.dex_accounts[9] != live_vault {
                entry.dex_accounts[9] = live_vault;
            }
        }
    }

    pub fn remove_by_ata(&self, ata: &PubkeyBytes) {
        self.positions.remove(ata);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exits::builder::{build_native_sell_instructions, SellTxParams};

    #[test]
    fn pyramiding_isolates_multiple_positions_on_same_mint() {
        let exits = ExitEngine::new();
        let mint = [0xAA; 32];
        let ata1 = [0x01; 32];
        let ata2 = [0x02; 32];
        let w1 = [0x11; 32];
        let w2 = [0x22; 32];

        exits.register_position(ManagedPosition {
            mint,
            pool_or_curve: [0xBB; 32],
            bot_token_account: ata1,
            venue: Venue::PumpFun,
            is_token_2022: true,
            opened_at_secs: 100,
            opened_slot: 500,
            entry_sol: 0.5,
            token_balance: 1_000,
            initial_tokens: 0.001,
            dex_accounts: vec![],
            kol_wallet: Some(w1),
            kol_id: Some("grozoe2".into()),
        });
        exits.register_position(ManagedPosition {
            mint,
            pool_or_curve: [0xBB; 32],
            bot_token_account: ata2,
            venue: Venue::PumpFun,
            is_token_2022: true,
            opened_at_secs: 105,
            opened_slot: 510,
            entry_sol: 0.9,
            token_balance: 2_000,
            initial_tokens: 0.002,
            dex_accounts: vec![],
            kol_wallet: Some(w2),
            kol_id: Some("3qvuM3".into()),
        });

        assert_eq!(exits.get_positions_by_mint(&mint).len(), 2);
        let w1_pos = exits.get_positions_for_wallet_and_mint(&w1, &mint);
        assert_eq!(w1_pos.len(), 1);
        assert_eq!(w1_pos[0].bot_token_account, ata1);

        exits.remove_by_ata(&ata1);
        assert_eq!(exits.get_positions_by_mint(&mint).len(), 1);
        assert!(exits.get_by_ata(&ata2).is_some());
    }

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
            emergency_non_nonce_blast: false,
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
