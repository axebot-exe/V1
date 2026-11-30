'use client';

import { useCallback, useEffect, useState } from 'react';
import type { TerminalState } from '@/lib/types';

export const PAPER_BAL_KEY = 'whal.paperBalanceSol';
export const PAPER_RESET_AT_KEY = 'whal.paperResetAt';
const PAPER_EVENT = 'whal:paper-balance';
const DEFAULT_PAPER_SOL = 10;

function readPaperBalance(): number {
  if (typeof window === 'undefined') return DEFAULT_PAPER_SOL;
  try {
    const raw = localStorage.getItem(PAPER_BAL_KEY);
    if (raw == null) return DEFAULT_PAPER_SOL;
    const n = Number(raw);
    return Number.isFinite(n) && n >= 0 ? n : DEFAULT_PAPER_SOL;
  } catch {
    return DEFAULT_PAPER_SOL;
  }
}

export function readPaperResetAt(): number {
  if (typeof window === 'undefined') return 0;
  try {
    const raw = localStorage.getItem(PAPER_RESET_AT_KEY);
    if (raw == null) return 0;
    const n = Number(raw);
    return Number.isFinite(n) && n > 0 ? n : 0;
  } catch {
    return 0;
  }
}

export function usePaperBalance(): [number, (next: number) => void, number] {
  const [paperStartSol, setPaperStartSol] = useState<number>(DEFAULT_PAPER_SOL);
  const [resetAt, setResetAt] = useState<number>(0);

  useEffect(() => {
    setPaperStartSol(readPaperBalance());
    setResetAt(readPaperResetAt());
    const sync = () => {
      setPaperStartSol(readPaperBalance());
      setResetAt(readPaperResetAt());
    };
    window.addEventListener(PAPER_EVENT, sync);
    window.addEventListener('storage', sync);
    return () => {
      window.removeEventListener(PAPER_EVENT, sync);
      window.removeEventListener('storage', sync);
    };
  }, []);

  const update = useCallback((next: number) => {
    const now = Date.now();
    setPaperStartSol(next);
    setResetAt(now);
    try {
      localStorage.setItem(PAPER_BAL_KEY, String(next));
      localStorage.setItem(PAPER_RESET_AT_KEY, String(now));
      window.dispatchEvent(new Event(PAPER_EVENT));
    } catch { /* ignore */ }
  }, []);

  return [paperStartSol, update, resetAt];
}

/** Computes live Shadow Paper Wallet equity in SOL from starting bankroll + open paper positions + closed paper PnL since last balance reset. */
export function computePaperEquitySol(state: TerminalState, startingSol: number, resetAt = 0): number {
  const paperOpen = state.engine.status === 'SHADOW' ? state.positions.filter((p) => p.id.startsWith('paper_')) : [];
  const openCost = paperOpen.reduce((a, p) => a + p.entrySol, 0);
  const openVal = paperOpen.reduce((a, p) => a + p.tokens * p.price + (p.proceedsSol ?? 0), 0);
  const paperClosed = state.closed.filter((c) => c.id.startsWith('cl_paper_') && c.closedAt >= resetAt);
  const realizedSol = paperClosed.reduce((a, c) => a + (c.proceedsSol - c.entrySol), 0);
  return Math.max(0, startingSol - openCost + openVal + realizedSol);
}
