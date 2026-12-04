// Reverse-engineered E2x1 Pump.fun Copy-Trading Watchlist (17.6h / 3,500-tx audit).
// 6 confirmed Pump.fun traders mirrored at 0-slot / 1-slot via ShredStream / Geyser.
import type { Kol } from '../types';

const emptyStats = () => ({ wins: 0, losses: 0, realizedSol: 0, lastSeenSlot: null });

export const DEFAULT_KOLS: Kol[] = [
  {
    id: 'kol_grozoe2',
    label: 'Grozoe2 (Primary)',
    pubkey: 'Grozoe2Lk9yu7kWPcCMuWEbrnuBYseBExkYAuHPRJUdJ',
    quote: 'SOL',
    triggerMargin: 0.02,
    buySizeSol: 0.5,
    maxCurveReserveSol: 85,
    enabled: true,
    stats: emptyStats(),
  },
  {
    id: 'kol_13beqb',
    label: '13bEQb (HFT Peer)',
    pubkey: '13bEQbWhZsrTmiY9Gg6jbasoyXNq1LxCoysraVcrKK6',
    quote: 'SOL',
    triggerMargin: 0.02,
    buySizeSol: 0.5,
    maxCurveReserveSol: 85,
    enabled: true,
    stats: emptyStats(),
  },
  {
    id: 'kol_3qvum3',
    label: '3qvuM3 (Active Bot)',
    pubkey: '3qvuM3U5UZPVagL1spxmgVgUvzT3h49gyJZyagxRtqKr',
    quote: 'SOL',
    triggerMargin: 0.02,
    buySizeSol: 0.5,
    maxCurveReserveSol: 85,
    enabled: true,
    stats: emptyStats(),
  },
  {
    id: 'kol_7mdrbj',
    label: '7MdrBj (Sniper)',
    pubkey: '7MdrBj8ovS1sEZ7hE6yZdZeCBFWVpm3eixNBA5C8t2LB',
    quote: 'SOL',
    triggerMargin: 0.02,
    buySizeSol: 0.5,
    maxCurveReserveSol: 85,
    enabled: true,
    stats: emptyStats(),
  },
  {
    id: 'kol_4mtts9',
    label: '4mtTS9 (Sniper)',
    pubkey: '4mtTS9jUE6oVrueXqcXjr67pyqxm1uZBBSfMktwg7fWn',
    quote: 'SOL',
    triggerMargin: 0.02,
    buySizeSol: 0.5,
    maxCurveReserveSol: 85,
    enabled: true,
    stats: emptyStats(),
  },
  {
    id: 'kol_7vfeqg',
    label: '7VfEqG (Selective)',
    pubkey: '7VfEqG4HKYucV3vDELzmG1DSwt7yJdmcgWWuRVgYC1wC',
    quote: 'SOL',
    triggerMargin: 0.02,
    buySizeSol: 0.5,
    maxCurveReserveSol: 85,
    enabled: true,
    stats: emptyStats(),
  },
];
