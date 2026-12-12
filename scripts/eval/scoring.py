#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""Pony Agent Harness 评估打分引擎（L1 规则体检 + L2 声明式验收，零第三方依赖）。"""

import json
import re

LOOP_THRESHOLD = 3
CONTEXT_WARN_THRESHOLD = 0.85
TOOL_ERROR_RATE_WARN = 0.30


def _obs_attrs(obs):
    meta = obs.get("metadata")
    if not isinstance(meta, dict):
        return {}
    attrs = meta.get("attributes")
    if isinstance(attrs, dict):
        merged = dict(meta)
        merged.update(attrs)
        return merged
    return meta


def _as_float(val):
    if val is None or isinstance(val, bool):
        return None
    try:
        return float(val)
    except (TypeError, ValueError):
        return None


def _norm_signature(obs):
    name = str(obs.get("name") or "").strip()
    inp = obs.get("input")
    if inp is None:
        sig = ""
    elif isinstance(inp, str):
        sig = " ".join(inp.split())[:200]
    else:
        try:
            sig = json.dumps(inp, ensure_ascii=False, sort_keys=True)[:200]
        except TypeError:
            sig = str(inp)[:200]
    return (name, sig)


def _extract_tool_events(envelope, trace):
    tools = []
    if isinstance(trace, dict) and isinstance(trace.get("observations"), list):
        obs_list = sorted(
            trace["observations"],
            key=lambda o: (str(o.get("startTime") or ""), str(o.get("id") or "")),
        )
        for obs in obs_list:
            otype = str(obs.get("type") or "").upper()
            attrs = _obs_attrs(obs)
            is_tool = otype == "TOOL" or bool(attrs.get("gen_ai.tool.name"))
            if not is_tool:
                continue
            tool_name = str(attrs.get("gen_ai.tool.name") or obs.get("name") or "unknown")
            status = str(attrs.get("agent.tool.status") or "").lower()
            level = str(obs.get("level") or "").upper()
            is_err = (
                level == "ERROR"
                or status in ("error", "failed", "timeout")
                or bool(attrs.get("agent.tool.error"))
            )
            _, sig = _norm_signature(obs)
            tools.append({"name": tool_name, "sig": sig, "error": is_err})
        if tools:
            return tools

    if isinstance(envelope, dict) and isinstance(envelope.get("tool_calls"), list):
        for tc in envelope["tool_calls"]:
            if not isinstance(tc, dict):
                continue
            status = str(tc.get("status") or "").lower()
            is_err = status in ("error", "failed", "timeout", "denied")
            tools.append({"name": str(tc.get("name") or "unknown"), "sig": "", "error": is_err})
    return tools


def _count_tool_loops(tools):
    if not tools:
        return 0
    loops = 0
    streak = 1
    prev = (tools[0]["name"], tools[0]["sig"])
    for item in tools[1:]:
        cur = (item["name"], item["sig"])
        if cur == prev:
            streak += 1
            if streak >= LOOP_THRESHOLD:
                loops += 1
        else:
            streak = 1
            prev = cur
    return loops


def _extract_llm_metrics(envelope, trace):
    context_ratios = []
    cache_ratios = []
    total_tokens = None

    if isinstance(trace, dict) and isinstance(trace.get("observations"), list):
        obs_in = 0
        obs_out = 0
        saw_usage = False
        for obs in trace["observations"]:
            attrs = _obs_attrs(obs)
            ctx = _as_float(attrs.get("llm.context.ratio"))
            if ctx is not None and 0.0 <= ctx <= 1.0:
                context_ratios.append(ctx)
            cache = _as_float(attrs.get("llm.context.cache_hit_ratio"))
            if cache is not None and 0.0 <= cache <= 1.0:
                cache_ratios.append(cache)
            if str(obs.get("type") or "").upper() == "GENERATION":
                usage = obs.get("usage")
                if isinstance(usage, dict):
                    i_tok = _as_float(usage.get("input"))
                    o_tok = _as_float(usage.get("output"))
                    if i_tok is not None or o_tok is not None:
                        obs_in += int(i_tok or 0)
                        obs_out += int(o_tok or 0)
                        saw_usage = True
        if saw_usage:
            total_tokens = obs_in + obs_out

    if total_tokens is None and isinstance(envelope, dict):
        usage = envelope.get("usage")
        if isinstance(usage, dict):
            i_tok = _as_float(usage.get("input_tokens"))
            o_tok = _as_float(usage.get("output_tokens"))
            if i_tok is not None or o_tok is not None:
                total_tokens = int((i_tok or 0) + (o_tok or 0))

    context_peak = max(context_ratios) if context_ratios else None
    cache_avg = (sum(cache_ratios) / len(cache_ratios)) if cache_ratios else None
    return context_peak, cache_avg, total_tokens


def _extract_duration_secs(envelope, trace):
    if isinstance(envelope, dict) and envelope.get("duration_ms") is not None:
        ms = _as_float(envelope.get("duration_ms"))
        if ms is not None and ms >= 0:
            return round(ms / 1000.0, 3)
    if isinstance(trace, dict) and trace.get("latency") is not None:
        lat = _as_float(trace.get("latency"))
        if lat is not None and lat >= 0:
            return round(lat, 3)
    return None


def evaluate_l1(trace_id, envelope=None, trace=None, config_ids=None):
    """执行 L1 规则体检，返回 {metrics, findings, verdict, scores}。"""
    cfg = config_ids or {}
    findings = []
    metrics = {}
    scores = []

    def add_score(name, value, data_type, string_value=None, comment=None):
        rec = {
            "traceId": trace_id,
            "name": name,
            "value": value,
            "dataType": data_type,
        }
        if string_value is not None:
            rec["stringValue"] = string_value
        if comment:
            rec["comment"] = comment
        if cfg.get(name):
            rec["configId"] = cfg[name]
        scores.append(rec)

    exit_ok = None
    if isinstance(envelope, dict):
        status = str(envelope.get("status") or "").lower()
        exit_code = envelope.get("exit_code")
        exit_ok = (exit_code == 0) and (status == "completed")
        metrics["exit_ok"] = exit_ok
        if not exit_ok:
            reason = envelope.get("failure_reason") or f"exit_code={exit_code}, status={status}"
            findings.append(f"FAIL: 运行未正常完成 ({reason})")
        add_score(
            "eval.l1.exit_ok",
            1 if exit_ok else 0,
            "BOOLEAN",
            comment=None if exit_ok else str(envelope.get("failure_reason") or status),
        )

    tools = _extract_tool_events(envelope, trace)
    loop_count = _count_tool_loops(tools)
    metrics["loop_count"] = loop_count
    metrics["tool_count"] = len(tools)
    if loop_count > 0:
        findings.append(f"FAIL: 检测到 {loop_count} 次连续重复工具调用（阈值>={LOOP_THRESHOLD}）")
    add_score("eval.l1.loop_count", loop_count, "NUMERIC")

    if tools:
        err_count = sum(1 for t in tools if t["error"])
        err_rate = round(err_count / len(tools), 4)
        metrics["tool_error_rate"] = err_rate
        if err_rate > TOOL_ERROR_RATE_WARN:
            findings.append(f"WARN: 工具报错率偏高 ({err_count}/{len(tools)} = {err_rate:.0%})")
        add_score("eval.l1.tool_error_rate", err_rate, "NUMERIC")
    else:
        metrics["tool_error_rate"] = 0.0
        add_score("eval.l1.tool_error_rate", 0.0, "NUMERIC")

    context_peak, cache_avg, total_tokens = _extract_llm_metrics(envelope, trace)
    if context_peak is not None:
        metrics["context_peak"] = round(context_peak, 4)
        if context_peak >= CONTEXT_WARN_THRESHOLD:
            findings.append(f"WARN: 上下文占比峰值过高 ({context_peak:.1%} >= {CONTEXT_WARN_THRESHOLD:.0%})")
        add_score("eval.l1.context_peak", round(context_peak, 4), "NUMERIC")

    if cache_avg is not None:
        metrics["cache_hit_ratio"] = round(cache_avg, 4)
        add_score("eval.l1.cache_hit_ratio", round(cache_avg, 4), "NUMERIC")

    if total_tokens is not None:
        metrics["total_tokens"] = total_tokens
        add_score("eval.l1.total_tokens", total_tokens, "NUMERIC")

    duration_secs = _extract_duration_secs(envelope, trace)
    if duration_secs is not None:
        metrics["duration_secs"] = duration_secs
        add_score("eval.l1.duration_secs", duration_secs, "NUMERIC")

    has_fail = (exit_ok is False) or (loop_count > 0)
    has_warn = any(f.startswith("WARN:") for f in findings)
    verdict = "fail" if has_fail else ("warn" if has_warn else "pass")
    metrics["health_verdict"] = verdict
    add_score(
        "eval.l1.health_verdict",
        0,
        "CATEGORICAL",
        string_value=verdict,
        comment="; ".join(findings) if findings else "L1 规则体检全部通过",
    )

    return {
        "metrics": metrics,
        "findings": findings,
        "verdict": verdict,
        "scores": scores,
    }


def _json_subset_match(expected, actual):
    if isinstance(expected, dict):
        if not isinstance(actual, dict):
            return False
        return all(k in actual and _json_subset_match(v, actual[k]) for k, v in expected.items())
    if isinstance(expected, list):
        if not isinstance(actual, list) or len(actual) < len(expected):
            return False
        return all(_json_subset_match(e, a) for e, a in zip(expected, actual))
    return expected == actual


def _try_parse_json(text):
    raw = (text or "").strip()
    if not raw:
        return None
    try:
        return json.loads(raw)
    except ValueError:
        return None


def verify_l2(item, envelope):
    """L2 纯声明式任务验收，返回 (passed: bool | None, reason: str)。"""
    env = envelope if isinstance(envelope, dict) else {}
    final_text = str(env.get("final_text") or "")
    meta = item.get("metadata") if isinstance(item.get("metadata"), dict) else {}
    verify = meta.get("verify") if isinstance(meta.get("verify"), dict) else None
    expected = item.get("expectedOutput")

    if not verify and expected is None:
        return None, "未配置 L2 验收规则（跳过 task_pass）"

    checks = []

    if verify:
        if "expected_exit_code" in verify:
            want_rc = verify["expected_exit_code"]
            ok = env.get("exit_code") == want_rc
            checks.append((ok, f"exit_code({env.get('exit_code')}=={want_rc})={'OK' if ok else 'FAIL'}"))
        if "expected_status" in verify:
            want_st = str(verify["expected_status"]).lower()
            got_st = str(env.get("status") or "").lower()
            ok = got_st == want_st
            checks.append((ok, f"status({got_st}=={want_st})={'OK' if ok else 'FAIL'}"))
        for needle in verify.get("contains") or []:
            ok = str(needle) in final_text
            checks.append((ok, f"contains({needle!r})={'OK' if ok else 'MISS'}"))
        for needle in verify.get("not_contains") or []:
            ok = str(needle) not in final_text
            checks.append((ok, f"not_contains({needle!r})={'OK' if ok else 'HIT'}"))
        for pattern in verify.get("regex") or []:
            ok = re.search(str(pattern), final_text, re.MULTILINE) is not None
            checks.append((ok, f"regex({pattern!r})={'OK' if ok else 'MISS'}"))

    if expected is not None and not checks:
        if isinstance(expected, str):
            ok = expected.strip() in final_text
            checks.append((ok, f"expected_str={'OK' if ok else 'MISS'}"))
        elif isinstance(expected, (dict, list)):
            parsed = _try_parse_json(final_text)
            if parsed is not None:
                ok = _json_subset_match(expected, parsed)
                checks.append((ok, f"expected_json={'OK' if ok else 'MISMATCH'}"))
            elif isinstance(expected, dict) and len(expected) == 1:
                val = str(next(iter(expected.values())))
                ok = val in final_text
                checks.append((ok, f"expected_val({val!r})={'OK' if ok else 'MISS'}"))
            else:
                checks.append((False, "expected_json=OUTPUT_NOT_JSON"))
        else:
            ok = str(expected) in final_text
            checks.append((ok, f"expected_scalar={'OK' if ok else 'MISS'}"))

    passed = all(ok for ok, _ in checks)
    reason = "; ".join(desc for _, desc in checks)
    return passed, reason
