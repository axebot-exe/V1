//! Native Pump.fun Bonding-Curve Sell Instruction Builder (`E2x1` exact layout).
//!
//! Emits:
//! - `Pump.fun::sell` (`33e685a4017f83ad`, exact token balance, `min_sol_output = 0`)
//! - `Token-2022 / SPL::closeAccount` (on 100% exit, reclaims `0.0021576 SOL` rent)

use crate::executor::{AccountMetaSpec, InstructionSpec, SPL_TOKEN_PROGRAM_ID, TOKEN_2022_PROGRAM_ID};
use crate::ingest::detector::{DISC_PUMPFUN_SELL, PUMPFUN_PROGRAM_ID};
use crate::ingest::PubkeyBytes;

pub const TOKEN_IX_CLOSE_ACCOUNT: u8 = 9;

#[derive(Debug, Clone)]
pub struct SellTxParams {
    pub hot_wallet: PubkeyBytes,
    pub bot_token_account: PubkeyBytes,
    pub is_token_2022: bool,
    pub pre_balance: u64,
    pub sell_pct: u64,
    pub min_sol_output: u64,
    pub current_slot: u64,
    pub close_on_full_exit: bool,
    /// True on emergency 1-slot flips (`sell_slot <= opened_slot + 2`): omits `advanceNonce`
    /// and blasts recent-blockhash tipped copies simultaneously (`E2x1` Section 5).
    pub emergency_non_nonce_blast: bool,
    pub cpi_accounts: Vec<AccountMetaSpec>,
}

/// Builds pure native Pump.fun `sell` + `closeAccount` instructions (zero custom programs, zero Lighthouse).
pub fn build_native_sell_instructions(p: &SellTxParams) -> Vec<InstructionSpec> {
    let mut ixs = Vec::with_capacity(2);
    let token_program = if p.is_token_2022 {
        TOKEN_2022_PROGRAM_ID
    } else {
        SPL_TOKEN_PROGRAM_ID
    };

    let sell_amount = if p.pre_balance > 0 {
        if p.sell_pct >= 100 {
            p.pre_balance
        } else {
            ((p.pre_balance as u128 * p.sell_pct as u128) / 100).max(1) as u64
        }
    } else {
        1
    };

    let mut sell_data = Vec::with_capacity(24);
    sell_data.extend_from_slice(&DISC_PUMPFUN_SELL);
    sell_data.extend_from_slice(&sell_amount.to_le_bytes());
    sell_data.extend_from_slice(&p.min_sol_output.to_le_bytes());

    // Pump.fun sell account layout swaps creator_vault(8) & token_program(9) relative to buy,
    // and strips buy-only global/user volume accumulators [12..14] so fee_config & fee_program sit at [12..14].
    let mut sell_accs = p.cpi_accounts.clone();
    if sell_accs.len() >= 10 {
        sell_accs.swap(8, 9);
        if sell_accs.len() >= 16 {
            sell_accs.drain(12..14);
        }
    }

    ixs.push(InstructionSpec {
        label: "pumpfun_sell",
        program_id: PUMPFUN_PROGRAM_ID,
        accounts: sell_accs,
        data: sell_data,
    });

    if p.sell_pct >= 100 && p.close_on_full_exit {
        ixs.push(InstructionSpec {
            label: "token_close_account",
            program_id: token_program,
            accounts: vec![
                AccountMetaSpec { pubkey: p.bot_token_account, is_signer: false, is_writable: true },
                AccountMetaSpec { pubkey: p.hot_wallet, is_signer: false, is_writable: true },
                AccountMetaSpec { pubkey: p.hot_wallet, is_signer: true, is_writable: false },
            ],
            data: vec![TOKEN_IX_CLOSE_ACCOUNT],
        });
    }

    ixs
}
