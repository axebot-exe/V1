//! Lock-free round-robin Durable Nonce Pool (12+ accounts) for distinct-signature fan-out,
//! with live Solana RPC `getMultipleAccounts` durable-nonce hash synchronization and
//! deterministic `CreateAccountWithSeed + InitializeNonceAccount` auto-provisioning.

use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, RwLock,
};
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use tracing::{debug, info, warn};

use super::builder::{
    derive_seeded_pubkey, AccountMetaSpec, BuiltTransaction, InstructionSpec, TxVersion,
    COMPUTE_BUDGET_PROGRAM_ID, SYSTEM_PROGRAM_ID,
};
use super::wire::{serialize_and_sign_tx, HotWalletSigner};
use crate::ingest::{pubkey_from_bs58, pubkey_to_bs58, PubkeyBytes};

/// SysvarRecentBlockhashes (`SysvarRecentB1ockHashes11111111111111111111`).
const SYSVAR_RECENT_BLOCKHASHES: PubkeyBytes = [
    0x06, 0xa7, 0xd5, 0x17, 0x19, 0x2c, 0x56, 0x8e,
    0xe0, 0x8a, 0x84, 0x5f, 0x73, 0xd2, 0x97, 0x88,
    0xcf, 0x03, 0x5c, 0x31, 0x45, 0xb2, 0x1a, 0xb3,
    0x44, 0xd8, 0x06, 0x2e, 0xa9, 0x40, 0x00, 0x00,
];

/// SysvarRent (`SysvarRent111111111111111111111111111111111`).
const SYSVAR_RENT: PubkeyBytes = [
    0x06, 0xa7, 0xd5, 0x17, 0x19, 0x2c, 0x5c, 0x51,
    0x21, 0x8c, 0xc9, 0x4c, 0x3d, 0x4a, 0xf1, 0x7f,
    0x58, 0xda, 0xee, 0x08, 0x9b, 0xa1, 0xfd, 0x44,
    0xe3, 0xdb, 0xd9, 0x8a, 0x00, 0x00, 0x00, 0x00,
];

/// Durable nonce account size (80 bytes) & rent-exempt funding floor (0.0015 SOL).
const NONCE_ACCOUNT_SPACE: u64 = 80;
const NONCE_MIN_RENT_LAMPORTS: u64 = 1_500_000;

/// Extracts the 32-byte durable nonce blockhash from raw 80-byte Solana `NonceState::Initialized` data.
/// Layout: `version: u32 (0..4) | state: u32 (4..8, 1=Initialized) | authority: [u8;32] (8..40) | blockhash: [u8;32] (40..72) | fee_calc: u64 (72..80)`
pub fn parse_nonce_hash_from_account_data(data: &[u8]) -> Option<[u8; 32]> {
    if data.len() < 72 {
        return None;
    }
    let state = u32::from_le_bytes(data[4..8].try_into().ok()?);
    if state != 1 {
        return None;
    }
    let mut hash = [0u8; 32];
    hash.copy_from_slice(&data[40..72]);
    Some(hash)
}

/// Builds `SystemProgram::CreateAccountWithSeed` + `SystemProgram::InitializeNonceAccount`
/// instructions for a deterministic nonce account owned by `hot_wallet` (zero extra signers needed).
pub fn build_create_seeded_nonce_instructions(
    hot_wallet: PubkeyBytes,
    seed: &str,
    lamports: u64,
) -> (PubkeyBytes, Vec<InstructionSpec>) {
    let nonce_pubkey = derive_seeded_pubkey(&hot_wallet, seed, &SYSTEM_PROGRAM_ID);
    let rent = lamports.max(NONCE_MIN_RENT_LAMPORTS);

    let mut create_data = Vec::with_capacity(4 + 32 + 8 + seed.len() + 8 + 8 + 32);
    create_data.extend_from_slice(&3u32.to_le_bytes()); // CreateAccountWithSeed
    create_data.extend_from_slice(&hot_wallet);
    create_data.extend_from_slice(&(seed.len() as u64).to_le_bytes());
    create_data.extend_from_slice(seed.as_bytes());
    create_data.extend_from_slice(&rent.to_le_bytes());
    create_data.extend_from_slice(&NONCE_ACCOUNT_SPACE.to_le_bytes());
    create_data.extend_from_slice(&SYSTEM_PROGRAM_ID);

    let mut init_data = Vec::with_capacity(4 + 32);
    init_data.extend_from_slice(&6u32.to_le_bytes()); // InitializeNonceAccount
    init_data.extend_from_slice(&hot_wallet); // authority = hot_wallet

    let ixs = vec![
        InstructionSpec {
            label: "create_nonce_account_with_seed",
            program_id: SYSTEM_PROGRAM_ID,
            accounts: vec![
                AccountMetaSpec { pubkey: hot_wallet, is_signer: true, is_writable: true },
                AccountMetaSpec { pubkey: nonce_pubkey, is_signer: false, is_writable: true },
            ],
            data: create_data,
        },
        InstructionSpec {
            label: "initialize_nonce_account",
            program_id: SYSTEM_PROGRAM_ID,
            accounts: vec![
                AccountMetaSpec { pubkey: nonce_pubkey, is_signer: false, is_writable: true },
                AccountMetaSpec { pubkey: SYSVAR_RECENT_BLOCKHASHES, is_signer: false, is_writable: false },
                AccountMetaSpec { pubkey: SYSVAR_RENT, is_signer: false, is_writable: false },
            ],
            data: init_data,
        },
    ];
    (nonce_pubkey, ixs)
}

#[derive(Debug, Clone)]
pub struct NonceAccount {
    pub pubkey: PubkeyBytes,
    pub nonce_hash: [u8; 32],
    pub ready: bool,
}

#[derive(Clone)]
pub struct NoncePool {
    accounts: Arc<RwLock<Vec<NonceAccount>>>,
    cursor: Arc<AtomicUsize>,
}

impl NoncePool {
    pub fn new(accounts: Vec<NonceAccount>) -> Self {
        Self {
            accounts: Arc::new(RwLock::new(accounts)),
            cursor: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Replaces the pool contents on hot-reload or nonce creation.
    pub fn replace(&self, accounts: Vec<NonceAccount>) {
        if let Ok(mut guard) = self.accounts.write() {
            *guard = accounts;
        }
    }

    /// Updates a single nonce account's 32-byte durable blockhash and marks it ready.
    pub fn update_hash(&self, pubkey: &PubkeyBytes, hash: [u8; 32]) {
        if let Ok(mut guard) = self.accounts.write() {
            if let Some(acc) = guard.iter_mut().find(|a| &a.pubkey == pubkey) {
                acc.nonce_hash = hash;
                acc.ready = hash != [0u8; 32];
            }
        }
    }

    pub fn pubkeys(&self) -> Vec<PubkeyBytes> {
        self.accounts
            .read()
            .map(|g| g.iter().map(|a| a.pubkey).collect())
            .unwrap_or_default()
    }

    pub fn snapshot(&self) -> Vec<NonceAccount> {
        self.accounts
            .read()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    /// Claims the next ready durable nonce account in round-robin order and marks it in-flight
    /// (`ready = false`) until the RPC/Geyser sync observes its advanced hash.
    pub fn next_ready(&self) -> Option<NonceAccount> {
        let mut guard = self.accounts.write().ok()?;
        let len = guard.len();
        if len == 0 {
            return None;
        }
        let start = self.cursor.fetch_add(1, Ordering::Relaxed) % len;
        for offset in 0..len {
            let idx = (start + offset) % len;
            if guard[idx].ready {
                guard[idx].ready = false;
                return Some(guard[idx].clone());
            }
        }
        None
    }

    /// Deterministically derives `target_count` seeded nonce accounts (`whal-nonce-0..N`),
    /// immediately loads any already-initialized accounts on-chain, and creates any missing
    /// ones via batched `CreateAccountWithSeed + InitializeNonceAccount` transactions.
    pub async fn ensure_seeded_nonces(
        &self,
        rpc_url: &str,
        signer: Option<Arc<HotWalletSigner>>,
        hot_wallet: PubkeyBytes,
        target_count: usize,
        min_balance_lamports: u64,
    ) -> Result<usize, String> {
        let count = target_count.clamp(1, 32);
        if rpc_url.trim().is_empty() || hot_wallet == [0u8; 32] {
            return Ok(0);
        }
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(8))
            .build()
            .unwrap_or_default();

        let seeds: Vec<String> = (0..count).map(|i| format!("whal-nonce-{i}")).collect();
        let derived: Vec<PubkeyBytes> = seeds
            .iter()
            .map(|s| derive_seeded_pubkey(&hot_wallet, s, &SYSTEM_PROGRAM_ID))
            .collect();
        let pk_strings: Vec<String> = derived.iter().map(pubkey_to_bs58).collect();

        let resp = http
            .post(rpc_url)
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "getMultipleAccounts",
                "params": [pk_strings, { "encoding": "base64", "commitment": "processed" }]
            }))
            .send()
            .await
            .map_err(|e| format!("ensure_seeded_nonces RPC error: {e}"))?;
        let json: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("ensure_seeded_nonces parse error: {e}"))?;
        let values = json
            .pointer("/result/value")
            .and_then(|v| v.as_array())
            .ok_or_else(|| "ensure_seeded_nonces missing result.value".to_string())?;

        let mut pool_entries = Vec::with_capacity(count);
        let mut missing_seeds: Vec<String> = Vec::new();
        let mut ready_now = 0usize;

        for ((seed, pk), entry) in seeds.iter().zip(derived.iter()).zip(values.iter()) {
            let parsed_hash = entry
                .get("data")
                .and_then(|d| d.as_array())
                .and_then(|a| a.first())
                .and_then(|s| s.as_str())
                .and_then(|b64| BASE64.decode(b64).ok())
                .and_then(|raw| parse_nonce_hash_from_account_data(&raw));
            if let Some(hash) = parsed_hash {
                ready_now += 1;
                pool_entries.push(NonceAccount {
                    pubkey: *pk,
                    nonce_hash: hash,
                    ready: true,
                });
            } else {
                pool_entries.push(NonceAccount {
                    pubkey: *pk,
                    nonce_hash: [0u8; 32],
                    ready: false,
                });
                if entry.is_null() {
                    missing_seeds.push(seed.clone());
                }
            }
        }

        // Load all derived accounts immediately so existing ones are usable right away.
        self.replace(pool_entries);
        info!(
            ready = ready_now,
            missing = missing_seeds.len(),
            target = count,
            "Checked deterministic durable nonce pool on-chain"
        );

        if missing_seeds.is_empty() {
            return Ok(ready_now);
        }
        let Some(signer) = signer else {
            warn!(
                missing = missing_seeds.len(),
                "Cannot auto-create missing durable nonce accounts without WHAL_HOT_WALLET_KEYPAIR"
            );
            return Ok(ready_now);
        };

        // Fetch recent blockhash once to submit creation batches (4 nonce accounts per v0 tx).
        let bh_resp = http
            .post(rpc_url)
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "getLatestBlockhash",
                "params": [{ "commitment": "confirmed" }]
            }))
            .send()
            .await
            .map_err(|e| format!("getLatestBlockhash failed: {e}"))?;
        let bh_json: serde_json::Value = bh_resp
            .json()
            .await
            .map_err(|e| format!("getLatestBlockhash parse failed: {e}"))?;
        let bh_str = bh_json
            .pointer("/result/value/blockhash")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "missing blockhash in getLatestBlockhash".to_string())?;
        let recent_blockhash = pubkey_from_bs58(bh_str).map_err(|e| e.to_string())?;

        let mut submitted_batches = 0usize;
        for chunk in missing_seeds.chunks(4) {
            let mut ixs = Vec::with_capacity(2 + chunk.len() * 2);
            let mut cu_lim = Vec::with_capacity(5);
            cu_lim.push(2u8);
            cu_lim.extend_from_slice(&100_000u32.to_le_bytes());
            ixs.push(InstructionSpec {
                label: "compute_budget_limit",
                program_id: COMPUTE_BUDGET_PROGRAM_ID,
                accounts: vec![],
                data: cu_lim,
            });
            let mut cu_px = Vec::with_capacity(9);
            cu_px.push(3u8);
            cu_px.extend_from_slice(&200_000u64.to_le_bytes());
            ixs.push(InstructionSpec {
                label: "compute_budget_price",
                program_id: COMPUTE_BUDGET_PROGRAM_ID,
                accounts: vec![],
                data: cu_px,
            });
            for seed in chunk {
                let (_pk, pair) = build_create_seeded_nonce_instructions(
                    hot_wallet,
                    seed,
                    min_balance_lamports,
                );
                ixs.extend(pair);
            }
            let tx = BuiltTransaction {
                version: TxVersion::V0,
                v1_config: None,
                lookup_tables: vec![],
                recent_blockhash,
                fee_payer: hot_wallet,
                ephemeral_token_account: [0u8; 32],
                ephemeral_seed: String::new(),
                instructions: ixs,
            };
            let (wire, sig) = serialize_and_sign_tx(&tx, &signer);
            let send_resp = http
                .post(rpc_url)
                .json(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "sendTransaction",
                    "params": [
                        BASE64.encode(&wire),
                        { "encoding": "base64", "skipPreflight": false, "maxRetries": 3 }
                    ]
                }))
                .send()
                .await;
            match send_resp {
                Ok(r) => {
                    let body = r.json::<serde_json::Value>().await.ok();
                    if let Some(err) = body.as_ref().and_then(|j| j.get("error")) {
                        warn!(sig = %sig, error = %err, "Durable nonce auto-create batch rejected");
                    } else {
                        submitted_batches += 1;
                        info!(sig = %sig, created = chunk.len(), "Submitted durable nonce auto-create batch");
                    }
                }
                Err(e) => warn!(error = %e, "Failed to send durable nonce auto-create batch"),
            }
        }

        if submitted_batches > 0 {
            tokio::time::sleep(Duration::from_millis(2_500)).await;
            let _ = self.refresh_from_rpc(&http, rpc_url).await;
        }
        Ok(self.ready_count())
    }

    /// Fetches fresh durable nonce hashes for all configured accounts via Solana RPC `getMultipleAccounts`.
    pub async fn refresh_from_rpc(
        &self,
        http: &reqwest::Client,
        rpc_url: &str,
    ) -> Result<usize, String> {
        let pks = self.pubkeys();
        if pks.is_empty() || rpc_url.trim().is_empty() {
            return Ok(0);
        }
        let pk_strings: Vec<String> = pks.iter().map(pubkey_to_bs58).collect();
        let payload = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "getMultipleAccounts",
            "params": [pk_strings, { "encoding": "base64", "commitment": "processed" }]
        });
        let mut json: Option<serde_json::Value> = None;
        for url in [
            rpc_url,
            "https://solana-rpc.publicnode.com",
            "https://api.mainnet-beta.solana.com",
        ] {
            if url.trim().is_empty() {
                continue;
            }
            let Ok(resp) = http.post(url).json(&payload).send().await else {
                continue;
            };
            if !resp.status().is_success() {
                continue;
            }
            let Ok(val) = resp.json::<serde_json::Value>().await else {
                continue;
            };
            if val.get("error").is_some_and(|e| !e.is_null()) {
                continue;
            }
            if val.pointer("/result/value").and_then(|v| v.as_array()).is_some() {
                json = Some(val);
                break;
            }
        }
        let json = json.ok_or_else(|| "nonce RPC missing result.value across primary + backups".to_string())?;
        let values = json
            .pointer("/result/value")
            .and_then(|v| v.as_array())
            .ok_or_else(|| "nonce RPC missing result.value".to_string())?;

        let mut updated = 0usize;
        for (pk, entry) in pks.iter().zip(values.iter()) {
            let Some(b64) = entry
                .get("data")
                .and_then(|d| d.as_array())
                .and_then(|a| a.first())
                .and_then(|s| s.as_str())
            else {
                continue;
            };
            if let Ok(raw) = BASE64.decode(b64) {
                if let Some(hash) = parse_nonce_hash_from_account_data(&raw) {
                    self.update_hash(pk, hash);
                    updated += 1;
                }
            }
        }
        debug!(updated, total = pks.len(), "Refreshed durable nonce hashes from RPC");
        Ok(updated)
    }

    /// Spawns a background task that continuously refreshes durable nonce hashes from RPC.
    pub fn spawn_rpc_sync(self, rpc_url: String, interval_secs: u64) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let http = reqwest::Client::new();
            let mut ticker = tokio::time::interval(Duration::from_secs(interval_secs.max(2)));
            info!(interval_secs, "Durable NoncePool RPC sync task started");
            loop {
                ticker.tick().await;
                if self.is_empty() {
                    continue;
                }
                if let Err(e) = self.refresh_from_rpc(&http, &rpc_url).await {
                    warn!(error = %e, "Durable nonce RPC refresh failed");
                }
            }
        })
    }

    pub fn len(&self) -> usize {
        self.accounts.read().map(|g| g.len()).unwrap_or(0)
    }

    pub fn ready_count(&self) -> usize {
        self.accounts
            .read()
            .map(|g| g.iter().filter(|a| a.ready).count())
            .unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_initialized_solana_nonce_hash() {
        let mut raw = vec![0u8; 80];
        raw[0..4].copy_from_slice(&1u32.to_le_bytes()); // version
        raw[4..8].copy_from_slice(&1u32.to_le_bytes()); // Initialized
        let expected = [0xAB; 32];
        raw[40..72].copy_from_slice(&expected);
        assert_eq!(parse_nonce_hash_from_account_data(&raw), Some(expected));

        // Uninitialized state (0) returns None
        raw[4..8].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(parse_nonce_hash_from_account_data(&raw), None);
    }

    #[test]
    fn builds_deterministic_seeded_nonce_instructions() {
        let hot = [0x11; 32];
        let (pk0, ixs0) = build_create_seeded_nonce_instructions(hot, "whal-nonce-0", 1_500_000);
        let (pk1, _) = build_create_seeded_nonce_instructions(hot, "whal-nonce-1", 1_500_000);
        assert_ne!(pk0, pk1);
        assert_eq!(ixs0.len(), 2);
        assert_eq!(ixs0[0].label, "create_nonce_account_with_seed");
        assert_eq!(ixs0[1].label, "initialize_nonce_account");
        assert_eq!(&ixs0[1].data[0..4], &6u32.to_le_bytes());
        assert_eq!(&ixs0[1].data[4..36], &hot);
    }
}
