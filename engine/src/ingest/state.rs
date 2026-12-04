//! Lock-free balance cache (`DashMap<PubkeyBytes, u64>`), live Pump.fun `CurveCache`,
//! and KOL watchlist registry.

use std::sync::Arc;
use dashmap::DashMap;
use serde::Deserialize;
use tracing::{info, warn};

use super::types::{pubkey_from_bs58, KolRule, PubkeyBytes};

/// Lock-free account balance cache updated continuously by Yellowstone Geyser gRPC.
/// Stores native lamports for system wallets and SPL/Token-2022 `amount` (offset 64) for token accounts.
#[derive(Clone, Default)]
pub struct BalanceCache {
    balances: Arc<DashMap<PubkeyBytes, u64>>,
}

impl BalanceCache {
    pub fn new() -> Self {
        Self {
            balances: Arc::new(DashMap::new()),
        }
    }

    #[inline]
    pub fn set(&self, account: PubkeyBytes, balance: u64) {
        self.balances.insert(account, balance);
    }

    #[inline]
    pub fn get(&self, account: &PubkeyBytes) -> Option<u64> {
        self.balances.get(account).map(|v| *v)
    }

    /// Updates a token account balance directly from raw SPL / Token-2022 account bytes (`data[64..72]`).
    #[inline]
    pub fn update_from_spl_data(&self, account: PubkeyBytes, data: &[u8]) -> Option<u64> {
        if data.len() < 72 {
            return None;
        }
        let amount = u64::from_le_bytes(data[64..72].try_into().ok()?);
        self.set(account, amount);
        Some(amount)
    }

    pub fn len(&self) -> usize {
        self.balances.len()
    }

    pub fn is_empty(&self) -> bool {
        self.balances.is_empty()
    }
}

/// Live Pump.fun bonding-curve reserve snapshot updated by Yellowstone Geyser at `PROCESSED` commitment.
#[derive(Debug, Clone, Copy)]
pub struct BondingCurveReserves {
    pub virtual_token_reserves: u64,
    pub virtual_sol_reserves: u64,
    pub complete: bool,
    pub slot: u64,
}

/// Lock-free Pump.fun bonding-curve reserve cache (`DashMap<pool_pda, BondingCurveReserves>`)
/// used to compute real 20%–38% slippage-buffered `min_tokens_out` even on opaque router-wrapped buys.
#[derive(Clone, Default)]
pub struct CurveCache {
    curves: Arc<DashMap<PubkeyBytes, BondingCurveReserves>>,
}

impl CurveCache {
    pub fn new() -> Self {
        Self {
            curves: Arc::new(DashMap::new()),
        }
    }

    pub fn set(&self, pool_pda: PubkeyBytes, reserves: BondingCurveReserves) {
        if self.curves.len() > 25_000 {
            let evict: Vec<PubkeyBytes> = self.curves.iter().take(2_500).map(|e| *e.key()).collect();
            for k in evict {
                self.curves.remove(&k);
            }
        }
        self.curves.insert(pool_pda, reserves);
    }

    #[inline]
    pub fn get(&self, pool_pda: &PubkeyBytes) -> Option<BondingCurveReserves> {
        self.curves.get(pool_pda).map(|v| *v)
    }

    /// Parses raw Pump.fun BondingCurve account bytes (`disc = 17b7f83760d8ac60`) and caches reserves.
    #[inline]
    pub fn update_from_pumpfun_data(&self, pool_pda: PubkeyBytes, data: &[u8], slot: u64) -> bool {
        const CURVE_DISC: [u8; 8] = [0x17, 0xb7, 0xf8, 0x37, 0x60, 0xd8, 0xac, 0x60];
        if data.len() < 49 || data[0..8] != CURVE_DISC {
            return false;
        }
        let v_tok = u64::from_le_bytes(data[8..16].try_into().unwrap_or([0; 8]));
        let v_sol = u64::from_le_bytes(data[16..24].try_into().unwrap_or([0; 8]));
        let complete = data[48] == 1;
        if v_tok == 0 || v_sol == 0 {
            return false;
        }
        self.set(
            pool_pda,
            BondingCurveReserves {
                virtual_token_reserves: v_tok,
                virtual_sol_reserves: v_sol,
                complete,
                slot,
            },
        );
        true
    }

    /// Quotes `min_tokens_out` for `buy_exact_sol_in(sol_in_lamports)` using Pump.fun's exact
    /// constant-product `x * y = k` curve (1% fee) with `slippage_bps` buffer (e.g. 2500 = 25%).
    #[inline]
    pub fn quote_buy_exact_sol_in(
        &self,
        pool_pda: &PubkeyBytes,
        sol_in_lamports: u64,
        slippage_bps: u64,
    ) -> Option<u64> {
        let c = self.get(pool_pda)?;
        if c.complete || c.virtual_token_reserves == 0 || c.virtual_sol_reserves == 0 || sol_in_lamports == 0 {
            return None;
        }
        let net_sol = (sol_in_lamports as u128 * 99) / 100;
        let v_sol = c.virtual_sol_reserves as u128;
        let v_tok = c.virtual_token_reserves as u128;
        let expected_tokens = (v_tok.saturating_mul(net_sol)) / (v_sol.saturating_add(net_sol)).max(1);
        let slip = slippage_bps.clamp(500, 5000) as u128;
        let min_out = (expected_tokens.saturating_mul(10_000 - slip)) / 10_000;
        Some((min_out as u64).max(1))
    }
}

/// Lock-free active KOL watchlist keyed by KOL signer wallet pubkey for O(1) shred-time lookup.
#[derive(Clone, Default)]
pub struct WatchlistCache {
    by_wallet: Arc<DashMap<PubkeyBytes, KolRule>>,
}

impl WatchlistCache {
    pub fn new() -> Self {
        Self {
            by_wallet: Arc::new(DashMap::new()),
        }
    }

    pub fn upsert(&self, rule: KolRule) {
        self.by_wallet.insert(rule.pubkey, rule);
    }

    pub fn remove_by_wallet(&self, wallet: &PubkeyBytes) {
        self.by_wallet.remove(wallet);
    }

    pub fn remove_by_id(&self, id: &str) {
        self.by_wallet.retain(|_, rule| rule.id != id);
    }

    pub fn list_ids(&self) -> Vec<String> {
        self.by_wallet.iter().map(|e| e.value().id.clone()).collect()
    }

    pub fn replace_all(&self, rules: Vec<KolRule>) {
        self.by_wallet.clear();
        for r in rules {
            self.by_wallet.insert(r.pubkey, r);
        }
    }

    #[inline]
    pub fn contains_enabled(&self, signer: &PubkeyBytes) -> bool {
        self.by_wallet.get(signer).map(|r| r.enabled).unwrap_or(false)
    }

    pub fn match_signer(&self, signer: &PubkeyBytes) -> Option<KolRule> {
        self.by_wallet
            .get(signer)
            .filter(|r| r.enabled)
            .map(|r| r.clone())
    }

    pub fn watched_accounts(&self) -> Vec<PubkeyBytes> {
        let mut out = Vec::with_capacity(self.by_wallet.len() * 2);
        for entry in self.by_wallet.iter() {
            let r = entry.value();
            if !r.enabled {
                continue;
            }
            out.push(r.pubkey);
            if let Some(ata) = r.quote_token_account {
                out.push(ata);
            }
        }
        out
    }

    pub async fn sync_from_control_plane(
        &self,
        api_base_url: &str,
        bearer_token: &str,
    ) -> Result<usize, reqwest::Error> {
        #[derive(Deserialize)]
        struct ApiKol {
            id: String,
            label: String,
            pubkey: String,
            quote: String,
            #[serde(rename = "triggerMargin")]
            trigger_margin: f64,
            #[serde(rename = "buySizeSol")]
            buy_size_sol: f64,
            #[serde(rename = "maxCurveReserveSol")]
            max_curve_reserve_sol: f64,
            enabled: bool,
        }
        #[derive(Deserialize)]
        struct KolsResponse {
            items: Vec<ApiKol>,
        }

        let url = format!("{}/api/kols", api_base_url.trim_end_matches('/'));
        let client = reqwest::Client::new();
        let resp: KolsResponse = client
            .get(&url)
            .bearer_auth(bearer_token)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;

        let mut rules = Vec::with_capacity(resp.items.len());
        for k in resp.items {
            match pubkey_from_bs58(&k.pubkey) {
                Ok(pubkey) => {
                    let is_spl = k.quote != "SOL";
                    let scale = match k.quote.as_str() {
                        "USDC" => 1_000_000.0,
                        "BONK" => 100_000.0,
                        _ => 1_000_000_000.0,
                    };
                    rules.push(KolRule {
                        id: k.id,
                        label: k.label,
                        pubkey,
                        quote_token_account: None,
                        is_spl_quote: is_spl,
                        margin_lamports: (k.trigger_margin * scale).max(1.0) as u64,
                        buy_size_lamports: (k.buy_size_sol * 1_000_000_000.0) as u64,
                        max_curve_reserve_lamports: (k.max_curve_reserve_sol * 1_000_000_000.0) as u64,
                        enabled: k.enabled,
                    });
                }
                Err(e) => warn!(kol = %k.id, error = %e, "Skipping KOL with invalid base58 pubkey"),
            }
        }
        let count = rules.len();
        self.replace_all(rules);
        info!(count, "Synced KOL watchlist from control plane");
        Ok(count)
    }
}
