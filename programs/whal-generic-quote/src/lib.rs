//! Whal Bot — On-Chain Program #3: Generic-Quote LaunchLab Buyer.
//!
//! Designed to be chained in the same transaction immediately AFTER a Meteora DLMM
//! `SwapExactOut2` instruction (which atomically swaps SOL -> exact quote token such as
//! BONK or xStocks).
//!
//! ## Accounts
//! - `[0]` `launchlab_program` (executable — Raydium LaunchLab)
//! - `[1]` `bot_quote_ata`     (writable — bot's SPL or Token-2022 quote token account)
//! - `[2]` `quote_mint`        (read-only — quote token mint, e.g. BONK / xStock)
//! - `[3]` `quote_token_prog`  (executable — SPL Token or Token-2022 program)
//! - `[4 .. total - N]` `launchlab_cpi_accounts` forwarded to LaunchLab `BuyExactIn`
//! - `[total - N .. total]` `N` trailing read-only KOL quote token accounts (`1 <= N <= 8`)
//!
//! ## Instruction Data (`28 + 8 * N` bytes)
//! - `[0]`      `op = 0x01` (`GenericQuoteBuyExactIn`)
//! - `[1]`      `kol_count` (`N`, `1..=8`)
//! - `[2]`      `quote_decimals` (`u8`, for Token-2022 / SPL `TransferChecked`)
//! - `[3]`      `flags` (`bit0`: `1` = cap spend at `max_quote_in`, `0` = spend entire acquired balance)
//! - `[4..12]`  `max_quote_in` (`u64` LE)
//! - `[12..20]` `min_tokens_out` (`u64` LE)
//! - `[20..28]` `share_fee_rate` (`u64` LE)
//! - `[28 .. 28 + 8*N]` `N` × `u64` LE KOL token balance thresholds

#![no_std]
#![allow(unexpected_cfgs)]

#[cfg(test)]
extern crate std;

pub mod generic_quote;
pub mod launchlab;
pub mod pumpswap;

use pinocchio::{
    account_info::AccountInfo,
    no_allocator,
    nostd_panic_handler,
    program_entrypoint,
    program_error::ProgramError,
    pubkey::Pubkey,
    ProgramResult,
};

#[cfg(all(not(feature = "no-entrypoint"), not(test)))]
program_entrypoint!(process_instruction);

#[cfg(all(not(feature = "no-entrypoint"), not(test)))]
no_allocator!();

#[cfg(all(not(feature = "no-entrypoint"), not(test)))]
nostd_panic_handler!();

pub const OP_GENERIC_QUOTE_BUY: u8 = 0x01;
/// Option B Leg 2 Buy: reads live `bot_quote_ata` balance post-Leg-1 and CPIs PumpSwap `buy_exact_quote_in`.
pub const OP_PUMPSWAP_DYNAMIC_BUY: u8 = 0x02;
/// Option B Leg 2 Sell: reads live `bot_quote_ata` balance post-Target-sell and CPIs PumpSwap `sell` (Quote -> WSOL).
pub const OP_PUMPSWAP_DYNAMIC_SELL_LEG2: u8 = 0x03;
/// PumpSwap AMM (`pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA`)
pub const PUMPSWAP_PROGRAM_ID: [u8; 32] = [
    0x0c, 0x14, 0xde, 0xfc, 0x82, 0x5e, 0xc6, 0x76,
    0x94, 0x25, 0x08, 0x18, 0xbb, 0x65, 0x40, 0x65,
    0xf4, 0x29, 0x8d, 0x31, 0x56, 0xd5, 0x71, 0xb4,
    0xd4, 0xf8, 0x09, 0x0c, 0x18, 0xe9, 0xa8, 0x63,
];
pub const HEADER_LEN: usize = 28;
pub const PUMPSWAP_OP_LEN: usize = 17;
pub const FLAG_CAP_QUOTE_IN: u8 = 1 << 0;

/// Resolves the quote amount to spend from the live post-Meteora balance.
#[inline(always)]
pub fn resolve_quote_amount(
    live_quote_balance: u64,
    max_quote_in: u64,
    cap_enabled: bool,
) -> Result<u64, ProgramError> {
    if live_quote_balance == 0 {
        return Err(ProgramError::Custom(generic_quote::ERR_ZERO_QUOTE_BALANCE));
    }
    let amount = if cap_enabled && max_quote_in > 0 {
        live_quote_balance.min(max_quote_in)
    } else {
        live_quote_balance
    };
    if amount == 0 {
        return Err(ProgramError::Custom(generic_quote::ERR_ZERO_QUOTE_BALANCE));
    }
    Ok(amount)
}

#[inline(always)]
pub fn process_instruction(
    _program_id: &Pubkey,
    accounts: &[AccountInfo],
    instruction_data: &[u8],
) -> ProgramResult {
    if instruction_data.is_empty() {
        return Err(ProgramError::InvalidInstructionData);
    }

    // Option B: Dynamic 2-Hop PumpSwap Leg 2 (0x02 = Quote->Target buy, 0x03 = Quote->WSOL sell)
    // Accounts: [pumpswap_program(0), bot_quote_ata(1), ...pumpswap_cpi_accounts(2..)]
    // Data (17B): [op (1B) | min_out (u64 LE) | max_quote_in (u64 LE, 0 = spend/sell 100%)]
    if instruction_data[0] == OP_PUMPSWAP_DYNAMIC_BUY
        || instruction_data[0] == OP_PUMPSWAP_DYNAMIC_SELL_LEG2
    {
        if instruction_data.len() != PUMPSWAP_OP_LEN {
            return Err(ProgramError::InvalidInstructionData);
        }
        if accounts.len() < 3 {
            return Err(ProgramError::NotEnoughAccountKeys);
        }
        let pumpswap_program = &accounts[0];
        if pumpswap_program.key() != &PUMPSWAP_PROGRAM_ID {
            return Err(ProgramError::IncorrectProgramId);
        }
        let bot_quote_ata = &accounts[1];
        if !generic_quote::is_supported_token_program(unsafe { bot_quote_ata.owner() }) {
            return Err(ProgramError::Custom(generic_quote::ERR_INVALID_TOKEN_PROGRAM));
        }
        let cpi_accounts = &accounts[2..];

        let live_quote_balance = generic_quote::read_token_amount(bot_quote_ata)?;
        let min_out = generic_quote::read_u64_le(instruction_data, 1)?;
        let max_quote_in = generic_quote::read_u64_le(instruction_data, 9)?;
        let amount_in = resolve_quote_amount(live_quote_balance, max_quote_in, max_quote_in > 0)?;

        return if instruction_data[0] == OP_PUMPSWAP_DYNAMIC_BUY {
            pumpswap::invoke_buy_exact_quote_in(pumpswap_program, cpi_accounts, amount_in, min_out)
        } else {
            pumpswap::invoke_sell(pumpswap_program, cpi_accounts, amount_in, min_out)
        };
    }

    if instruction_data.len() < HEADER_LEN || instruction_data[0] != OP_GENERIC_QUOTE_BUY {
        return Err(ProgramError::InvalidInstructionData);
    }

    let kol_count = instruction_data[1] as usize;
    if kol_count == 0 || kol_count > generic_quote::MAX_KOLS {
        return Err(ProgramError::Custom(generic_quote::ERR_INVALID_KOL_COUNT));
    }
    if instruction_data.len() != HEADER_LEN + kol_count * 8 {
        return Err(ProgramError::InvalidInstructionData);
    }
    // Need at least [launchlab_program, bot_quote_ata, quote_mint, quote_token_prog, ...kols].
    if accounts.len() < 4 + kol_count {
        return Err(ProgramError::NotEnoughAccountKeys);
    }

    let kol_start = accounts.len() - kol_count;

    // 1. Multi-account KOL token-balance threshold guard (fails fast with Custom(1)).
    generic_quote::verify_kol_token_thresholds(
        &accounts[kol_start..],
        &instruction_data[HEADER_LEN..],
    )?;

    // 2. Verify quote token program is SPL Token or Token-2022.
    let quote_token_prog = &accounts[3];
    if !generic_quote::is_supported_token_program(quote_token_prog.key()) {
        return Err(ProgramError::Custom(generic_quote::ERR_INVALID_TOKEN_PROGRAM));
    }

    // 3. Read newly acquired quote token balance (immediately after Meteora DLMM SwapExactOut2).
    let bot_quote_ata = &accounts[1];
    let live_quote_balance = generic_quote::read_token_amount(bot_quote_ata)?;

    let flags = instruction_data[3];
    let max_quote_in = generic_quote::read_u64_le(instruction_data, 4)?;
    let min_tokens_out = generic_quote::read_u64_le(instruction_data, 12)?;
    let share_fee_rate = generic_quote::read_u64_le(instruction_data, 20)?;

    let amount_in = resolve_quote_amount(
        live_quote_balance,
        max_quote_in,
        (flags & FLAG_CAP_QUOTE_IN) != 0,
    )?;

    // 4. Execute Raydium LaunchLab BuyExactIn CPI using the acquired quote tokens.
    let launchlab_program = &accounts[0];
    let cpi_accounts = &accounts[4..kol_start];
    launchlab::invoke_buy_exact_in(
        launchlab_program,
        cpi_accounts,
        amount_in,
        min_tokens_out,
        share_fee_rate,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_post_meteora_quote_amount() {
        assert_eq!(
            resolve_quote_amount(0, 1_000, true).unwrap_err(),
            ProgramError::Custom(generic_quote::ERR_ZERO_QUOTE_BALANCE)
        );
        assert_eq!(resolve_quote_amount(500_000, 1_000_000, true).unwrap(), 500_000);
        assert_eq!(resolve_quote_amount(2_000_000, 1_000_000, true).unwrap(), 1_000_000);
        assert_eq!(resolve_quote_amount(2_000_000, 1_000_000, false).unwrap(), 2_000_000);
    }

    #[test]
    fn supports_spl_and_token_2022_and_encodes_transfer_checked() {
        assert!(generic_quote::is_supported_token_program(&generic_quote::SPL_TOKEN_PROGRAM_ID));
        assert!(generic_quote::is_supported_token_program(&generic_quote::TOKEN_2022_PROGRAM_ID));
        assert!(!generic_quote::is_supported_token_program(&[0u8; 32]));

        let tc = generic_quote::encode_transfer_checked(1_234_567, 5);
        assert_eq!(tc[0], generic_quote::TOKEN_IX_TRANSFER_CHECKED);
        assert_eq!(u64::from_le_bytes(tc[1..9].try_into().unwrap()), 1_234_567);
        assert_eq!(tc[9], 5);

        let buy = launchlab::encode_buy_exact_in(5_000_000, 10_000, 0);
        assert_eq!(&buy[0..8], &launchlab::DISC_LAUNCHLAB_BUY_EXACT_IN);
        assert_eq!(u64::from_le_bytes(buy[8..16].try_into().unwrap()), 5_000_000);

        let ps_buy = pumpswap::encode_2arg(&pumpswap::DISC_PUMPSWAP_BUY_EXACT_QUOTE_IN, 999_000, 123);
        assert_eq!(&ps_buy[0..8], &pumpswap::DISC_PUMPSWAP_BUY_EXACT_QUOTE_IN);
        assert_eq!(u64::from_le_bytes(ps_buy[8..16].try_into().unwrap()), 999_000);
        assert_eq!(u64::from_le_bytes(ps_buy[16..24].try_into().unwrap()), 123);

        let ps_sell = pumpswap::encode_2arg(&pumpswap::DISC_PUMPSWAP_SELL, 888_000, 1);
        assert_eq!(&ps_sell[0..8], &pumpswap::DISC_PUMPSWAP_SELL);
        assert_eq!(u64::from_le_bytes(ps_sell[8..16].try_into().unwrap()), 888_000);
    }
}
