//! PumpSwap AMM `buy_exact_quote_in` and `sell` zero-allocation stack CPI helpers
//! for Option B 2-hop atomic `SOL -> Quote -> Target` and reverse `Target -> Quote -> SOL` execution.

use core::mem::MaybeUninit;
use pinocchio::{
    account_info::AccountInfo,
    cpi::slice_invoke,
    instruction::{AccountMeta, Instruction},
    program_error::ProgramError,
    ProgramResult,
};

pub const MAX_CPI_ACCOUNTS: usize = 24;

/// PumpSwap `buy_exact_quote_in(spendable_quote_in, min_base_amount_out)`.
pub const DISC_PUMPSWAP_BUY_EXACT_QUOTE_IN: [u8; 8] =
    [0xc6, 0x2e, 0x15, 0x52, 0xb4, 0xd9, 0xe8, 0x70];

/// PumpSwap `sell(base_amount_in, min_quote_amount_out)`.
pub const DISC_PUMPSWAP_SELL: [u8; 8] = [0x33, 0xe6, 0x85, 0xa4, 0x01, 0x7f, 0x83, 0xad];

#[inline(always)]
pub fn encode_2arg(disc: &[u8; 8], a: u64, b: u64) -> [u8; 24] {
    let mut out = [0u8; 24];
    out[0..8].copy_from_slice(disc);
    out[8..16].copy_from_slice(&a.to_le_bytes());
    out[16..24].copy_from_slice(&b.to_le_bytes());
    out
}

#[inline(always)]
fn invoke_2arg(
    pumpswap_program: &AccountInfo,
    cpi_accounts: &[AccountInfo],
    disc: &[u8; 8],
    a: u64,
    b: u64,
) -> ProgramResult {
    let n = cpi_accounts.len();
    if n == 0 || n > MAX_CPI_ACCOUNTS {
        return Err(ProgramError::InvalidInstructionData);
    }

    let data = encode_2arg(disc, a, b);

    let mut metas: [MaybeUninit<AccountMeta>; MAX_CPI_ACCOUNTS] =
        [const { MaybeUninit::uninit() }; MAX_CPI_ACCOUNTS];
    let mut infos: [MaybeUninit<&AccountInfo>; MAX_CPI_ACCOUNTS] =
        [const { MaybeUninit::uninit() }; MAX_CPI_ACCOUNTS];

    let mut i = 0;
    while i < n {
        let acc = &cpi_accounts[i];
        metas[i].write(AccountMeta::from(acc));
        infos[i].write(acc);
        i += 1;
    }

    // SAFETY: First `n` entries of `metas` and `infos` were initialized above.
    let metas_slice =
        unsafe { core::slice::from_raw_parts(metas.as_ptr() as *const AccountMeta, n) };
    let infos_slice =
        unsafe { core::slice::from_raw_parts(infos.as_ptr() as *const &AccountInfo, n) };

    let ix = Instruction {
        program_id: pumpswap_program.key(),
        accounts: metas_slice,
        data: &data,
    };
    slice_invoke(&ix, infos_slice)
}

#[inline(always)]
pub fn invoke_buy_exact_quote_in(
    pumpswap_program: &AccountInfo,
    cpi_accounts: &[AccountInfo],
    spendable_quote_in: u64,
    min_base_amount_out: u64,
) -> ProgramResult {
    invoke_2arg(
        pumpswap_program,
        cpi_accounts,
        &DISC_PUMPSWAP_BUY_EXACT_QUOTE_IN,
        spendable_quote_in,
        min_base_amount_out,
    )
}

#[inline(always)]
pub fn invoke_sell(
    pumpswap_program: &AccountInfo,
    cpi_accounts: &[AccountInfo],
    base_amount_in: u64,
    min_quote_amount_out: u64,
) -> ProgramResult {
    invoke_2arg(
        pumpswap_program,
        cpi_accounts,
        &DISC_PUMPSWAP_SELL,
        base_amount_in,
        min_quote_amount_out,
    )
}
