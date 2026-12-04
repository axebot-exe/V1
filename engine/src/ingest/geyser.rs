//! State Sync feed: Yellowstone Geyser gRPC account & slot subscriber.
//!
//! Continuously tracks at `PROCESSED` commitment:
//! 1. Our hot wallet's ephemeral Token-2022 / SPL token accounts (`memcmp` owner at offset 32)
//!    -> pushes exact raw token balance straight into `BalanceCache` & `ExitEngine` in <10ms
//!    for true 1-slot (~400ms) mirror exits without HTTP RPC polling.
//! 2. Pump.fun bonding-curve accounts (`6EF8rrecth...`) -> populates `CurveCache` in real time
//!    for accurate 20%–38% slippage-buffered `min_tokens_out` on router-wrapped buys.
//! 3. Watched KOL accounts & live mainnet slot progression.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use prost::Message as ProstMessage;
use tokio_stream::wrappers::ReceiverStream;
use tonic::codec::ProstCodec;
use tonic::metadata::MetadataValue;
use tracing::{info, warn};

use super::detector::PUMPFUN_PROGRAM_ID;
use super::state::{BalanceCache, CurveCache, WatchlistCache};
use super::types::{pubkey_to_bs58, PubkeyBytes};
use crate::executor::builder::{SPL_TOKEN_PROGRAM_ID, SYSTEM_PROGRAM_ID, TOKEN_2022_PROGRAM_ID};
use crate::executor::nonce::{parse_nonce_hash_from_account_data, NoncePool};

#[derive(Debug, Clone)]
pub struct GeyserConfig {
    pub grpc_url: String,
    pub x_token: Option<String>,
}

/// Raw account update delivered by Yellowstone Geyser gRPC (`SubscribeUpdateAccount`).
#[derive(Debug, Clone)]
pub struct GeyserAccountUpdate {
    pub slot: u64,
    pub pubkey: PubkeyBytes,
    pub owner: PubkeyBytes,
    pub lamports: u64,
    pub is_spl_token_account: bool,
    pub data: Vec<u8>,
}

// --- Wire-compatible Yellowstone Geyser protobuf subset (no protoc required) ---

#[derive(Clone, PartialEq, ProstMessage)]
struct SubscribeRequestFilterAccountsFilterMemcmp {
    #[prost(uint64, tag = "1")]
    pub offset: u64,
    #[prost(bytes = "vec", tag = "2")]
    pub bytes: Vec<u8>,
}

#[derive(Clone, PartialEq, ProstMessage)]
struct SubscribeRequestFilterAccountsFilter {
    #[prost(message, optional, tag = "1")]
    pub memcmp: Option<SubscribeRequestFilterAccountsFilterMemcmp>,
}

#[derive(Clone, PartialEq, ProstMessage)]
struct SubscribeRequestFilterAccounts {
    #[prost(string, repeated, tag = "2")]
    pub account: Vec<String>,
    #[prost(string, repeated, tag = "3")]
    pub owner: Vec<String>,
    #[prost(message, repeated, tag = "4")]
    pub filters: Vec<SubscribeRequestFilterAccountsFilter>,
}

#[derive(Clone, PartialEq, ProstMessage)]
struct SubscribeRequestFilterSlots {}

#[derive(Clone, PartialEq, ProstMessage)]
struct SubscribeRequest {
    #[prost(map = "string, message", tag = "1")]
    pub accounts: HashMap<String, SubscribeRequestFilterAccounts>,
    #[prost(map = "string, message", tag = "2")]
    pub slots: HashMap<String, SubscribeRequestFilterSlots>,
    /// 0 = PROCESSED, 1 = CONFIRMED, 2 = FINALIZED
    #[prost(int32, optional, tag = "6")]
    pub commitment: Option<i32>,
}

#[derive(Clone, PartialEq, ProstMessage)]
struct SubscribeUpdateAccountInfo {
    #[prost(bytes = "vec", tag = "1")]
    pub pubkey: Vec<u8>,
    #[prost(uint64, tag = "2")]
    pub lamports: u64,
    #[prost(bytes = "vec", tag = "3")]
    pub owner: Vec<u8>,
    #[prost(bytes = "vec", tag = "6")]
    pub data: Vec<u8>,
}

#[derive(Clone, PartialEq, ProstMessage)]
struct SubscribeUpdateAccountMsg {
    #[prost(message, optional, tag = "1")]
    pub account: Option<SubscribeUpdateAccountInfo>,
    #[prost(uint64, tag = "2")]
    pub slot: u64,
}

#[derive(Clone, PartialEq, ProstMessage)]
struct SubscribeUpdateSlotMsg {
    #[prost(uint64, tag = "1")]
    pub slot: u64,
}

#[derive(Clone, PartialEq, ProstMessage)]
struct SubscribeUpdate {
    #[prost(message, optional, tag = "2")]
    pub account: Option<SubscribeUpdateAccountMsg>,
    #[prost(message, optional, tag = "3")]
    pub slot: Option<SubscribeUpdateSlotMsg>,
}

pub struct GeyserStateSync {
    cfg: GeyserConfig,
    balances: BalanceCache,
    curves: CurveCache,
    watchlist: WatchlistCache,
    latest_slot: Arc<AtomicU64>,
    hot_wallet: RwLock<Option<PubkeyBytes>>,
    exit_engine: RwLock<Option<Arc<crate::exits::ExitEngine>>>,
    nonce_pool: RwLock<Option<NoncePool>>,
}

impl GeyserStateSync {
    pub fn new(
        cfg: GeyserConfig,
        balances: BalanceCache,
        curves: CurveCache,
        watchlist: WatchlistCache,
    ) -> Self {
        Self {
            cfg,
            balances,
            curves,
            watchlist,
            latest_slot: Arc::new(AtomicU64::new(0)),
            hot_wallet: RwLock::new(None),
            exit_engine: RwLock::new(None),
            nonce_pool: RwLock::new(None),
        }
    }

    /// Configures hot wallet, `ExitEngine`, and `NoncePool` so Geyser pushes ephemeral token balances
    /// AND advanced durable nonce blockhashes at `PROCESSED` commitment (~400ms / 1-slot re-arming).
    pub fn attach_hot_wallet_tracker(
        &self,
        hot_wallet: PubkeyBytes,
        exits: Arc<crate::exits::ExitEngine>,
        nonces: NoncePool,
    ) {
        if hot_wallet != [0u8; 32] {
            if let Ok(mut g) = self.hot_wallet.write() {
                *g = Some(hot_wallet);
            }
        }
        if let Ok(mut g) = self.exit_engine.write() {
            *g = Some(exits);
        }
        if let Ok(mut g) = self.nonce_pool.write() {
            *g = Some(nonces);
        }
    }

    pub fn latest_slot(&self) -> u64 {
        self.latest_slot.load(Ordering::Relaxed)
    }

    /// Applies an incoming Geyser account update into `BalanceCache`, `CurveCache`, `ExitEngine`, and `NoncePool`.
    #[inline]
    pub fn apply_account_update(&self, update: &GeyserAccountUpdate) {
        self.latest_slot.fetch_max(update.slot, Ordering::Relaxed);
        if update.owner == PUMPFUN_PROGRAM_ID {
            self.curves
                .update_from_pumpfun_data(update.pubkey, &update.data, update.slot);
        } else if update.owner == SYSTEM_PROGRAM_ID && update.data.len() == 80 {
            if let Some(hash) = parse_nonce_hash_from_account_data(&update.data) {
                if let Ok(g) = self.nonce_pool.read() {
                    if let Some(pool) = g.as_ref() {
                        pool.update_hash(&update.pubkey, hash);
                    }
                }
            }
        } else if update.is_spl_token_account {
            if let Some(amount) = self.balances.update_from_spl_data(update.pubkey, &update.data) {
                if let Ok(g) = self.exit_engine.read() {
                    if let Some(exits) = g.as_ref() {
                        exits.set_token_balance_by_ata(&update.pubkey, amount);
                    }
                }
            }
        } else {
            self.balances.set(update.pubkey, update.lamports);
        }
    }

    pub fn subscription_accounts(&self) -> Vec<PubkeyBytes> {
        self.watchlist.watched_accounts()
    }

    /// Spawns the live Yellowstone Geyser gRPC `/geyser.Geyser/Subscribe` loop with automatic reconnects.
    pub fn spawn_live(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            if self.cfg.grpc_url.trim().is_empty() {
                warn!("Geyser gRPC URL empty; live Geyser sync disabled");
                return;
            }
            let mut backoff_ms = 500u64;
            loop {
                match self.connect_endpoint().await {
                    Ok(channel) => {
                        backoff_ms = 500;
                        if let Err(e) = self.stream_updates(channel).await {
                            warn!(error = %e, "Yellowstone Geyser stream ended; reconnecting");
                        }
                    }
                    Err(e) => {
                        warn!(error = %e, backoff_ms, "Invalid Geyser endpoint; backing off");
                    }
                }
                tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                backoff_ms = (backoff_ms * 2).min(10_000);
            }
        })
    }

    async fn stream_updates(&self, channel: tonic::transport::Channel) -> Result<(), String> {
        let mut grpc = tonic::client::Grpc::new(channel);
        grpc.ready().await.map_err(|e| format!("grpc ready: {e}"))?;

        let codec: ProstCodec<SubscribeRequest, SubscribeUpdate> = ProstCodec::default();
        let path = tonic::codegen::http::uri::PathAndQuery::from_static("/geyser.Geyser/Subscribe");

        let (tx, rx) = tokio::sync::mpsc::channel::<SubscribeRequest>(8);
        let watched: Vec<String> = self
            .subscription_accounts()
            .iter()
            .map(pubkey_to_bs58)
            .collect();

        let mut accounts = HashMap::new();
        if !watched.is_empty() {
            accounts.insert(
                "whal_kols".to_string(),
                SubscribeRequestFilterAccounts {
                    account: watched,
                    owner: vec![],
                    filters: vec![],
                },
            );
        }

        // Subscribe to all SPL & Token-2022 accounts owned by our hot wallet (offset 32 = Token Account owner)
        // AND all 80-byte SystemProgram durable nonce accounts authorized by our hot wallet (offset 8 = authority)
        // so ephemeral token balances & advanced durable nonce hashes arrive at PROCESSED commitment (~400ms)!
        if let Some(hw) = self.hot_wallet.read().ok().and_then(|g| *g) {
            accounts.insert(
                "whal_hot_wallet_tokens".to_string(),
                SubscribeRequestFilterAccounts {
                    account: vec![],
                    owner: vec![
                        pubkey_to_bs58(&TOKEN_2022_PROGRAM_ID),
                        pubkey_to_bs58(&SPL_TOKEN_PROGRAM_ID),
                    ],
                    filters: vec![SubscribeRequestFilterAccountsFilter {
                        memcmp: Some(SubscribeRequestFilterAccountsFilterMemcmp {
                            offset: 32,
                            bytes: hw.to_vec(),
                        }),
                    }],
                },
            );
            accounts.insert(
                "whal_hot_wallet_nonces".to_string(),
                SubscribeRequestFilterAccounts {
                    account: vec![],
                    owner: vec![pubkey_to_bs58(&SYSTEM_PROGRAM_ID)],
                    filters: vec![SubscribeRequestFilterAccountsFilter {
                        memcmp: Some(SubscribeRequestFilterAccountsFilterMemcmp {
                            offset: 8,
                            bytes: hw.to_vec(),
                        }),
                    }],
                },
            );
        }

        // Subscribe to Pump.fun bonding-curve accounts (disc = 17b7f83760d8ac60 at offset 0)
        // for live CurveCache reserves -> accurate 20%–38% slippage min_tokens_out on router buys!
        accounts.insert(
            "whal_pumpfun_curves".to_string(),
            SubscribeRequestFilterAccounts {
                account: vec![],
                owner: vec![pubkey_to_bs58(&PUMPFUN_PROGRAM_ID)],
                filters: vec![SubscribeRequestFilterAccountsFilter {
                    memcmp: Some(SubscribeRequestFilterAccountsFilterMemcmp {
                        offset: 0,
                        bytes: vec![0x17, 0xb7, 0xf8, 0x37, 0x60, 0xd8, 0xac, 0x60],
                    }),
                }],
            },
        );

        let mut slots = HashMap::new();
        slots.insert("whal_slots".to_string(), SubscribeRequestFilterSlots {});

        let _ = tx
            .send(SubscribeRequest {
                accounts,
                slots,
                commitment: Some(0), // PROCESSED
            })
            .await;

        let mut req = tonic::Request::new(ReceiverStream::new(rx));
        if let Some(tok) = &self.cfg.x_token {
            if let Ok(val) = MetadataValue::try_from(tok.as_str()) {
                req.metadata_mut().insert("x-token", val);
            }
        }

        let mut stream = grpc
            .streaming(req, path, codec)
            .await
            .map_err(|e| format!("Geyser Subscribe failed: {e}"))?
            .into_inner();

        info!(endpoint = %self.cfg.grpc_url, "Subscribed to Yellowstone Geyser gRPC (tokens + curves + slots)");
        while let Some(update) = stream.message().await.map_err(|e| e.to_string())? {
            if let Some(slot_msg) = update.slot {
                self.latest_slot.fetch_max(slot_msg.slot, Ordering::Relaxed);
            }
            if let Some(acc_msg) = update.account {
                if let Some(info) = acc_msg.account {
                    if info.pubkey.len() == 32 && info.owner.len() == 32 {
                        let mut pubkey = [0u8; 32];
                        pubkey.copy_from_slice(&info.pubkey);
                        let mut owner = [0u8; 32];
                        owner.copy_from_slice(&info.owner);
                        let is_spl =
                            owner == SPL_TOKEN_PROGRAM_ID || owner == TOKEN_2022_PROGRAM_ID;
                        self.apply_account_update(&GeyserAccountUpdate {
                            slot: acc_msg.slot,
                            pubkey,
                            owner,
                            lamports: info.lamports,
                            is_spl_token_account: is_spl,
                            data: info.data,
                        });
                    }
                }
            }
        }
        Ok(())
    }

    pub async fn connect_endpoint(&self) -> Result<tonic::transport::Channel, tonic::transport::Error> {
        let mut backoff_ms = 500u64;
        loop {
            match tonic::transport::Endpoint::from_shared(self.cfg.grpc_url.clone()) {
                Ok(ep) => match ep.tcp_nodelay(true).connect().await {
                    Ok(ch) => {
                        info!(
                            endpoint = %self.cfg.grpc_url,
                            watched = self.watchlist.watched_accounts().len(),
                            "Connected to Yellowstone Geyser gRPC"
                        );
                        return Ok(ch);
                    }
                    Err(e) => {
                        warn!(error = %e, backoff_ms, "Geyser gRPC connect failed; retrying");
                    }
                },
                Err(e) => return Err(e),
            }
            tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
            backoff_ms = (backoff_ms * 2).min(10_000);
        }
    }
}
