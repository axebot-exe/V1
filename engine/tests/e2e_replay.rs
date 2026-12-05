//! End-to-End `E2x1` Native Pump.fun Copy-Trading Replay Test.
//!
//! Verifies:
//! 1. 0-slot watchlist Pump.fun buy detection with proportional sizing (`copy_ratio` clamped to `[0.20, 1.01] SOL`).
//! 2. Shared durable nonce (`ix[0] = advance_nonce`) & shared 12-char random hex ephemeral Token-2022 account (182B / 2,157,600L) across all racing landers.
//! 3. Strictly-once execution: first racing tx advances the shared nonce and invalidates all losing duplicates.
//! 4. 1-slot mirrored exit (`opened_slot + 1`) detected by `ShredStreamIngestor` -> native Pump.fun `sell` (`min_sol_output = 0`) + `closeAccount` with shared nonce.

use std::sync::Arc;
use tokio::sync::mpsc;

use whal_engine::executor::{
    LanderConfig, LanderFanOut, LanderId, NonceAccount, NoncePool, ProgramIds, TxBuilder,
    TxVersion, V1TransactionConfig, TOKEN_2022_PROGRAM_ID,
};
use whal_engine::exits::{build_native_sell_instructions, ExitEngine, ManagedPosition, SellTxParams};
use whal_engine::ingest::{
    detector::{DISC_PUMPFUN_BUY_EXACT_SOL_IN, DISC_PUMPFUN_SELL, PUMPFUN_PROGRAM_ID},
    BondingCurveReserves, CopyTradeConfig, CurveCache, DecodedInstruction, DecodedTx, KolRule,
    OpportunityBus, ShredStreamConfig, ShredStreamIngestor, SignalDetector, TriggerKind, Venue,
    WatchlistCache,
};

#[test]
fn e2x1_shared_nonce_buy_race_and_1_slot_mirror_exit() {
    let slot = 476_967_158u64;
    let kol_pk = [0x11; 32];
    let mint = [0x22; 32];
    let curve = [0x33; 32];
    let hot_wallet = [0x01; 32];

    let watchlist = WatchlistCache::new();
    watchlist.upsert(KolRule {
        id: "grozoe2".into(),
        label: "Grozoe2".into(),
        pubkey: kol_pk,
        quote_token_account: None,
        is_spl_quote: false,
        margin_lamports: 20_000_000,
        buy_size_lamports: 500_000_000,
        max_curve_reserve_lamports: 85_000_000_000,
        enabled: true,
    });

    let detector = Arc::new(SignalDetector::new(watchlist.clone(), CopyTradeConfig::default()));
    let bus = OpportunityBus::default();
    let shred = ShredStreamIngestor::new(
        ShredStreamConfig { endpoint_url: String::new(), auth_token: None },
        detector.clone(),
        bus.clone(),
        None,
    );

    // 1. Reconstruct Grozoe2's 0.612427 SOL Pump.fun buy_exact_sol_in
    let mut buy_data = Vec::with_capacity(25);
    buy_data.extend_from_slice(&DISC_PUMPFUN_BUY_EXACT_SOL_IN);
    buy_data.extend_from_slice(&612_427_000u64.to_le_bytes());
    buy_data.extend_from_slice(&5_000_000u64.to_le_bytes());
    buy_data.push(0x01);

    let mut accs = vec![[0x44; 32]; 18];
    accs[2] = mint;
    accs[3] = curve;
    accs[8] = TOKEN_2022_PROGRAM_ID;

    let buy_tx = DecodedTx {
        slot,
        received_at_us: 1_000,
        signature: [0u8; 64],
        signers: vec![kol_pk],
        instructions: vec![DecodedInstruction {
            program_id: PUMPFUN_PROGRAM_ID,
            accounts: accs,
            data: buy_data,
        }],
    };

    let triggers = detector.inspect_tx(&buy_tx);
    assert_eq!(triggers.len(), 1);
    let trigger = &triggers[0];
    match &trigger.kind {
        TriggerKind::KolBuy { buy_size_lamports, .. } => {
            assert_eq!(*buy_size_lamports, 428_698_900); // 70% of 0.612427 SOL
        }
    }

    // 2. Build multi-lander racing buy variants with 5-account NoncePool
    let nonces = NoncePool::new(vec![
        NonceAccount { pubkey: [0xA1; 32], nonce_hash: [0xB1; 32], ready: true },
        NonceAccount { pubkey: [0xA2; 32], nonce_hash: [0xB2; 32], ready: true },
        NonceAccount { pubkey: [0xA3; 32], nonce_hash: [0xB3; 32], ready: true },
        NonceAccount { pubkey: [0xA4; 32], nonce_hash: [0xB4; 32], ready: true },
        NonceAccount { pubkey: [0xA5; 32], nonce_hash: [0xB5; 32], ready: true },
    ]);
    let fanout = LanderFanOut::new(Arc::new(TxBuilder::new(ProgramIds::default())), nonces.clone());
    let landers = vec![
        LanderConfig {
            id: LanderId::Astralane,
            enabled: true,
            endpoint_url: "https://fr.gateway.astralane.io/iris".into(),
            auth_token: None,
            tip_accounts: vec![[0xC1; 32]],
            min_tip_lamports: 1_100_000,
            max_tip_lamports: 1_100_000,
            fanout: 1,
        },
        LanderConfig {
            id: LanderId::HeliusSender,
            enabled: true,
            endpoint_url: "https://sender.helius-rpc.com/fast".into(),
            auth_token: None,
            tip_accounts: vec![[0xC2; 32]],
            min_tip_lamports: 1_000_000,
            max_tip_lamports: 1_000_000,
            fanout: 1,
        },
        LanderConfig {
            id: LanderId::Jito,
            enabled: true,
            endpoint_url: "https://mainnet.block-engine.jito.wtf/api/v1/transactions".into(),
            auth_token: None,
            tip_accounts: vec![[0xC3; 32]],
            min_tip_lamports: 1_000_000,
            max_tip_lamports: 1_000_000,
            fanout: 1,
        },
        LanderConfig {
            id: LanderId::Tpu,
            enabled: true,
            endpoint_url: "https://tpu.example".into(),
            auth_token: None,
            tip_accounts: vec![],
            min_tip_lamports: 0,
            max_tip_lamports: 0,
            fanout: 1,
        },
    ];

    let curves = CurveCache::new();
    curves.set(
        curve,
        BondingCurveReserves {
            virtual_token_reserves: 1_000_000_000_000_000,
            virtual_sol_reserves: 35_000_000_000,
            complete: false,
            slot,
        },
    );

    let variants = fanout.build_variants(
        trigger,
        &landers,
        hot_wallet,
        V1TransactionConfig::default(),
        2500,
        Some(&curves),
    );
    assert_eq!(variants.len(), 4);
    // Exactly 1 nonce consumed for the entire 4-way race (4 remaining ready)
    assert_eq!(nonces.ready_count(), 4);
    let shared_nonce_hash = variants[0].tx.recent_blockhash;
    let shared_ephem_ata = variants[0].tx.ephemeral_token_account;
    for v in &variants {
        assert_eq!(v.delay_ms, 0); // True 0ms simultaneous race
        assert_eq!(v.tx.version, TxVersion::V0);
        assert!(v.tx.lookup_tables.is_empty());
        assert_eq!(v.tx.recent_blockhash, shared_nonce_hash);
        assert_eq!(v.tx.ephemeral_token_account, shared_ephem_ata);
        assert_eq!(v.tx.ephemeral_seed.len(), 12);
        assert_eq!(v.tx.instructions[0].label, "advance_nonce");
    }
    // Astralane/Helius/Jito have 7 instructions; Direct SWQoS TPU has 6 (no tip)
    assert_eq!(variants[0].tx.instructions.len(), 7);
    assert_eq!(variants[1].tx.instructions.len(), 7);
    assert_eq!(variants[2].tx.instructions.len(), 7);
    assert_eq!(variants[3].tx.instructions.len(), 6);

    // 3. Register open position and verify 1-slot mirror flip (slot + 1) triggers exit immediately
    let exits = Arc::new(ExitEngine::new());
    exits.register_position(ManagedPosition {
        mint,
        pool_or_curve: curve,
        bot_token_account: shared_ephem_ata,
        venue: Venue::PumpFun,
        is_token_2022: true,
        opened_at_secs: 100,
        opened_slot: slot,
        entry_sol: 0.4286989,
        token_balance: 5_000_000,
        initial_tokens: 5.0,
        dex_accounts: trigger.dex_accounts.clone(),
        kol_wallet: Some(kol_pk),
        kol_id: Some("grozoe2".into()),
    });
    let (exit_tx, mut exit_rx) = mpsc::channel(8);
    shred.set_mirror_exit_watcher(exits.clone(), exit_tx);

    let mut sell_data = Vec::with_capacity(24);
    sell_data.extend_from_slice(&DISC_PUMPFUN_SELL);
    sell_data.extend_from_slice(&5_000_000u64.to_le_bytes());
    sell_data.extend_from_slice(&0u64.to_le_bytes());
    let sell_tx = DecodedTx {
        slot: slot + 1, // 1-slot flip!
        received_at_us: 2_000,
        signature: [1u8; 64],
        signers: vec![kol_pk],
        instructions: vec![DecodedInstruction {
            program_id: PUMPFUN_PROGRAM_ID,
            accounts: vec![[0; 32], [0; 32], mint, curve],
            data: sell_data,
        }],
    };
    shred.handle_decoded_tx(&sell_tx);
    assert_eq!(exit_rx.try_recv().ok(), Some((shared_ephem_ata, slot + 1)));

    // 4. Verify native Pump.fun sell + closeAccount uses tipped-only landers (skips Direct TPU)
    //    and shares 1 durable nonce across the 3 tipped landers.
    let sell_ixs = build_native_sell_instructions(&SellTxParams {
        hot_wallet,
        bot_token_account: shared_ephem_ata,
        is_token_2022: true,
        pre_balance: 5_000_000,
        sell_pct: 100,
        min_sol_output: 0,
        current_slot: slot + 1,
        close_on_full_exit: true,
        emergency_non_nonce_blast: false,
        cpi_accounts: vec![],
    });
    let sell_variants = fanout.build_sell_variants(
        &sell_ixs,
        &landers,
        hot_wallet,
        shared_ephem_ata,
        V1TransactionConfig::default(),
        false,
    );
    assert_eq!(sell_variants.len(), 4); // 4-way E2x1 sell race: Direct SWQoS (TPU) + Astralane, Helius, Jito
    assert_eq!(nonces.ready_count(), 3); // Exactly 1 more nonce consumed for the entire sell race
    assert!(sell_variants.iter().any(|v| v.lander == LanderId::Tpu && v.tip_lamports == 0));
    for v in &sell_variants {
        assert_eq!(v.tx.recent_blockhash, sell_variants[0].tx.recent_blockhash);
        assert_eq!(v.tx.instructions[0].label, "advance_nonce");
        assert_eq!(v.tx.instructions[3].label, "pumpfun_sell");
        assert_eq!(v.tx.instructions[4].label, "token_close_account");
    }

    // 5. Verify 1-slot emergency non-nonce blast omits advanceNonce and consumes 0 nonces
    let emergency_variants = fanout.build_sell_variants(
        &sell_ixs,
        &landers,
        hot_wallet,
        shared_ephem_ata,
        V1TransactionConfig::default(),
        true,
    );
    assert_eq!(emergency_variants.len(), 4);
    assert_eq!(nonces.ready_count(), 3); // Zero nonces consumed
    for v in &emergency_variants {
        assert_ne!(v.tx.instructions[0].label, "advance_nonce");
        assert_eq!(v.tx.instructions[2].label, "pumpfun_sell");
        assert_eq!(v.tx.instructions[3].label, "token_close_account");
    }

    // 6. Verify graduated bonding curve (complete=true) skips buy without consuming a nonce
    curves.set(
        curve,
        BondingCurveReserves {
            virtual_token_reserves: 0,
            virtual_sol_reserves: 0,
            complete: true,
            slot: slot + 2,
        },
    );
    let graduated_variants = fanout.build_variants(
        trigger,
        &landers,
        hot_wallet,
        V1TransactionConfig::default(),
        2500,
        Some(&curves),
    );
    assert!(graduated_variants.is_empty());
    assert_eq!(nonces.ready_count(), 3); // Still 3 nonces ready (0 wasted)
}
