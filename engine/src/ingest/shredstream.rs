//! Primary feed: Jito ShredStream ingestor (`E2x1` 0-slot / 1-slot Pump.fun copy-trading).
//!
//! Connects to the Jito ShredStream proxy over gRPC (`/shredstream.ShredstreamProxy/SubscribeEntries`),
//! decodes raw Solana bincode `Vec<Entry>` batches directly from shreds before block confirmation,
//! converts watchlist transactions into `DecodedTx`, feeds them into `SignalDetector` -> `OpportunityBus`,
//! and triggers 0-slot / 1-slot mirrored 100% exits whenever any enabled watchlist wallet sells a held mint.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dashmap::{DashMap, DashSet};
use prost::Message as ProstMessage;
use tokio::sync::mpsc;
use tonic::codec::ProstCodec;
use tonic::metadata::MetadataValue;
use tracing::{debug, info, warn};

/// Global lock-free in-RAM Address Lookup Table (ALT) cache for <1us v0 tx resolution on ShredStream hot path.
/// Used ONLY to decode copied traders' router transactions; our own outbound txs use 0 ALTs.
static ALT_CACHE: OnceLock<DashMap<PubkeyBytes, Vec<PubkeyBytes>>> = OnceLock::new();
static ALT_PENDING: OnceLock<DashSet<PubkeyBytes>> = OnceLock::new();
static ALT_FETCH_TX: OnceLock<mpsc::Sender<PubkeyBytes>> = OnceLock::new();

fn alt_cache_disk_path() -> std::path::PathBuf {
    std::env::var("WHAL_ALT_CACHE_PATH")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from(".alt_cache.bin"))
}

/// Loads previously persisted target Address Lookup Tables synchronously at startup.
pub fn load_alt_cache_from_disk() {
    let cache = ALT_CACHE.get_or_init(DashMap::new);
    let path = alt_cache_disk_path();
    let Ok(bytes) = std::fs::read(&path) else { return };
    if bytes.len() < 4 {
        return;
    }
    let count = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let mut pos = 4usize;
    let mut loaded = 0usize;
    for _ in 0..count {
        if pos + 34 > bytes.len() {
            break;
        }
        let mut alt_pk = [0u8; 32];
        alt_pk.copy_from_slice(&bytes[pos..pos + 32]);
        pos += 32;
        let addr_count = u16::from_le_bytes([bytes[pos], bytes[pos + 1]]) as usize;
        pos += 2;
        let need = addr_count.saturating_mul(32);
        if pos + need > bytes.len() {
            break;
        }
        let mut addrs = Vec::with_capacity(addr_count);
        for chunk in bytes[pos..pos + need].chunks_exact(32) {
            if let Ok(pk) = <[u8; 32]>::try_from(chunk) {
                addrs.push(pk);
            }
        }
        pos += need;
        if !addrs.is_empty() {
            cache.insert(alt_pk, addrs);
            loaded += 1;
        }
    }
    if loaded > 0 {
        info!(loaded, path = %path.display(), "Loaded persistent ALT_CACHE from disk");
    }
}

fn save_alt_cache_to_disk() {
    let Some(cache) = ALT_CACHE.get() else { return };
    let path = alt_cache_disk_path();
    let tmp = path.with_extension("bin.tmp");
    let entries: Vec<(PubkeyBytes, Vec<PubkeyBytes>)> = cache
        .iter()
        .map(|e| (*e.key(), e.value().clone()))
        .collect();
    let mut buf = Vec::with_capacity(4 + entries.len() * 128);
    buf.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for (alt_pk, addrs) in entries {
        buf.extend_from_slice(&alt_pk);
        let n = addrs.len().min(u16::MAX as usize) as u16;
        buf.extend_from_slice(&n.to_le_bytes());
        for a in addrs.iter().take(n as usize) {
            buf.extend_from_slice(a);
        }
    }
    if std::fs::write(&tmp, &buf).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// Spawns the background RPC fetcher that populates `ALT_CACHE` whenever an unseen watchlist v0 ALT appears.
pub fn spawn_alt_cache_loader(rpc_url: String) {
    let _ = ALT_CACHE.get_or_init(DashMap::new);
    let _ = ALT_PENDING.get_or_init(DashSet::new);
    let (tx, mut rx) = mpsc::channel::<PubkeyBytes>(512);
    if ALT_FETCH_TX.set(tx).is_err() {
        return;
    }
    tokio::spawn(async move {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap_or_default();
        let mut batch: Vec<PubkeyBytes> = Vec::with_capacity(32);
        let mut ticker = tokio::time::interval(Duration::from_millis(10));
        let mut dirty_disk = false;
        let mut last_disk_save = std::time::Instant::now();
        loop {
            tokio::select! {
                Some(pk) = rx.recv() => {
                    if !batch.contains(&pk) {
                        batch.push(pk);
                    }
                    if batch.len() < 16 {
                        continue;
                    }
                }
                _ = ticker.tick() => {
                    if dirty_disk && last_disk_save.elapsed() >= Duration::from_secs(30) {
                        dirty_disk = false;
                        last_disk_save = std::time::Instant::now();
                        let _ = tokio::task::spawn_blocking(save_alt_cache_to_disk);
                    }
                    if batch.is_empty() {
                        continue;
                    }
                }
            }
            let to_fetch: Vec<PubkeyBytes> = std::mem::take(&mut batch);
            let keys: Vec<String> = to_fetch.iter().map(|k| bs58::encode(k).into_string()).collect();
            let req_body = serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "getMultipleAccounts",
                "params": [keys, { "encoding": "base64", "commitment": "processed" }]
            });
            let pending = ALT_PENDING.get_or_init(DashSet::new);
            let mut fetched_ok = false;
            let mut any_new = false;
            if let Ok(resp) = http.post(&rpc_url).json(&req_body).send().await {
                if let Ok(body) = resp.json::<serde_json::Value>().await {
                    if let Some(vals) = body.pointer("/result/value").and_then(|v| v.as_array()) {
                        fetched_ok = true;
                        let cache = ALT_CACHE.get_or_init(DashMap::new);
                        for (i, acc) in vals.iter().enumerate() {
                            let Some(&alt_pk) = to_fetch.get(i) else { continue };
                            if let Some(b64) = acc.pointer("/data/0").and_then(|v| v.as_str()) {
                                if let Ok(buf) = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, b64) {
                                    if buf.len() >= 56 {
                                        let mut addrs = Vec::with_capacity((buf.len() - 56) / 32);
                                        for chunk in buf[56..].chunks_exact(32) {
                                            if let Ok(pk) = <[u8; 32]>::try_from(chunk) {
                                                addrs.push(pk);
                                            }
                                        }
                                        if !addrs.is_empty() {
                                            if cache.len() > 6_000 {
                                                let evict: Vec<PubkeyBytes> = cache
                                                    .iter()
                                                    .take(500)
                                                    .map(|e| *e.key())
                                                    .collect();
                                                for k in evict {
                                                    cache.remove(&k);
                                                }
                                            }
                                            cache.insert(alt_pk, addrs);
                                            any_new = true;
                                        }
                                    }
                                }
                            }
                            pending.remove(&alt_pk);
                        }
                    }
                }
            }
            if any_new {
                dirty_disk = true;
                if last_disk_save.elapsed() >= Duration::from_secs(30) {
                    dirty_disk = false;
                    last_disk_save = std::time::Instant::now();
                    let _ = tokio::task::spawn_blocking(save_alt_cache_to_disk);
                }
            }
            if !fetched_ok {
                for pk in &to_fetch {
                    pending.remove(pk);
                }
            }
        }
    });
}

#[inline]
fn request_alt_if_missing(alt_pk: PubkeyBytes) {
    let pending = ALT_PENDING.get_or_init(DashSet::new);
    if pending.len() > 8_000 {
        pending.clear();
    }
    if pending.insert(alt_pk) {
        let sent = ALT_FETCH_TX.get().map(|tx| tx.try_send(alt_pk).is_ok()).unwrap_or(false);
        if !sent {
            pending.remove(&alt_pk);
        }
    }
}

use super::bus::OpportunityBus;
use super::detector::{
    is_pumpfun_buy_disc, is_pumpfun_sell_disc, SignalDetector, PUMPFUN_PROGRAM_ID,
};
use super::telemetry::TelemetryEmitter;
use super::types::{DecodedInstruction, DecodedTx, PubkeyBytes};

#[derive(Debug, Clone)]
pub struct ShredStreamConfig {
    pub endpoint_url: String,
    pub auth_token: Option<String>,
}

/// Wire-compatible `shredstream.SubscribeEntriesRequest`.
#[derive(Clone, PartialEq, ProstMessage)]
struct SubscribeEntriesRequest {}

/// Wire-compatible `shredstream.Entry`.
#[derive(Clone, PartialEq, ProstMessage)]
struct ShredEntryBatch {
    #[prost(uint64, tag = "1")]
    pub slot: u64,
    #[prost(bytes = "vec", tag = "2")]
    pub entries: Vec<u8>,
}

/// Runs the primary Jito ShredStream ingestion loop with automatic exponential backoff.
pub struct ShredStreamIngestor {
    cfg: ShredStreamConfig,
    detector: Arc<SignalDetector>,
    bus: OpportunityBus,
    telemetry: Option<TelemetryEmitter>,
    latest_slot: Arc<AtomicU64>,
    /// Carries `(bot_token_account, sell_slot)` so pyramided positions close independently and 1-slot flips trigger non-nonce blasts.
    mirror_exit_watcher: std::sync::RwLock<Option<(Arc<crate::exits::ExitEngine>, mpsc::Sender<(PubkeyBytes, u64)>)>>,
    shadow_mirror_exit_watcher: std::sync::RwLock<Option<(Arc<crate::exits::ExitEngine>, mpsc::Sender<(PubkeyBytes, u64)>)>>,
}

impl ShredStreamIngestor {
    pub fn new(
        cfg: ShredStreamConfig,
        detector: Arc<SignalDetector>,
        bus: OpportunityBus,
        telemetry: Option<TelemetryEmitter>,
    ) -> Self {
        Self {
            cfg,
            detector,
            bus,
            telemetry,
            latest_slot: Arc::new(AtomicU64::new(0)),
            mirror_exit_watcher: std::sync::RwLock::new(None),
            shadow_mirror_exit_watcher: std::sync::RwLock::new(None),
        }
    }

    pub fn set_mirror_exit_watcher(
        &self,
        exits: Arc<crate::exits::ExitEngine>,
        tx: mpsc::Sender<(PubkeyBytes, u64)>,
    ) {
        if let Ok(mut g) = self.mirror_exit_watcher.write() {
            *g = Some((exits, tx));
        }
    }

    pub fn set_shadow_mirror_exit_watcher(
        &self,
        exits: Arc<crate::exits::ExitEngine>,
        tx: mpsc::Sender<(PubkeyBytes, u64)>,
    ) {
        if let Ok(mut g) = self.shadow_mirror_exit_watcher.write() {
            *g = Some((exits, tx));
        }
    }

    pub fn latest_slot(&self) -> u64 {
        self.latest_slot.load(Ordering::Relaxed)
    }

    /// Checks if `tx` is a Pump.fun sell by a tracked watchlist wallet on any open position
    /// opened by that wallet (supports pyramided positions on the same mint + 1-slot mirror flips).
    fn check_mirror_exit(
        &self,
        tx: &DecodedTx,
        watcher: &std::sync::RwLock<Option<(Arc<crate::exits::ExitEngine>, mpsc::Sender<(PubkeyBytes, u64)>)>>,
    ) {
        let Ok(guard) = watcher.read() else { return };
        let Some((exits, exit_tx)) = guard.as_ref() else { return };
        if !exits.has_open_positions() {
            return;
        }
        // Always allow mirror-exits for any signer that opened a currently held position,
        // even if that KOL was later auto-paused/disabled by the circuit breaker (prevents orphaned positions).
        let open_positions = exits.list_positions();
        let watchlist = self.detector.watchlist();
        let selling_wallets: Vec<PubkeyBytes> = tx
            .signers
            .iter()
            .copied()
            .filter(|s| {
                watchlist.contains_enabled(s)
                    || open_positions.iter().any(|p| p.kol_wallet.as_ref() == Some(s))
            })
            .collect();
        if selling_wallets.is_empty() {
            return;
        }

        let is_known_buy = tx
            .instructions
            .iter()
            .any(|ix| ix.data.len() >= 8 && is_pumpfun_buy_disc(&ix.data[0..8]));
        let has_close_account = tx.instructions.iter().any(|ix| {
            (ix.program_id == crate::executor::SPL_TOKEN_PROGRAM_ID
                || ix.program_id == crate::executor::TOKEN_2022_PROGRAM_ID)
                && ix.data.len() == 1
                && ix.data[0] == 9
        });
        let has_large_sol_buy_transfer = tx.instructions.iter().any(|ix| {
            ix.program_id == crate::executor::SYSTEM_PROGRAM_ID
                && ix.data.len() >= 12
                && ix.data[0..4] == [2, 0, 0, 0]
                && u64::from_le_bytes(ix.data[4..12].try_into().unwrap_or([0; 8])) >= 50_000_000
        });

        for pos in open_positions {
            // Only close positions opened by the selling wallet (so pyramided positions from other wallets stay open).
            if let Some(ref opener) = pos.kol_wallet {
                if !selling_wallets.contains(opener) {
                    continue;
                }
            }
            let is_direct_sell = tx.instructions.iter().any(|ix| {
                ix.program_id == PUMPFUN_PROGRAM_ID
                    && ix.accounts.contains(&pos.mint)
                    && ix.data.len() >= 8
                    && is_pumpfun_sell_disc(&ix.data[0..8])
            });
            let creates_mint_ata = tx.instructions.iter().any(|ix| {
                ix.program_id == crate::executor::ASSOCIATED_TOKEN_PROGRAM_ID
                    && ix.accounts.contains(&pos.mint)
            });
            let is_router_sell = !is_direct_sell
                && !is_known_buy
                && (has_close_account || (!has_large_sol_buy_transfer && !creates_mint_ata))
                && tx.instructions.iter().any(|ix| {
                    ix.accounts.contains(&pos.mint) && ix.accounts.contains(&PUMPFUN_PROGRAM_ID)
                });

            if is_direct_sell || is_router_sell {
                let _ = exit_tx.try_send((pos.bot_token_account, tx.slot));
            }
        }
    }

    /// Processes a single reconstructed shred transaction through mirror-exit watchers and
    /// the Pump.fun copy-trade `SignalDetector`, publishing triggers to `OpportunityBus`.
    #[inline]
    pub fn handle_decoded_tx(&self, tx: &DecodedTx) -> usize {
        self.latest_slot.fetch_max(tx.slot, Ordering::Relaxed);
        self.check_mirror_exit(tx, &self.mirror_exit_watcher);
        self.check_mirror_exit(tx, &self.shadow_mirror_exit_watcher);

        let triggers = self.detector.inspect_tx(tx);
        let count = triggers.len();
        for ev in triggers {
            if let Some(ref tel) = self.telemetry {
                tel.emit_trigger(&ev);
            }
            self.bus.publish(ev);
        }
        count
    }

    /// Spawns a consumer task reading reconstructed transactions from an upstream channel.
    pub fn spawn_channel_consumer(
        self: Arc<Self>,
        mut rx: mpsc::Receiver<DecodedTx>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            info!(endpoint = %self.cfg.endpoint_url, "ShredStream consumer started");
            while let Some(tx) = rx.recv().await {
                self.handle_decoded_tx(&tx);
            }
            warn!("ShredStream transaction channel closed");
        })
    }

    /// Spawns the live Jito ShredStream gRPC `SubscribeEntries` loop with automatic reconnects.
    pub fn spawn_live(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            if self.cfg.endpoint_url.trim().is_empty() {
                warn!("ShredStream endpoint empty; live ShredStream ingestor disabled");
                return;
            }
            let mut backoff_ms = 500u64;
            loop {
                match self.connect_endpoint().await {
                    Ok(channel) => {
                        backoff_ms = 500;
                        if let Err(e) = self.stream_entries(channel).await {
                            warn!(error = %e, "ShredStream stream ended; reconnecting");
                        }
                    }
                    Err(e) => {
                        warn!(error = %e, backoff_ms, "Invalid ShredStream endpoint; backing off");
                    }
                }
                tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                backoff_ms = (backoff_ms * 2).min(10_000);
            }
        })
    }

    async fn stream_entries(&self, channel: tonic::transport::Channel) -> Result<(), String> {
        let mut grpc = tonic::client::Grpc::new(channel);
        grpc.ready().await.map_err(|e| format!("grpc ready: {e}"))?;

        let codec: ProstCodec<SubscribeEntriesRequest, ShredEntryBatch> = ProstCodec::default();
        let path = tonic::codegen::http::uri::PathAndQuery::from_static(
            "/shredstream.ShredstreamProxy/SubscribeEntries",
        );
        let mut req = tonic::Request::new(SubscribeEntriesRequest {});
        if let Some(tok) = &self.cfg.auth_token {
            if let Ok(val) = MetadataValue::try_from(tok.as_str()) {
                req.metadata_mut().insert("x-token", val.clone());
                req.metadata_mut().insert("authorization", val);
            }
        }

        let mut stream = grpc
            .server_streaming(req, path, codec)
            .await
            .map_err(|e| format!("SubscribeEntries failed: {e}"))?
            .into_inner();

        info!(endpoint = %self.cfg.endpoint_url, "Subscribed to Jito ShredStream SubscribeEntries");
        let mut stats_batches = 0u64;
        let mut stats_txs = 0u64;
        let mut stats_watchlist_txs = 0u64;
        let mut stats_triggers = 0u64;
        let mut last_log = std::time::Instant::now();

        while let Some(batch) = stream.message().await.map_err(|e| e.to_string())? {
            self.latest_slot.fetch_max(batch.slot, Ordering::Relaxed);
            let now_us = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_micros() as u64)
                .unwrap_or(0);
            let watchlist = self.detector.watchlist();
            // Zero-alloc pre-filter: ONLY decode transactions signed by an enabled watchlist wallet!
            let (txs, total_in_batch) = decode_bincode_entries_filtered(
                batch.slot,
                now_us,
                &batch.entries,
                |key, is_signer| is_signer && watchlist.contains_enabled(key),
            );
            stats_batches += 1;
            stats_txs += total_in_batch as u64;
            stats_watchlist_txs += txs.len() as u64;
            debug!(slot = batch.slot, txs = txs.len(), "Decoded watchlist shred batch");
            for tx in &txs {
                stats_triggers += self.handle_decoded_tx(tx) as u64;
            }
            if last_log.elapsed() >= Duration::from_secs(10) {
                info!(
                    slot = batch.slot,
                    batches = stats_batches,
                    txs = stats_txs,
                    watchlist_txs = stats_watchlist_txs,
                    triggers = stats_triggers,
                    "LocalShred 10s decode stats"
                );
                stats_batches = 0;
                stats_txs = 0;
                stats_watchlist_txs = 0;
                stats_triggers = 0;
                last_log = std::time::Instant::now();
            }
        }
        Ok(())
    }

    /// Maintains the gRPC channel to the Jito ShredStream proxy with backoff reconnects.
    pub async fn connect_endpoint(&self) -> Result<tonic::transport::Channel, tonic::transport::Error> {
        let mut backoff_ms = 250u64;
        loop {
            match tonic::transport::Endpoint::from_shared(self.cfg.endpoint_url.clone()) {
                Ok(ep) => match ep
                    .tcp_nodelay(true)
                    .http2_adaptive_window(true)
                    .initial_connection_window_size(16 * 1024 * 1024)
                    .initial_stream_window_size(8 * 1024 * 1024)
                    .connect()
                    .await
                {
                    Ok(ch) => {
                        info!(endpoint = %self.cfg.endpoint_url, "Connected to Jito ShredStream gRPC");
                        return Ok(ch);
                    }
                    Err(e) => {
                        warn!(error = %e, backoff_ms, "ShredStream connect failed; retrying");
                    }
                },
                Err(e) => return Err(e),
            }
            tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
            backoff_ms = (backoff_ms * 2).min(5_000);
        }
    }
}

/// Official `solana-entry 4.3` + `wincode 0.6` deserializer.
pub fn decode_bincode_entries(slot: u64, received_at_us: u64, bytes: &[u8]) -> Vec<DecodedTx> {
    decode_bincode_entries_filtered(slot, received_at_us, bytes, |_, _| true).0
}

/// Zero-allocation pre-filtered `solana-entry 4.3` + `wincode 0.6` deserializer.
/// Evaluates `keep_key(pubkey, is_signer)` BEFORE allocating any Vec or touching `ALT_CACHE`.
pub fn decode_bincode_entries_filtered<F>(
    slot: u64,
    received_at_us: u64,
    bytes: &[u8],
    keep_key: F,
) -> (Vec<DecodedTx>, usize)
where
    F: Fn(&PubkeyBytes, bool) -> bool,
{
    let entries = match wincode::deserialize::<solana_entry::block_component::BlockComponent>(bytes) {
        Ok(solana_entry::block_component::BlockComponent::EntryBatch(e)) => e,
        _ => match wincode::deserialize::<Vec<solana_entry::entry::Entry>>(bytes) {
            Ok(e) => e,
            Err(_) => return (Vec::new(), 0),
        },
    };
    let mut out = Vec::new();
    let mut total_txs = 0usize;
    for entry in entries {
        for tx in entry.transactions {
            total_txs += 1;
            let msg = &tx.message;
            let static_keys = msg.static_account_keys();
            let num_req_sigs = msg.header().num_required_signatures as usize;
            let mut keep = false;
            for (i, pk) in static_keys.iter().enumerate() {
                let b = pk.to_bytes();
                if keep_key(&b, i < num_req_sigs) {
                    keep = true;
                    break;
                }
            }
            if !keep {
                continue;
            }
            let mut signature = [0u8; 64];
            if let Some(sig) = tx.signatures.first() {
                signature.copy_from_slice(sig.as_ref());
            }
            let signers: Vec<PubkeyBytes> = static_keys
                .iter()
                .take(num_req_sigs)
                .map(|pk| pk.to_bytes())
                .collect();

            // Resolve v0 Address Lookup Tables (ALTs) from lock-free RAM cache for watched traders' router txs.
            let mut all_keys: Vec<PubkeyBytes> = static_keys.iter().map(|pk| pk.to_bytes()).collect();
            if let Some(lookups) = msg.address_table_lookups() {
                if !lookups.is_empty() {
                    let cache = ALT_CACHE.get_or_init(DashMap::new);
                    for lookup in lookups {
                        let alt_pk = lookup.account_key.to_bytes();
                        if let Some(table) = cache.get(&alt_pk) {
                            for &w_idx in &lookup.writable_indexes {
                                all_keys.push(table.get(w_idx as usize).copied().unwrap_or([0u8; 32]));
                            }
                        } else {
                            request_alt_if_missing(alt_pk);
                            for _ in &lookup.writable_indexes {
                                all_keys.push([0u8; 32]);
                            }
                        }
                    }
                    for lookup in lookups {
                        let alt_pk = lookup.account_key.to_bytes();
                        if let Some(table) = cache.get(&alt_pk) {
                            for &r_idx in &lookup.readonly_indexes {
                                all_keys.push(table.get(r_idx as usize).copied().unwrap_or([0u8; 32]));
                            }
                        } else {
                            for _ in &lookup.readonly_indexes {
                                all_keys.push([0u8; 32]);
                            }
                        }
                    }
                }
            }

            let mut instructions = Vec::with_capacity(msg.instructions().len());
            for ix in msg.instructions() {
                let Some(&prog_pk) = all_keys.get(ix.program_id_index as usize) else {
                    continue;
                };
                if prog_pk == [0u8; 32] && (ix.program_id_index as usize) >= static_keys.len() {
                    continue;
                }
                let mut ix_accounts = Vec::with_capacity(ix.accounts.len());
                for &idx in &ix.accounts {
                    let pk = all_keys.get(idx as usize).copied().unwrap_or([0u8; 32]);
                    ix_accounts.push(pk);
                }
                instructions.push(DecodedInstruction {
                    program_id: prog_pk,
                    accounts: ix_accounts,
                    data: ix.data.clone(),
                });
            }
            out.push(DecodedTx {
                slot,
                received_at_us,
                signature,
                signers,
                instructions,
            });
        }
    }
    (out, total_txs)
}
