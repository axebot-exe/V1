//! Native Solana v0 Transaction Builder (`E2x1` exact anatomy — 0 ALTs, 0 custom programs).
//!
//! BUY layout (~70.9k–75.5k CU):
//!   ix[0] : SystemProgram::AdvanceNonceAccount (shared across racing variants from 5-nonce pool)
//!   ix[1] : ComputeBudget::SetComputeUnitLimit(100_000)
//!   ix[2] : ComputeBudget::SetComputeUnitPrice(micro_lamports_per_cu)
//!   ix[3] : SystemProgram::CreateAccountWithSeed (12-char random hex seed; 182B/2,157,600L for Token-2022 or 165B/2,039,280L for SPL)
//!   ix[4] : Token-2022 / SPL Token::InitializeAccount3
//!   ix[5] : Pump.fun::buy_exact_sol_in (disc + spendable_sol_in + min_tokens_out + 0x01 track_volume)
//!   ix[6] : SystemProgram::Transfer tip (omitted when tip_lamports == 0)
//!
//! SELL layout (~52.6k–57.1k CU):
//!   ix[0] : SystemProgram::AdvanceNonceAccount (shared across racing variants)
//!   ix[1] : ComputeBudget::SetComputeUnitLimit(100_000)
//!   ix[2] : ComputeBudget::SetComputeUnitPrice(micro_lamports_per_cu)
//!   ix[3] : Pump.fun::sell (disc + exact 100% token balance + min_sol_output = 0)
//!   ix[4] : Token-2022 / SPL Token::CloseAccount (reclaims 0.0021576 SOL rent)
//!   ix[5] : SystemProgram::Transfer tip (omitted when tip_lamports == 0)

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use crate::ingest::detector::PUMPFUN_PROGRAM_ID;
use crate::ingest::{PubkeyBytes, TriggerEvent, TriggerKind};

/// Well-known Solana program IDs.
pub const SYSTEM_PROGRAM_ID: PubkeyBytes = [0u8; 32];
pub const COMPUTE_BUDGET_PROGRAM_ID: PubkeyBytes = [
    0x03, 0x06, 0x46, 0x6f, 0xe5, 0x21, 0x17, 0x32,
    0xff, 0xec, 0xad, 0xba, 0x72, 0xc3, 0x9b, 0xe7,
    0xbc, 0x8c, 0xe5, 0xbb, 0xc5, 0xf7, 0x12, 0x6b,
    0x2c, 0x43, 0x9b, 0x3a, 0x40, 0x00, 0x00, 0x00,
];
pub const SPL_TOKEN_PROGRAM_ID: PubkeyBytes = [
    0x06, 0xdd, 0xf6, 0xe1, 0xd7, 0x65, 0xa1, 0x93,
    0xd9, 0xcb, 0xe1, 0x46, 0xce, 0xeb, 0x79, 0xac,
    0x1c, 0xb4, 0x85, 0xed, 0x5f, 0x5b, 0x37, 0x91,
    0x3a, 0x8c, 0xf5, 0x85, 0x7e, 0xff, 0x00, 0xa9,
];
pub const TOKEN_2022_PROGRAM_ID: PubkeyBytes = [
    0x06, 0xdd, 0xf6, 0xe1, 0xee, 0x75, 0x8f, 0xde,
    0x18, 0x42, 0x5d, 0xbc, 0xe4, 0x6c, 0xcd, 0xda,
    0xb6, 0x1a, 0xfc, 0x4d, 0x83, 0xb9, 0x0d, 0x27,
    0xfe, 0xbd, 0xf9, 0x28, 0xd8, 0xa1, 0x8b, 0xfc,
];
pub const ASSOCIATED_TOKEN_PROGRAM_ID: PubkeyBytes = [
    0x8c, 0x97, 0x25, 0x8f, 0x4e, 0x24, 0x89, 0xf1,
    0xbb, 0x3d, 0x10, 0x29, 0x14, 0x8e, 0x0d, 0x83,
    0x0b, 0x5a, 0x13, 0x99, 0xda, 0xff, 0x10, 0x84,
    0x04, 0x8e, 0x7b, 0xd8, 0xdb, 0xe9, 0xf8, 0x59,
];

/// SysvarRecentBlockhashes (`SysvarRecentB1ockHashes11111111111111111111`).
const SYSVAR_RECENT_BLOCKHASHES: PubkeyBytes = [
    0x06, 0xa7, 0xd5, 0x17, 0x19, 0x2c, 0x56, 0x8e,
    0xe0, 0x8a, 0x84, 0x5f, 0x73, 0xd2, 0x97, 0x88,
    0xcf, 0x03, 0x5c, 0x31, 0x45, 0xb2, 0x1a, 0xb3,
    0x44, 0xd8, 0x06, 0x2e, 0xa9, 0x40, 0x00, 0x00,
];

/// Rent-exempt minimums and account sizes for ephemeral seeded token accounts (`E2x1` spec).
pub const SPL_TOKEN_ACCOUNT_RENT_LAMPORTS: u64 = 2_039_280;
pub const SPL_TOKEN_ACCOUNT_SPACE: u64 = 165;
pub const TOKEN_2022_ACCOUNT_RENT_LAMPORTS: u64 = 2_157_600;
pub const TOKEN_2022_ACCOUNT_SPACE: u64 = 182;

/// Hardcoded CU limit observed on 100% of `E2x1` buy & sell transactions.
pub const DEFAULT_COMPUTE_UNIT_LIMIT: u32 = 100_000;

/// Pump.fun `buy_exact_sol_in` 8-byte Anchor discriminator (`38fc74089edfcd5f`).
pub const DISC_PUMPFUN_BUY_EXACT_SOL_IN: [u8; 8] = [0x38, 0xfc, 0x74, 0x08, 0x9e, 0xdf, 0xcd, 0x5f];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxVersion {
    V0,
    V1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V1TransactionConfig {
    pub compute_unit_limit: u32,
    pub loaded_accounts_data_size_limit: u32,
    pub priority_fee_lamports: u64,
}

impl Default for V1TransactionConfig {
    fn default() -> Self {
        Self {
            compute_unit_limit: DEFAULT_COMPUTE_UNIT_LIMIT,
            loaded_accounts_data_size_limit: 256 * 1024,
            priority_fee_lamports: 100_000, // 1,000,000 microLamports/CU @ 100k CU
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountMetaSpec {
    pub pubkey: PubkeyBytes,
    pub is_signer: bool,
    pub is_writable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstructionSpec {
    pub label: &'static str,
    pub program_id: PubkeyBytes,
    pub accounts: Vec<AccountMetaSpec>,
    pub data: Vec<u8>,
}

/// Native program IDs (zero custom on-chain programs).
#[derive(Debug, Clone)]
pub struct ProgramIds {
    pub pumpfun_program: PubkeyBytes,
}

impl Default for ProgramIds {
    fn default() -> Self {
        Self {
            pumpfun_program: PUMPFUN_PROGRAM_ID,
        }
    }
}

#[derive(Debug, Clone)]
pub struct BuiltTransaction {
    pub version: TxVersion,
    pub v1_config: Option<V1TransactionConfig>,
    pub lookup_tables: Vec<PubkeyBytes>,
    pub recent_blockhash: [u8; 32],
    pub fee_payer: PubkeyBytes,
    pub ephemeral_token_account: PubkeyBytes,
    pub ephemeral_seed: String,
    pub instructions: Vec<InstructionSpec>,
}

#[derive(Debug, Clone)]
pub struct BuildVariantParams {
    pub hot_wallet: PubkeyBytes,
    pub nonce_account: PubkeyBytes,
    pub nonce_hash: [u8; 32],
    pub tip_account: PubkeyBytes,
    pub tip_lamports: u64,
    pub compute_unit_limit: u32,
    pub micro_lamports_per_cu: u64,
    pub is_token_2022_mint: bool,
    /// Shared 12-char random hex seed across all racing variants of the same buy.
    pub ephemeral_seed: String,
    pub min_tokens_out: u64,
}

static SEED_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Generates a random 12-character lowercase hex seed (6 random bytes, e.g. `6396c33d9bcb`)
/// matching `E2x1`'s `createAccountWithSeed` pattern.
pub fn generate_random_ephemeral_seed(mint: &PubkeyBytes, slot: u64) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let seq = SEED_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut h = Sha256::new();
    h.update(mint);
    h.update(slot.to_le_bytes());
    h.update(nanos.to_le_bytes());
    h.update(seq.to_le_bytes());
    let d = h.finalize();
    format!(
        "{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        d[0], d[1], d[2], d[3], d[4], d[5]
    )
}

/// Matches Solana's `Pubkey::create_with_seed(base, seed, owner) = sha256(base || seed || owner)`.
#[inline]
pub fn derive_seeded_pubkey(base: &PubkeyBytes, seed: &str, owner: &PubkeyBytes) -> PubkeyBytes {
    let mut h = Sha256::new();
    h.update(base);
    h.update(seed.as_bytes());
    h.update(owner);
    let digest = h.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// Derives Solana PDA `["user_volume_accumulator", user]` under Pump.fun (`6EF8rrecth...`).
pub fn derive_pumpfun_user_volume_accumulator(user: &PubkeyBytes) -> PubkeyBytes {
    const PDA_MARKER: &[u8] = b"ProgramDerivedAddress";
    for bump in (0u8..=255).rev() {
        let mut h = Sha256::new();
        h.update(b"user_volume_accumulator");
        h.update(user);
        h.update([bump]);
        h.update(PUMPFUN_PROGRAM_ID);
        h.update(PDA_MARKER);
        let digest = h.finalize();
        let mut candidate = [0u8; 32];
        candidate.copy_from_slice(&digest);
        if ed25519_dalek::VerifyingKey::from_bytes(&candidate).is_err() {
            return candidate;
        }
    }
    *user
}

/// Builds Pump.fun bonding-curve instruction account metas from captured `dex_accounts`,
/// substituting `hot_wallet`, `ephemeral_ata`, `token_program`, and our `user_volume_accumulator`.
pub fn build_pumpfun_accounts(
    dex_accounts: &[PubkeyBytes],
    hot_wallet: PubkeyBytes,
    ephemeral_ata: PubkeyBytes,
    token_program: PubkeyBytes,
) -> Vec<AccountMetaSpec> {
    if dex_accounts.is_empty() {
        return Vec::new();
    }
    let user_vol_pda = derive_pumpfun_user_volume_accumulator(&hot_wallet);
    dex_accounts
        .iter()
        .enumerate()
        .map(|(i, &pk)| match i {
            1 | 3 | 4 | 9 | 12 | 17 => AccountMetaSpec { pubkey: pk, is_signer: false, is_writable: true },
            5 => AccountMetaSpec { pubkey: ephemeral_ata, is_signer: false, is_writable: true },
            6 => AccountMetaSpec { pubkey: hot_wallet, is_signer: true, is_writable: true },
            8 => AccountMetaSpec { pubkey: token_program, is_signer: false, is_writable: false },
            13 => AccountMetaSpec { pubkey: user_vol_pda, is_signer: false, is_writable: true },
            _ => AccountMetaSpec { pubkey: pk, is_signer: false, is_writable: false },
        })
        .collect()
}

pub struct TxBuilder {
    pub programs: ProgramIds,
}

impl TxBuilder {
    pub fn new(programs: ProgramIds) -> Self {
        Self { programs }
    }

    pub fn programs(&self) -> &ProgramIds {
        &self.programs
    }

    /// Assembles a pure native Solana v0 Pump.fun BUY transaction (`E2x1` layout, 0 ALTs).
    pub fn build_buy_tx(&self, trigger: &TriggerEvent, p: &BuildVariantParams) -> BuiltTransaction {
        let mut ixs = Vec::with_capacity(7);

        // ix[0]: SystemProgram::AdvanceNonceAccount
        if p.nonce_account != [0u8; 32] {
            ixs.push(InstructionSpec {
                label: "advance_nonce",
                program_id: SYSTEM_PROGRAM_ID,
                accounts: vec![
                    AccountMetaSpec { pubkey: p.nonce_account, is_signer: false, is_writable: true },
                    AccountMetaSpec { pubkey: SYSVAR_RECENT_BLOCKHASHES, is_signer: false, is_writable: false },
                    AccountMetaSpec { pubkey: p.hot_wallet, is_signer: true, is_writable: false },
                ],
                data: 4u32.to_le_bytes().to_vec(),
            });
        }

        // ix[1]: ComputeBudget::SetComputeUnitLimit (100,000 CU)
        let cu_limit = if p.compute_unit_limit > 0 {
            p.compute_unit_limit
        } else {
            DEFAULT_COMPUTE_UNIT_LIMIT
        };
        let mut cu_limit_data = Vec::with_capacity(5);
        cu_limit_data.push(2u8);
        cu_limit_data.extend_from_slice(&cu_limit.to_le_bytes());
        ixs.push(InstructionSpec {
            label: "compute_budget_limit",
            program_id: COMPUTE_BUDGET_PROGRAM_ID,
            accounts: vec![],
            data: cu_limit_data,
        });

        // ix[2]: ComputeBudget::SetComputeUnitPrice (microLamports/CU)
        let mut cu_price_data = Vec::with_capacity(9);
        cu_price_data.push(3u8);
        cu_price_data.extend_from_slice(&p.micro_lamports_per_cu.to_le_bytes());
        ixs.push(InstructionSpec {
            label: "compute_budget_price",
            program_id: COMPUTE_BUDGET_PROGRAM_ID,
            accounts: vec![],
            data: cu_price_data,
        });

        // ix[3]: SystemProgram::CreateAccountWithSeed (12-char random hex seed)
        // Token-2022 requires space=182, rent=2,157,600 lamports; legacy SPL uses space=165, rent=2,039,280.
        let (token_program, space, rent) = if p.is_token_2022_mint {
            (TOKEN_2022_PROGRAM_ID, TOKEN_2022_ACCOUNT_SPACE, TOKEN_2022_ACCOUNT_RENT_LAMPORTS)
        } else {
            (SPL_TOKEN_PROGRAM_ID, SPL_TOKEN_ACCOUNT_SPACE, SPL_TOKEN_ACCOUNT_RENT_LAMPORTS)
        };
        let ephemeral_ata = derive_seeded_pubkey(&p.hot_wallet, &p.ephemeral_seed, &token_program);
        let mut create_seed_data = Vec::with_capacity(4 + 32 + 8 + p.ephemeral_seed.len() + 8 + 8 + 32);
        create_seed_data.extend_from_slice(&3u32.to_le_bytes()); // CreateAccountWithSeed
        create_seed_data.extend_from_slice(&p.hot_wallet);
        create_seed_data.extend_from_slice(&(p.ephemeral_seed.len() as u64).to_le_bytes());
        create_seed_data.extend_from_slice(p.ephemeral_seed.as_bytes());
        create_seed_data.extend_from_slice(&rent.to_le_bytes());
        create_seed_data.extend_from_slice(&space.to_le_bytes());
        create_seed_data.extend_from_slice(&token_program);
        ixs.push(InstructionSpec {
            label: "create_account_with_seed",
            program_id: SYSTEM_PROGRAM_ID,
            accounts: vec![
                AccountMetaSpec { pubkey: p.hot_wallet, is_signer: true, is_writable: true },
                AccountMetaSpec { pubkey: ephemeral_ata, is_signer: false, is_writable: true },
            ],
            data: create_seed_data,
        });

        // ix[4]: Token-2022 / SPL Token::InitializeAccount3
        let mut init_acc3 = Vec::with_capacity(33);
        init_acc3.push(18u8);
        init_acc3.extend_from_slice(&p.hot_wallet);
        ixs.push(InstructionSpec {
            label: "token_initialize_account3",
            program_id: token_program,
            accounts: vec![
                AccountMetaSpec { pubkey: ephemeral_ata, is_signer: false, is_writable: true },
                AccountMetaSpec { pubkey: trigger.mint, is_signer: false, is_writable: false },
            ],
            data: init_acc3,
        });

        // ix[5]: Pump.fun::buy_exact_sol_in (spendable_sol_in, min_tokens_out, track_volume = 0x01)
        let buy_size = match &trigger.kind {
            TriggerKind::KolBuy { buy_size_lamports, .. } => *buy_size_lamports,
        };
        let mut buy_data = Vec::with_capacity(25);
        buy_data.extend_from_slice(&DISC_PUMPFUN_BUY_EXACT_SOL_IN);
        buy_data.extend_from_slice(&buy_size.to_le_bytes());
        buy_data.extend_from_slice(&p.min_tokens_out.max(1).to_le_bytes());
        buy_data.push(0x01); // track_volume = true (exact E2x1 byte signature)

        let pf_accs = build_pumpfun_accounts(
            &trigger.dex_accounts,
            p.hot_wallet,
            ephemeral_ata,
            token_program,
        );
        let native_accs = if pf_accs.is_empty() {
            vec![
                AccountMetaSpec { pubkey: trigger.pool_pda, is_signer: false, is_writable: true },
                AccountMetaSpec { pubkey: p.hot_wallet, is_signer: true, is_writable: true },
                AccountMetaSpec { pubkey: ephemeral_ata, is_signer: false, is_writable: true },
            ]
        } else {
            pf_accs
        };
        ixs.push(InstructionSpec {
            label: "pumpfun_buy_exact_sol_in",
            program_id: self.programs.pumpfun_program,
            accounts: native_accs,
            data: buy_data,
        });

        // ix[6]: SystemProgram::Transfer tip (optional — omitted on direct SWQoS/TPU path)
        if p.tip_lamports > 0 && p.tip_account != [0u8; 32] && p.tip_account != p.hot_wallet {
            let mut tip_data = Vec::with_capacity(12);
            tip_data.extend_from_slice(&2u32.to_le_bytes());
            tip_data.extend_from_slice(&p.tip_lamports.to_le_bytes());
            ixs.push(InstructionSpec {
                label: "lander_tip_transfer",
                program_id: SYSTEM_PROGRAM_ID,
                accounts: vec![
                    AccountMetaSpec { pubkey: p.hot_wallet, is_signer: true, is_writable: true },
                    AccountMetaSpec { pubkey: p.tip_account, is_signer: false, is_writable: true },
                ],
                data: tip_data,
            });
        }

        BuiltTransaction {
            version: TxVersion::V0,
            v1_config: None,
            lookup_tables: vec![],
            recent_blockhash: p.nonce_hash,
            fee_payer: p.hot_wallet,
            ephemeral_token_account: ephemeral_ata,
            ephemeral_seed: p.ephemeral_seed.clone(),
            instructions: ixs,
        }
    }

    /// Assembles a pure native Solana v0 Pump.fun SELL transaction (`E2x1` layout, 0 ALTs).
    #[allow(clippy::too_many_arguments)]
    pub fn build_sell_tx(
        &self,
        sell_ixs: Vec<InstructionSpec>,
        hot_wallet: PubkeyBytes,
        bot_token_account: PubkeyBytes,
        nonce_account: PubkeyBytes,
        nonce_hash: [u8; 32],
        tip_account: PubkeyBytes,
        tip_lamports: u64,
        compute_unit_limit: u32,
        micro_lamports_per_cu: u64,
    ) -> BuiltTransaction {
        let mut ixs = Vec::with_capacity(sell_ixs.len() + 4);

        // ix[0]: SystemProgram::AdvanceNonceAccount (always included when available -> prevents Custom: 3012)
        if nonce_account != [0u8; 32] {
            ixs.push(InstructionSpec {
                label: "advance_nonce",
                program_id: SYSTEM_PROGRAM_ID,
                accounts: vec![
                    AccountMetaSpec { pubkey: nonce_account, is_signer: false, is_writable: true },
                    AccountMetaSpec { pubkey: SYSVAR_RECENT_BLOCKHASHES, is_signer: false, is_writable: false },
                    AccountMetaSpec { pubkey: hot_wallet, is_signer: true, is_writable: false },
                ],
                data: 4u32.to_le_bytes().to_vec(),
            });
        }

        // ix[1]: ComputeBudget::SetComputeUnitLimit (100,000 CU)
        let cu_limit = if compute_unit_limit > 0 {
            compute_unit_limit
        } else {
            DEFAULT_COMPUTE_UNIT_LIMIT
        };
        let mut cu_limit_data = Vec::with_capacity(5);
        cu_limit_data.push(2u8);
        cu_limit_data.extend_from_slice(&cu_limit.to_le_bytes());
        ixs.push(InstructionSpec {
            label: "compute_budget_limit",
            program_id: COMPUTE_BUDGET_PROGRAM_ID,
            accounts: vec![],
            data: cu_limit_data,
        });

        // ix[2]: ComputeBudget::SetComputeUnitPrice
        let mut cu_price_data = Vec::with_capacity(9);
        cu_price_data.push(3u8);
        cu_price_data.extend_from_slice(&micro_lamports_per_cu.to_le_bytes());
        ixs.push(InstructionSpec {
            label: "compute_budget_price",
            program_id: COMPUTE_BUDGET_PROGRAM_ID,
            accounts: vec![],
            data: cu_price_data,
        });

        // ix[3..4]: Pump.fun::sell + Token-2022/SPL::closeAccount
        ixs.extend(sell_ixs);

        // ix[5]: SystemProgram::Transfer tip (optional)
        if tip_lamports > 0 && tip_account != [0u8; 32] && tip_account != hot_wallet {
            let mut tip_data = Vec::with_capacity(12);
            tip_data.extend_from_slice(&2u32.to_le_bytes());
            tip_data.extend_from_slice(&tip_lamports.to_le_bytes());
            ixs.push(InstructionSpec {
                label: "lander_tip_transfer",
                program_id: SYSTEM_PROGRAM_ID,
                accounts: vec![
                    AccountMetaSpec { pubkey: hot_wallet, is_signer: true, is_writable: true },
                    AccountMetaSpec { pubkey: tip_account, is_signer: false, is_writable: true },
                ],
                data: tip_data,
            });
        }

        BuiltTransaction {
            version: TxVersion::V0,
            v1_config: None,
            lookup_tables: vec![],
            recent_blockhash: nonce_hash,
            fee_payer: hot_wallet,
            ephemeral_token_account: bot_token_account,
            ephemeral_seed: String::new(),
            instructions: ixs,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::{compute_opportunity_key, StrategyId, Venue, WSOL_MINT};

    #[test]
    fn e2x1_buy_tx_matches_exact_native_v0_anatomy() {
        let mint = [0x99; 32];
        let trigger = TriggerEvent {
            opportunity_key: compute_opportunity_key(&mint, 476_968_052, StrategyId::KolCopyTrade),
            strategy_id: StrategyId::KolCopyTrade,
            trigger_slot: 476_968_052,
            detected_at_us: 0,
            venue: Venue::PumpFun,
            mint,
            quote_mint: WSOL_MINT,
            pool_pda: [0x88; 32],
            dex_accounts: vec![],
            kind: TriggerKind::KolBuy {
                kol_id: "grozoe2".into(),
                kol_wallet: [0x77; 32],
                estimated_kol_spend: 612_427_000,
                buy_size_lamports: 425_358_522,
                copied_tokens_out: 10_000_000,
            },
        };

        let seed = generate_random_ephemeral_seed(&mint, 476_968_052);
        assert_eq!(seed.len(), 12);

        let builder = TxBuilder::new(ProgramIds::default());
        let tx = builder.build_buy_tx(
            &trigger,
            &BuildVariantParams {
                hot_wallet: [0x01; 32],
                nonce_account: [0x02; 32],
                nonce_hash: [0x03; 32],
                tip_account: [0x04; 32],
                tip_lamports: 1_100_000,
                compute_unit_limit: 100_000,
                micro_lamports_per_cu: 1_000_000,
                is_token_2022_mint: true,
                ephemeral_seed: seed,
                min_tokens_out: 5_000_000,
            },
        );

        let labels: Vec<&str> = tx.instructions.iter().map(|i| i.label).collect();
        assert_eq!(
            labels,
            vec![
                "advance_nonce",
                "compute_budget_limit",
                "compute_budget_price",
                "create_account_with_seed",
                "token_initialize_account3",
                "pumpfun_buy_exact_sol_in",
                "lander_tip_transfer",
            ]
        );
        assert_eq!(tx.version, TxVersion::V0);
        assert!(tx.lookup_tables.is_empty());
        // Verify 25-byte buy_exact_sol_in with trailing 0x01 track_volume
        let buy_ix = &tx.instructions[5];
        assert_eq!(buy_ix.data.len(), 25);
        assert_eq!(&buy_ix.data[0..8], &DISC_PUMPFUN_BUY_EXACT_SOL_IN);
        assert_eq!(buy_ix.data[24], 0x01);
        // Verify Token-2022 space=182 and rent=2,157,600 in createAccountWithSeed
        let create_ix = &tx.instructions[3];
        let seed_len_off = 4 + 32;
        let seed_len = u64::from_le_bytes(create_ix.data[seed_len_off..seed_len_off + 8].try_into().unwrap()) as usize;
        let rent_off = seed_len_off + 8 + seed_len;
        let rent = u64::from_le_bytes(create_ix.data[rent_off..rent_off + 8].try_into().unwrap());
        let space = u64::from_le_bytes(create_ix.data[rent_off + 8..rent_off + 16].try_into().unwrap());
        assert_eq!(rent, 2_157_600);
        assert_eq!(space, 182);
    }

    #[test]
    fn direct_swqos_buy_omits_tip_transfer() {
        let mint = [0x99; 32];
        let trigger = TriggerEvent {
            opportunity_key: compute_opportunity_key(&mint, 476_968_052, StrategyId::KolCopyTrade),
            strategy_id: StrategyId::KolCopyTrade,
            trigger_slot: 476_968_052,
            detected_at_us: 0,
            venue: Venue::PumpFun,
            mint,
            quote_mint: WSOL_MINT,
            pool_pda: [0x88; 32],
            dex_accounts: vec![],
            kind: TriggerKind::KolBuy {
                kol_id: "grozoe2".into(),
                kol_wallet: [0x77; 32],
                estimated_kol_spend: 612_427_000,
                buy_size_lamports: 425_358_522,
                copied_tokens_out: 0,
            },
        };
        let builder = TxBuilder::new(ProgramIds::default());
        let tx = builder.build_buy_tx(
            &trigger,
            &BuildVariantParams {
                hot_wallet: [0x01; 32],
                nonce_account: [0x02; 32],
                nonce_hash: [0x03; 32],
                tip_account: [0u8; 32],
                tip_lamports: 0,
                compute_unit_limit: 100_000,
                micro_lamports_per_cu: 12_000_000,
                is_token_2022_mint: true,
                ephemeral_seed: "6396c33d9bcb".into(),
                min_tokens_out: 1,
            },
        );
        assert_eq!(tx.instructions.len(), 6);
        assert_eq!(tx.instructions.last().unwrap().label, "pumpfun_buy_exact_sol_in");
    }
}
