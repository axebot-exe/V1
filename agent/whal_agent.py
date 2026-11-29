#!/usr/bin/env python3
"""
WHAL Bot 24/7 VPS Watchdog & Guardrailed SHADOW Auto-Tuner (whal-agent.service)

Design principles:
- Zero external dependencies (Python 3 stdlib only).
- Runs in a separate OS process on the Amsterdam VPS (0.0 ms latency impact on whal-engine).
- NEVER modifies any config or KOL when engine.status != 'SHADOW' (strictly read-only watchdog in RUNNING/PAUSED).
- NEVER switches SHADOW -> RUNNING or touches private keys or code.
- Pure statistical math ($0/mo, deterministic A/B evaluation + automatic rollback on worse expectancy).
"""

from __future__ import annotations

import copy
import json
import os
import subprocess
import sys
import time
import urllib.error
import urllib.request
from collections import defaultdict
from pathlib import Path
from typing import Any

API_BASE = os.environ.get("WHAL_API_BASE", "https://whal-bot-production-8a570a10.up.railway.app").rstrip("/")
OPERATOR_TOKEN = os.environ.get("WHAL_OPERATOR_TOKEN", "").strip()
STATE_PATH = Path(os.environ.get("WHAL_AGENT_STATE", "/opt/whal-bot/agent/state.json"))
POLL_SECS = int(os.environ.get("WHAL_AGENT_POLL_SECS", "60"))
EXPERIMENT_TRADES = int(os.environ.get("WHAL_AGENT_EXP_TRADES", "25"))
BASELINE_TRADES = int(os.environ.get("WHAL_AGENT_BASELINE_TRADES", "25"))
COOLDOWN_SECS = int(os.environ.get("WHAL_AGENT_COOLDOWN_SECS", "7200"))  # 2h cooldown after rollback
RESTART_COOLDOWN_SECS = 180

# Hard safety guardrails for SHADOW auto-tuning
MIN_SL_PCT, MAX_SL_PCT = 10.0, 20.0
MIN_TP_PCT, MAX_TP_PCT = 15, 35
MIN_BUY_SOL, MAX_BUY_SOL = 0.06, 0.15


def log(msg: str) -> None:
    ts = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
    print(f"[{ts}] [whal-agent] {msg}", flush=True)


def load_state() -> dict[str, Any]:
    if STATE_PATH.exists():
        try:
            return json.loads(STATE_PATH.read_text(encoding="utf-8"))
        except Exception as e:
            log(f"WARN: failed to load state.json ({e}); starting fresh")
    return {
        "startedAt": int(time.time() * 1000),
        "baseline": None,
        "activeExperiment": None,
        "cooldowns": {},
        "history": [],
        "restarts": {},
    }


def save_state(state: dict[str, Any]) -> None:
    STATE_PATH.parent.mkdir(parents=True, exist_ok=True)
    tmp = STATE_PATH.with_suffix(".json.tmp")
    tmp.write_text(json.dumps(state, indent=2), encoding="utf-8")
    tmp.replace(STATE_PATH)


class ApiClient:
    def __init__(self, base: str, operator_token: str) -> None:
        self.base = base
        self.operator_token = operator_token
        self.jwt: str | None = None
        self.jwt_at: float = 0.0

    def _login(self) -> str:
        req = urllib.request.Request(
            f"{self.base}/api/auth/login",
            data=json.dumps({"token": self.operator_token}).encode("utf-8"),
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        with urllib.request.urlopen(req, timeout=15) as r:
            data = json.loads(r.read().decode("utf-8"))
        self.jwt = data["token"]
        self.jwt_at = time.time()
        return self.jwt

    def _token(self) -> str:
        if not self.jwt or (time.time() - self.jwt_at) > 1800:
            return self._login()
        return self.jwt

    def request(self, method: str, path: str, body: dict[str, Any] | None = None) -> Any:
        for attempt in range(2):
            tok = self._token()
            headers = {"Authorization": f"Bearer {tok}"}
            data = None
            if body is not None:
                headers["Content-Type"] = "application/json"
                data = json.dumps(body).encode("utf-8")
            req = urllib.request.Request(f"{self.base}{path}", data=data, headers=headers, method=method)
            try:
                with urllib.request.urlopen(req, timeout=20) as r:
                    raw = r.read().decode("utf-8")
                    return json.loads(raw) if raw.strip() else {}
            except urllib.error.HTTPError as e:
                if e.code == 401 and attempt == 0:
                    self.jwt = None
                    continue
                detail = e.read().decode("utf-8", errors="replace")[:300]
                raise RuntimeError(f"HTTP {e.code} {method} {path}: {detail}") from e


def check_services_health(state: dict[str, Any]) -> dict[str, str]:
    statuses: dict[str, str] = {}
    now = time.time()
    for svc in ("whal-engine", "localshred-proxy"):
        try:
            r = subprocess.run(["systemctl", "is-active", svc], capture_output=True, text=True, timeout=5)
            st = (r.stdout or "").strip() or "unknown"
        except Exception as e:
            st = f"err:{e}"
        statuses[svc] = st
        if st != "active":
            last_restart = float(state.get("restarts", {}).get(svc, 0))
            if now - last_restart >= RESTART_COOLDOWN_SECS:
                log(f"WATCHDOG: {svc} is '{st}' -> restarting via systemctl")
                try:
                    subprocess.run(["systemctl", "restart", svc], timeout=15, check=False)
                    state.setdefault("restarts", {})[svc] = now
                    state["history"] = ([{
                        "ts": int(now * 1000),
                        "kind": "WATCHDOG_RESTART",
                        "summary": f"Auto-restarted {svc} (was {st})",
                    }] + state.get("history", []))[:50]
                except Exception as e:
                    log(f"WATCHDOG ERROR restarting {svc}: {e}")
    return statuses


def compute_metrics(trades: list[dict[str, Any]]) -> dict[str, Any]:
    n = len(trades)
    if n == 0:
        return {
            "trades": 0, "wins": 0, "losses": 0, "winRatePct": 0.0,
            "netSol": 0.0, "expectancySol": 0.0, "profitFactor": 0.0,
            "byMode": {}, "byReason": {}, "byKol": {},
        }
    wins = 0
    net_sol = 0.0
    gross_win = 0.0
    gross_loss = 0.0
    by_mode: dict[str, dict[str, Any]] = defaultdict(lambda: {"trades": 0, "wins": 0, "netSol": 0.0})
    by_reason: dict[str, dict[str, Any]] = defaultdict(lambda: {"trades": 0, "wins": 0, "netSol": 0.0})
    by_kol: dict[str, dict[str, Any]] = defaultdict(lambda: {"trades": 0, "wins": 0, "netSol": 0.0})

    for t in trades:
        ent = float(t.get("entrySol") or 0.0)
        proc = float(t.get("proceedsSol") or 0.0)
        pnl = proc - ent
        w = 1 if pnl > 0 else 0
        wins += w
        net_sol += pnl
        if pnl > 0:
            gross_win += pnl
        else:
            gross_loss += abs(pnl)

        kid = t.get("kolId")
        if kid == "creator_buyback":
            mode = "mode_c"
        elif kid:
            mode = "mode_a"
            by_kol[kid]["trades"] += 1
            by_kol[kid]["wins"] += w
            by_kol[kid]["netSol"] = round(by_kol[kid]["netSol"] + pnl, 6)
        else:
            mode = "mode_b"
        by_mode[mode]["trades"] += 1
        by_mode[mode]["wins"] += w
        by_mode[mode]["netSol"] = round(by_mode[mode]["netSol"] + pnl, 6)

        rsn = str(t.get("exitReason") or "unknown")
        by_reason[rsn]["trades"] += 1
        by_reason[rsn]["wins"] += w
        by_reason[rsn]["netSol"] = round(by_reason[rsn]["netSol"] + pnl, 6)

    pf = round(gross_win / gross_loss, 2) if gross_loss > 0 else (99.0 if gross_win > 0 else 0.0)
    return {
        "trades": n,
        "wins": wins,
        "losses": n - wins,
        "winRatePct": round(wins * 100.0 / n, 1),
        "netSol": round(net_sol, 5),
        "expectancySol": round(net_sol / n, 6),
        "profitFactor": pf,
        "byMode": dict(by_mode),
        "byReason": dict(by_reason),
        "byKol": dict(by_kol),
    }


def trades_since(closed_paper: list[dict[str, Any]], marker_id: str | None, since_ts_ms: int) -> list[dict[str, Any]]:
    out: list[dict[str, Any]] = []
    for c in closed_paper:
        if marker_id and c.get("id") == marker_id:
            break
        if int(c.get("closedAt") or 0) < since_ts_ms:
            break
        out.append(c)
    return out


def on_cooldown(state: dict[str, Any], knob: str) -> bool:
    until = float(state.get("cooldowns", {}).get(knob, 0))
    return time.time() < until


def set_cooldown(state: dict[str, Any], knob: str) -> None:
    state.setdefault("cooldowns", {})[knob] = time.time() + COOLDOWN_SECS


def propose_experiment(
    state: dict[str, Any],
    cfg: dict[str, Any],
    kols: list[dict[str, Any]],
    metrics: dict[str, Any],
) -> dict[str, Any] | None:
    by_reason = metrics["byReason"]
    by_mode = metrics["byMode"]
    by_kol = metrics["byKol"]

    # 1. Curve floor bleed (0% WR on >= 3 Liquidity floor losses)
    liq = by_reason.get("Liquidity floor", {})
    if (
        cfg.get("exits", {}).get("curve_floor", {}).get("enabled") is True
        and liq.get("trades", 0) >= 3
        and liq.get("wins", 0) == 0
        and not on_cooldown(state, "curve_floor")
    ):
        new_cfg = copy.deepcopy(cfg)
        new_cfg["exits"]["curve_floor"]["enabled"] = False
        return {
            "knob": "curve_floor",
            "kind": "config",
            "summary": f"Disable curve_floor (was 0% WR across {liq['trades']} trades, {liq['netSol']:+.4f} SOL)",
            "newConfig": new_cfg,
            "prevConfig": copy.deepcopy(cfg),
        }

    # 2. Mode C (creator_buyback) persistent bleed
    mc = by_mode.get("mode_c", {})
    if (
        cfg.get("strategy", {}).get("modes", {}).get("creator_buyback") is True
        and mc.get("trades", 0) >= 15
        and mc.get("netSol", 0.0) < -0.05
        and (mc.get("wins", 0) / max(mc.get("trades", 1), 1)) < 0.25
        and not on_cooldown(state, "creator_buyback")
    ):
        new_cfg = copy.deepcopy(cfg)
        new_cfg["strategy"]["modes"]["creator_buyback"] = False
        return {
            "knob": "creator_buyback",
            "kind": "config",
            "summary": f"Pause Mode C creator_buyback ({mc['trades']} trades, {mc['netSol']:+.4f} SOL)",
            "newConfig": new_cfg,
            "prevConfig": copy.deepcopy(cfg),
        }

    # 3. Underperforming individual KOL (>= 15 trades, < 20% WR, < -0.05 SOL)
    enabled_kols = [k for k in kols if k.get("enabled")]
    for k in enabled_kols:
        kid = k["id"]
        ks = by_kol.get(kid, {})
        knob = f"kol:{kid}"
        if (
            ks.get("trades", 0) >= 15
            and ks.get("netSol", 0.0) < -0.05
            and (ks.get("wins", 0) / max(ks.get("trades", 1), 1)) < 0.20
            and not on_cooldown(state, knob)
        ):
            return {
                "knob": knob,
                "kind": "kol",
                "kolId": kid,
                "kolLabel": k.get("label", kid),
                "patch": {"enabled": False},
                "prevPatch": {"enabled": True},
                "summary": f"Disable underperforming KOL {k.get('label', kid)} ({ks['trades']} trades, {ks['netSol']:+.4f} SOL)",
            }

    # 4. Sizing guardrail if Dev-Dump losses dominate (>40% of losses) and default_buy_sol > 0.10
    dev_dump_net = sum(
        v.get("netSol", 0.0) for r, v in by_reason.items() if "Dev dump" in r
    )
    cur_buy = float(cfg.get("strategy", {}).get("default_buy_sol", 0.1))
    if (
        metrics["netSol"] < 0
        and dev_dump_net < metrics["netSol"] * 0.40
        and cur_buy > 0.10
        and not on_cooldown(state, "default_buy_sol")
    ):
        next_buy = round(max(MIN_BUY_SOL, cur_buy - 0.02), 3)
        if next_buy != cur_buy:
            new_cfg = copy.deepcopy(cfg)
            new_cfg["strategy"]["default_buy_sol"] = next_buy
            return {
                "knob": "default_buy_sol",
                "kind": "config",
                "summary": f"Step down default_buy_sol {cur_buy} -> {next_buy} SOL (Dev-dump drag {dev_dump_net:+.4f} SOL)",
                "newConfig": new_cfg,
                "prevConfig": copy.deepcopy(cfg),
            }

    # 5. Stop-loss tuning within [10%, 20%]
    cur_sl = float(cfg.get("exits", {}).get("stop_loss_pct", 14.0))
    sl_losses = sum(v.get("trades", 0) for r, v in by_reason.items() if "Stop-loss" in r)
    if (
        metrics["losses"] >= 10
        and (sl_losses / metrics["losses"]) > 0.35
        and cur_sl < MAX_SL_PCT
        and not on_cooldown(state, "stop_loss_pct")
    ):
        next_sl = min(MAX_SL_PCT, round(cur_sl + 2.0, 1))
        new_cfg = copy.deepcopy(cfg)
        new_cfg["exits"]["stop_loss_pct"] = next_sl
        return {
            "knob": "stop_loss_pct",
            "kind": "config",
            "summary": f"Widen stop_loss_pct {cur_sl}% -> {next_sl}% ({sl_losses}/{metrics['losses']} losses were hard SL)",
            "newConfig": new_cfg,
            "prevConfig": copy.deepcopy(cfg),
        }

    # 6. Instant TP1 tuning within [15%, 35%] if Time-stop (45s) dominates losses
    cur_tp = int(cfg.get("exits", {}).get("instant_tp_pct", 25))
    ts_losses = sum(v.get("trades", 0) for r, v in by_reason.items() if "Time-stop" in r)
    if (
        metrics["losses"] >= 10
        and (ts_losses / metrics["losses"]) > 0.30
        and cur_tp > MIN_TP_PCT
        and not on_cooldown(state, "instant_tp_pct")
    ):
        next_tp = max(MIN_TP_PCT, cur_tp - 5)
        new_cfg = copy.deepcopy(cfg)
        new_cfg["exits"]["instant_tp_pct"] = next_tp
        return {
            "knob": "instant_tp_pct",
            "kind": "config",
            "summary": f"Lower instant_tp_pct {cur_tp}% -> {next_tp}% ({ts_losses}/{metrics['losses']} losses hit 45s time-stop)",
            "newConfig": new_cfg,
            "prevConfig": copy.deepcopy(cfg),
        }

    return None


def apply_change(api: ApiClient, base_version: int, proposal: dict[str, Any]) -> int:
    if proposal["kind"] == "config":
        res = api.request("PUT", "/api/config", {"baseVersion": base_version, "config": proposal["newConfig"]})
        return int(res.get("version", base_version + 1))
    if proposal["kind"] == "kol":
        api.request("PATCH", f"/api/kols/{proposal['kolId']}", proposal["patch"])
        return base_version
    return base_version


def rollback_change(api: ApiClient, base_version: int, exp: dict[str, Any]) -> int:
    if exp["kind"] == "config":
        res = api.request("PUT", "/api/config", {"baseVersion": base_version, "config": exp["prevConfig"]})
        return int(res.get("version", base_version + 1))
    if exp["kind"] == "kol":
        api.request("PATCH", f"/api/kols/{exp['kolId']}", exp["prevPatch"])
        return base_version
    return base_version


def report_status(api: ApiClient, payload: dict[str, Any]) -> None:
    try:
        api.request("POST", "/api/observer/agent", payload)
    except Exception as e:
        log(f"WARN: failed to post agent status to /api/observer/agent ({e})")


def run_cycle(api: ApiClient, state: dict[str, Any]) -> None:
    svc_health = check_services_health(state)
    st = api.request("GET", "/api/state")
    engine_status = st.get("engine", {}).get("status", "UNKNOWN")
    engine_source = st.get("engineSource", "unknown")
    cfg_state = st.get("config", {})
    cfg_ver = int(cfg_state.get("version", 0))
    cfg = cfg_state.get("config", {})
    kols = st.get("kols", [])
    closed_all = st.get("closed", [])
    closed_paper = [c for c in closed_all if str(c.get("id", "")).startswith("cl_paper_")]
    latest_paper_id = closed_paper[0]["id"] if closed_paper else None

    recent_25 = compute_metrics(closed_paper[:25])
    mode_label = "AUTO_TUNER" if (engine_status == "SHADOW" and engine_source == "bridge") else "READ_ONLY_WATCHDOG"

    if mode_label != "AUTO_TUNER":
        log(
            f"Mode={mode_label} (engine={engine_status}, source={engine_source}) | "
            f"services={svc_health} | last25 WR={recent_25['winRatePct']}% net={recent_25['netSol']:+.4f} SOL"
        )
    else:
        exp = state.get("activeExperiment")
        if exp is not None:
            exp_trades = trades_since(closed_paper, exp.get("startClosedId"), int(exp.get("startedAt", 0)))
            exp_m = compute_metrics(exp_trades)
            if exp_m["trades"] >= EXPERIMENT_TRADES:
                base_exp = float(exp.get("baselineExpectancySol", 0.0))
                if exp_m["expectancySol"] >= base_exp - 0.0002:
                    verdict = "KEEP"
                    log(
                        f"EXPERIMENT KEEP [{exp['knob']}]: {exp['summary']} | "
                        f"exp={exp_m['expectancySol']:+.5f} vs base={base_exp:+.5f} SOL "
                        f"(WR={exp_m['winRatePct']}%, net={exp_m['netSol']:+.4f} SOL over {exp_m['trades']} trades)"
                    )
                    state["baseline"] = {
                        "configVersion": cfg_ver,
                        "markerId": latest_paper_id,
                        "startedAt": int(time.time() * 1000),
                        "metrics": exp_m,
                    }
                else:
                    verdict = "ROLLBACK"
                    log(
                        f"EXPERIMENT ROLLBACK [{exp['knob']}]: {exp['summary']} | "
                        f"exp={exp_m['expectancySol']:+.5f} < base={base_exp:+.5f} SOL "
                        f"(WR={exp_m['winRatePct']}%, net={exp_m['netSol']:+.4f} SOL)"
                    )
                    cfg_ver = rollback_change(api, cfg_ver, exp)
                    set_cooldown(state, exp["knob"])
                    state["baseline"] = {
                        "configVersion": cfg_ver,
                        "markerId": latest_paper_id,
                        "startedAt": int(time.time() * 1000),
                        "metrics": recent_25,
                    }
                state["history"] = ([{
                    "ts": int(time.time() * 1000),
                    "kind": verdict,
                    "knob": exp["knob"],
                    "summary": exp["summary"],
                    "baselineExpectancySol": base_exp,
                    "experimentExpectancySol": exp_m["expectancySol"],
                    "experimentNetSol": exp_m["netSol"],
                    "experimentWinRatePct": exp_m["winRatePct"],
                    "trades": exp_m["trades"],
                }] + state.get("history", []))[:50]
                state["activeExperiment"] = None
            else:
                log(
                    f"Experiment in progress [{exp['knob']}]: {exp_m['trades']}/{EXPERIMENT_TRADES} trades | "
                    f"WR={exp_m['winRatePct']}% net={exp_m['netSol']:+.4f} SOL (base exp={exp['baselineExpectancySol']:+.5f})"
                )
        else:
            # Initialize or evaluate baseline window
            base = state.get("baseline")
            if base is None or int(base.get("configVersion", -1)) != cfg_ver:
                state["baseline"] = {
                    "configVersion": cfg_ver,
                    "markerId": latest_paper_id,
                    "startedAt": int(time.time() * 1000),
                    "metrics": recent_25,
                }
                log(f"Anchored new SHADOW baseline at config v{cfg_ver} (awaiting {BASELINE_TRADES} trades)")
            else:
                base_trades = trades_since(closed_paper, base.get("markerId"), int(base.get("startedAt", 0)))
                base_m = compute_metrics(base_trades)
                state["baseline"]["metrics"] = base_m
                if base_m["trades"] >= BASELINE_TRADES:
                    proposal = propose_experiment(state, cfg, kols, base_m)
                    if proposal:
                        new_ver = apply_change(api, cfg_ver, proposal)
                        state["activeExperiment"] = {
                            **proposal,
                            "startedAt": int(time.time() * 1000),
                            "startClosedId": latest_paper_id,
                            "configVersion": new_ver,
                            "baselineExpectancySol": base_m["expectancySol"],
                            "tradesNeeded": EXPERIMENT_TRADES,
                        }
                        log(
                            f"STARTED EXPERIMENT [{proposal['knob']}] (v{cfg_ver} -> v{new_ver}): "
                            f"{proposal['summary']} | baseline exp={base_m['expectancySol']:+.5f} SOL ({base_m['trades']} trades)"
                        )
                    else:
                        log(
                            f"Baseline healthy / no guardrail triggers at v{cfg_ver}: "
                            f"{base_m['trades']} trades, WR={base_m['winRatePct']}%, net={base_m['netSol']:+.4f} SOL"
                        )
                else:
                    log(
                        f"Collecting baseline at v{cfg_ver}: {base_m['trades']}/{BASELINE_TRADES} trades | "
                        f"WR={base_m['winRatePct']}% net={base_m['netSol']:+.4f} SOL"
                    )

    save_state(state)

    exp_summary = None
    if state.get("activeExperiment"):
        e = state["activeExperiment"]
        et = trades_since(closed_paper, e.get("startClosedId"), int(e.get("startedAt", 0)))
        em = compute_metrics(et)
        exp_summary = {
            "knob": e["knob"],
            "summary": e["summary"],
            "progressTrades": em["trades"],
            "tradesNeeded": EXPERIMENT_TRADES,
            "currentNetSol": em["netSol"],
            "currentWinRatePct": em["winRatePct"],
            "baselineExpectancySol": e["baselineExpectancySol"],
            "startedAt": e["startedAt"],
        }

    report_status(api, {
        "updatedAt": int(time.time() * 1000),
        "mode": mode_label,
        "engineStatus": engine_status,
        "engineSource": engine_source,
        "configVersion": cfg_ver,
        "services": svc_health,
        "recent25": recent_25,
        "baseline": {
            "configVersion": state["baseline"]["configVersion"],
            "trades": state["baseline"]["metrics"]["trades"],
            "needed": BASELINE_TRADES,
            "winRatePct": state["baseline"]["metrics"]["winRatePct"],
            "netSol": state["baseline"]["metrics"]["netSol"],
            "expectancySol": state["baseline"]["metrics"]["expectancySol"],
        } if state.get("baseline") else None,
        "activeExperiment": exp_summary,
        "history": state.get("history", [])[:15],
    })


def main() -> None:
    if not OPERATOR_TOKEN:
        log("FATAL: WHAL_OPERATOR_TOKEN environment variable is required")
        sys.exit(1)
    log(f"Starting whal-agent (API={API_BASE}, poll={POLL_SECS}s, exp_trades={EXPERIMENT_TRADES})")
    api = ApiClient(API_BASE, OPERATOR_TOKEN)
    state = load_state()
    while True:
        try:
            run_cycle(api, state)
        except Exception as e:
            log(f"CYCLE ERROR: {e}")
        time.sleep(POLL_SECS)


if __name__ == "__main__":
    main()
