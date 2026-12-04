// Reverse-engineered E2x1 Pump.fun Copy-Trading Watchlist (from reverse_engineering_report.md).
// Primary & correlated Pump.fun traders mirrored at 0-slot / 1-slot via ShredStream / Geyser.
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
    label: '13bEQb (Peer)',
    pubkey: '13bEQbWhZsrTmiY9Gg6jbasoyXNq1LxCoysraVcrKK6',
    quote: 'SOL',
    triggerMargin: 0.02,
    buySizeSol: 0.5,
    maxCurveReserveSol: 85,
    enabled: true,
    stats: emptyStats(),
  },
  {
    id: 'kol_nnnfv4',
    label: 'nnnFV4 (SellV3 Trigger)',
    pubkey: 'nnnFV4D5oHRRNjntDpyjrCp27ytxiEDWZGMySEFrKti',
    quote: 'SOL',
    triggerMargin: 0.02,
    buySizeSol: 0.5,
    maxCurveReserveSol: 85,
    enabled: true,
    stats: emptyStats(),
  },
  {
    id: 'kol_g3a4ey',
    label: 'G3A4ey (Co-Trigger)',
    pubkey: 'G3A4eyKyhAyAFro3r8LsoPaBprMstUJYeWtjnjsDhcRL',
    quote: 'SOL',
    triggerMargin: 0.02,
    buySizeSol: 0.5,
    maxCurveReserveSol: 85,
    enabled: true,
    stats: emptyStats(),
  },
];
