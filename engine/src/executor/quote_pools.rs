//! Lock-free in-RAM PumpSwap `SOL <-> Quote` pool cache for Option B 2-hop atomic execution.
//!
//! Passively captures verified 17..23-account PumpSwap `base_mint / WSOL` pools directly from
//! LocalShred with ZERO RPC calls on the hot path, enabling instant 2-hop `SOL -> Quote -> Target`
//! buys and reverse `Target -> Quote -> SOL` sells for BONK, USDC, pumpCm, SPCXxc, NVDAVu, etc.

use std::sync::OnceLock;
use dashmap::DashMap;

use crate::ingest::PubkeyBytes;

#[derive(Debug, Clone)]
pub struct CachedQuotePool {
    pub quote_mint: PubkeyBytes,
    pub quote_token_program: PubkeyBytes,
    /// Full PumpSwap CPI account layout (`[pool(0), user(1), global_config(2), base_mint(3)=quote_mint, quote_mint(4)=WSOL, ...]`)
    pub dex_accounts: Vec<PubkeyBytes>,
}

static QUOTE_POOL_CACHE: OnceLock<DashMap<PubkeyBytes, CachedQuotePool>> = OnceLock::new();

#[inline]
fn cache() -> &'static DashMap<PubkeyBytes, CachedQuotePool> {
    QUOTE_POOL_CACHE.get_or_init(DashMap::new)
}

/// Passively caches a verified PumpSwap `quote_mint / WSOL` pool observed in LocalShred.
pub fn record_sol_quote_pool(quote_mint: PubkeyBytes, dex_accounts: &[PubkeyBytes]) {
    if dex_accounts.len() < 17 || quote_mint == [0u8; 32] {
        return;
    }
    let c = cache();
    if c.len() > 2_000 {
        let evict: Vec<PubkeyBytes> = c.iter().take(200).map(|e| *e.key()).collect();
        for k in evict {
            c.remove(&k);
        }
    }
    let quote_token_program = dex_accounts
        .get(11)
        .copied()
        .filter(|k| *k != [0u8; 32])
        .unwrap_or(super::builder::SPL_TOKEN_PROGRAM_ID);
    c.insert(
        quote_mint,
        CachedQuotePool {
            quote_mint,
            quote_token_program,
            dex_accounts: dex_accounts.to_vec(),
        },
    );
}

#[inline]
pub fn get_sol_quote_pool(quote_mint: &PubkeyBytes) -> Option<CachedQuotePool> {
    cache().get(quote_mint).map(|e| e.value().clone())
}
