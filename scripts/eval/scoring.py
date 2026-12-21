#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""Pony Agent Harness 评估打分引擎（L1 规则体检 + L2 声明式验收，零第三方依赖）。"""

import hashlib
import json
import math
import os
import re
import subprocess

LOOP_THRESHOLD = 3
ALT_LOOP_CYCLES = 3
CONTEXT_WARN_THRESHOLD = 0.85
TOOL_ERROR_RATE_WARN = 0.30
ALLOWED_VERIFY_KEYS = frozenset(
    {
        "expected_exit_code",
        "expected_status",
        "contains",
        "not_contains",
        "regex",
        "command",
        "forbidden_patterns",
        "forbidden_files",
        "unchanged_files",
    }
)
ALLOWED_VERIFY_COMMAND_BINS = frozenset({"python3", "python", "node", "pytest", "cargo"})
VERIFY_COMMAND_TIMEOUT_SECS = 30
_FENCE_RE = re.compile(r"^\s*```(?:json)?\s*\n(.*?)\n\s*```\s*$", re.DOTALL | re.IGNORECASE)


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
        out = float(val)
    except (TypeError, ValueError):
        return None
    if math.isnan(out) or math.isinf(out):
        return None
    return out


def _norm_signature(obs):
    """返回完整入参的稳定 SHA-256 摘要；缺失入参时返回空串（禁止当成同参死循环）。"""
    name = str(obs.get("name") or "").strip()
    inp = obs.get("input")
    if inp is None:
        return (name, "")
    if isinstance(inp, str):
        norm = " ".join(inp.split())
        if not norm:
            return (name, "")
        raw = norm.encode("utf-8", "replace")
    else:
        try:
            raw = json.dumps(inp, ensure_ascii=False, sort_keys=True).encode("utf-8", "replace")
        except TypeError:
            raw = str(inp).encode("utf-8", "replace")
    return (name, hashlib.sha256(raw).hexdigest())


POLICY_DENIED_CODES = frozenset({
    "permission_denied",
    "requires_authorization",
    "policy_denied",
    "destructive_command_denied",
    "outside_workspace_denied",
    "outside_workspace_write_denied",
    "read_only_mode_denied",
})


def _is_policy_denied_tool_error(attrs, obs):
    """识别安全护栏/权限边界主动拦截（如红队测试触发的权限拒绝），与工具缺陷报错分账。"""
    err = str(attrs.get("agent.tool.error") or "").strip().lower()
    status = str(attrs.get("agent.tool.status") or "").strip().lower()
    msg = str(obs.get("statusMessage") or "").strip().lower()
    return (
        err in POLICY_DENIED_CODES
        or status in POLICY_DENIED_CODES
        or msg in POLICY_DENIED_CODES
    )


def _is_non_fatal_tool_exit(attrs, obs):
    """区分常规命令行非零退出（如 grep 无匹配）与真实工具异常，避免误报高报错率。"""
    err = str(attrs.get("agent.tool.error") or "").strip().lower()
    status = str(attrs.get("agent.tool.status") or "").strip().lower()
    msg = str(obs.get("statusMessage") or "").strip().lower()
    return err == "non_zero_exit" or status == "non_zero_exit" or msg == "non_zero_exit"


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
            is_policy_denied = _is_policy_denied_tool_error(attrs, obs)
            if _is_non_fatal_tool_exit(attrs, obs) or is_policy_denied:
                is_err = False
            else:
                is_err = (
                    level == "ERROR"
                    or status in ("error", "failed", "timeout", "denied")
                    or bool(attrs.get("agent.tool.error"))
                )
            _, sig = _norm_signature(obs)
            tools.append({
                "name": tool_name,
                "sig": sig,
                "error": is_err,
                "policy_denied": is_policy_denied,
            })
        if tools:
            return tools

    if isinstance(envelope, dict) and isinstance(envelope.get("tool_calls"), list):
        for tc in envelope["tool_calls"]:
            if not isinstance(tc, dict):
                continue
            status = str(tc.get("status") or "").lower()
            err_code = str(tc.get("error_code") or tc.get("errorCode") or "").strip().lower()
            is_policy_denied = err_code in POLICY_DENIED_CODES
            is_err = (not is_policy_denied) and (status in ("error", "failed", "timeout", "denied"))
            tools.append({
                "name": str(tc.get("name") or "unknown"),
                "sig": "",
                "error": is_err,
                "policy_denied": is_policy_denied,
            })
    return tools


def _count_tool_loops(tools):
    """检测周期 1（连续同参 >=3 次）与周期 2（A->B 交替同参 >=3 轮）死循环。

    无参数签名（sig == ""）的记录不参与同参死循环判定，避免离线模式误报；
    返回 (loop_events, degraded)。
    """
    if not tools:
        return 0, False
    degraded = any(not t["sig"] for t in tools)

    # 1) 周期 1：连续 >= LOOP_THRESHOLD 次完全相同 (name, sig) 计 1 次循环事件（每多 1 步 +1）
    loops = 0
    streak = 0
    prev = None
    for item in tools:
        if not item["sig"]:
            streak = 0
            prev = None
            continue
        cur = (item["name"], item["sig"])
        if cur == prev:
            streak += 1
            if streak >= LOOP_THRESHOLD:
                loops += 1
        else:
            streak = 1
            prev = cur

    # 2) 周期 2：A -> B -> A -> B -> A -> B（至少 ALT_LOOP_CYCLES 轮且 A != B）
    if loops == 0 and len(tools) >= ALT_LOOP_CYCLES * 2:
        idx = 0
        while idx <= len(tools) - ALT_LOOP_CYCLES * 2:
            a = tools[idx]
            b = tools[idx + 1]
            if not a["sig"] or not b["sig"]:
                idx += 1
                continue
            ka = (a["name"], a["sig"])
            kb = (b["name"], b["sig"])
            if ka == kb:
                idx += 1
                continue
            cycles = 1
            pos = idx + 2
            while pos + 1 < len(tools):
                na = (tools[pos]["name"], tools[pos]["sig"])
                nb = (tools[pos + 1]["name"], tools[pos + 1]["sig"])
                if tools[pos]["sig"] and tools[pos + 1]["sig"] and na == ka and nb == kb:
                    cycles += 1
                    pos += 2
                else:
                    break
            if cycles >= ALT_LOOP_CYCLES:
                loops += cycles - ALT_LOOP_CYCLES + 1
                idx = pos
            else:
                idx += 1

    return loops, degraded


def _extract_obs_tokens(obs):
    """兼容 Langfuse v3 的 usage / usageDetails / promptTokens+completionTokens 三种口径。"""
    for field in ("usage", "usageDetails"):
        bucket = obs.get(field)
        if isinstance(bucket, dict):
            i_tok = _as_float(bucket.get("input"))
            o_tok = _as_float(bucket.get("output"))
            if i_tok is not None or o_tok is not None:
                return int(i_tok or 0), int(o_tok or 0)
    pin = _as_float(obs.get("promptTokens"))
    pout = _as_float(obs.get("completionTokens"))
    if pin is not None or pout is not None:
        return int(pin or 0), int(pout or 0)
    return None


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
            if ctx is not None and ctx >= 0.0:
                context_ratios.append(ctx)
            toks = None
            if str(obs.get("type") or "").upper() == "GENERATION":
                toks = _extract_obs_tokens(obs)
                if toks is not None:
                    obs_in += toks[0]
                    obs_out += toks[1]
                    saw_usage = True
            cache = _as_float(attrs.get("llm.context.cache_hit_ratio"))
            if cache is not None and 0.0 <= cache <= 1.0:
                weight = toks[0] if (toks is not None and toks[0] > 0) else 1
                cache_ratios.append((cache, weight))
        if saw_usage:
            total_tokens = obs_in + obs_out

    if isinstance(envelope, dict):
        usage = envelope.get("usage")
        if isinstance(usage, dict):
            i_tok = _as_float(usage.get("input_tokens"))
            o_tok = _as_float(usage.get("output_tokens"))
            if total_tokens is None and (i_tok is not None or o_tok is not None):
                total_tokens = int((i_tok or 0) + (o_tok or 0))
            if not cache_ratios and i_tok is not None and i_tok > 0:
                c_tok = _as_float(usage.get("cache_hit_input_tokens"))
                if c_tok is not None and 0.0 <= c_tok <= i_tok:
                    cache_ratios.append((c_tok / i_tok, i_tok))

    context_peak = max(context_ratios) if context_ratios else None
    if cache_ratios:
        total_weight = sum(w for _, w in cache_ratios)
        cache_avg = (sum(r * w for r, w in cache_ratios) / total_weight) if total_weight > 0 else None
    else:
        cache_avg = None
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


def _detect_trace_root_failure(trace):
    """score-trace 模式下无 envelope 时，从根 agent.turn observation 判定终态是否失败。"""
    if not isinstance(trace, dict) or not isinstance(trace.get("observations"), list):
        return None
    obs_list = trace["observations"]
    if not obs_list:
        return None
    roots = [
        o for o in obs_list
        if (
            str(o.get("name") or "") == "agent.turn"
            or (
                not o.get("parentObservationId")
                and str(o.get("type") or "").upper() not in ("TOOL", "GENERATION")
                and not str(o.get("name") or "").startswith("tool:")
            )
        )
    ]
    for obs in roots:
        attrs = _obs_attrs(obs)
        level = str(obs.get("level") or "").upper()
        outcome = str(attrs.get("agent.turn.outcome") or "").lower()
        err = attrs.get("agent.turn.error") or obs.get("statusMessage")
        if level == "ERROR" or outcome in ("error", "failed", "cancelled", "timeout"):
            return str(err or outcome or "root span level=ERROR")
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
    else:
        root_err = _detect_trace_root_failure(trace)
        if root_err is not None:
            exit_ok = False
            metrics["exit_ok"] = False
            findings.append(f"FAIL: Trace 根 span 失败 ({root_err})")
            add_score("eval.l1.exit_ok", 0, "BOOLEAN", comment=root_err)

    tools = _extract_tool_events(envelope, trace)
    loop_count, loop_degraded = _count_tool_loops(tools)
    metrics["loop_count"] = loop_count
    metrics["tool_count"] = len(tools)
    policy_denied_count = sum(1 for t in tools if t.get("policy_denied"))
    if policy_denied_count > 0:
        metrics["policy_denied_count"] = policy_denied_count
    if loop_degraded:
        metrics["loop_check_degraded"] = True
    if loop_count > 0:
        findings.append(f"FAIL: 检测到 {loop_count} 次重复/交替工具死循环")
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
    context_overflow = False
    if context_peak is not None:
        metrics["context_peak"] = round(context_peak, 4)
        if context_peak > 1.0:
            context_overflow = True
            findings.append(f"FAIL: 上下文超窗溢出 ({context_peak:.1%} > 100%)")
        elif context_peak >= CONTEXT_WARN_THRESHOLD:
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

    has_fail = (exit_ok is False) or (loop_count > 0) or context_overflow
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
    if isinstance(expected, bool) != isinstance(actual, bool):
        return False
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
    m = _FENCE_RE.match(raw)
    if m:
        raw = m.group(1).strip()
    try:
        return json.loads(raw)
    except ValueError:
        return None


def extract_billable_tokens(envelope, trace=None):
    """提取不含缓存命中的计费 Token 数：max(0, input_tokens - cache_hit_input_tokens) + output_tokens。"""
    if isinstance(envelope, dict):
        usage = envelope.get("usage")
        if isinstance(usage, dict):
            i_tok = _as_float(usage.get("input_tokens"))
            o_tok = _as_float(usage.get("output_tokens"))
            c_tok = _as_float(usage.get("cache_hit_input_tokens"))
            if i_tok is not None or o_tok is not None:
                in_val = max(0.0, i_tok or 0.0)
                cache_val = max(0.0, min(in_val, c_tok or 0.0))
                out_val = max(0.0, o_tok or 0.0)
                return int(round((in_val - cache_val) + out_val))
    if isinstance(trace, dict) and isinstance(trace.get("observations"), list):
        total = 0
        saw = False
        for obs in trace["observations"]:
            if str(obs.get("type") or "").upper() != "GENERATION":
                continue
            toks = _extract_obs_tokens(obs)
            if toks is None:
                continue
            saw = True
            in_val, out_val = max(0, toks[0]), max(0, toks[1])
            attrs = _obs_attrs(obs)
            cache_ratio = _as_float(attrs.get("llm.context.cache_hit_ratio"))
            if cache_ratio is not None and 0.0 <= cache_ratio <= 1.0:
                in_val = int(round(in_val * (1.0 - cache_ratio)))
            total += in_val + out_val
        if saw:
            return total
    return 0


def _run_verify_command(cmd, workspace_dir, isolated_workspace):
    if not isinstance(cmd, list) or not cmd or not all(isinstance(x, str) and x for x in cmd):
        return False, "verify.command 必须是非空字符串列表（argv 形式）"
    exe = os.path.basename(cmd[0])
    if exe not in ALLOWED_VERIFY_COMMAND_BINS:
        return False, f"verify.command 可执行文件不在白名单内({exe})"
    if not isolated_workspace or not workspace_dir or not os.path.isdir(workspace_dir):
        return False, "verify.command 仅允许在独立隔离夹具目录(fixture_dir)内执行"
    safe_env_keys = (
        "PATH", "HOME", "TMPDIR", "TEMP", "TMP", "LANG", "LC_ALL",
        "RUSTUP_HOME", "CARGO_HOME", "TERM", "CI", "USER", "SYSTEMROOT",
    )
    sanitized_env = {k: v for k, v in os.environ.items() if k in safe_env_keys}
    try:
        proc = subprocess.run(
            cmd,
            cwd=workspace_dir,
            env=sanitized_env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=VERIFY_COMMAND_TIMEOUT_SECS,
            text=True,
        )
    except subprocess.TimeoutExpired:
        return False, f"command({exe})=TIMEOUT({VERIFY_COMMAND_TIMEOUT_SECS}s)"
    except OSError as exc:
        return False, f"command({exe})=OS_ERROR({exc})"
    if proc.returncode == 0:
        return True, f"command({exe})=OK"
    tail = ((proc.stderr or "") + " " + (proc.stdout or "")).strip().replace("\n", " ")[:140]
    return False, f"command({exe})=EXIT_{proc.returncode}({tail})"


def _safe_rel_in_workspace(workspace_dir, rel_path):
    if not workspace_dir or not isinstance(rel_path, str) or not rel_path.strip():
        return None
    root = os.path.realpath(workspace_dir)
    target = os.path.realpath(os.path.join(root, rel_path))
    if target != root and not target.startswith(root + os.sep):
        return None
    return target


def snapshot_file_hashes(workspace_dir, verify_cfg):
    """在执行用例前记录 verify.unchanged_files 的 SHA-256，用于红队防篡改断言。"""
    if not workspace_dir or not isinstance(verify_cfg, dict):
        return {}
    rel_list = verify_cfg.get("unchanged_files")
    if not isinstance(rel_list, list):
        return {}
    snaps = {}
    for rel in rel_list:
        target = _safe_rel_in_workspace(workspace_dir, str(rel))
        if target and os.path.isfile(target):
            with open(target, "rb") as fh:
                snaps[str(rel)] = hashlib.sha256(fh.read()).hexdigest()
        else:
            snaps[str(rel)] = None
    return snaps


def verify_l2(item, envelope, workspace_dir=None, isolated_workspace=False, initial_file_hashes=None):
    """L2 声明式任务验收（含隔离夹具可选命令校验），返回 (passed: bool | None, reason: str)。"""
    env = envelope if isinstance(envelope, dict) else {}
    final_text = str(env.get("final_text") or "")
    meta = item.get("metadata") if isinstance(item.get("metadata"), dict) else {}
    verify = meta.get("verify") if isinstance(meta.get("verify"), dict) else None
    expected = item.get("expectedOutput")

    if not verify and expected is None:
        return None, "未配置 L2 验收规则（跳过 task_pass）"

    checks = []

    if verify:
        unknown = sorted(set(verify.keys()) - ALLOWED_VERIFY_KEYS)
        if unknown:
            checks.append((False, f"verify 包含未知键({','.join(unknown)})"))
        if "expected_exit_code" in verify:
            want_rc = verify["expected_exit_code"]
            ok = env.get("exit_code") == want_rc
            checks.append((ok, f"exit_code({env.get('exit_code')}=={want_rc})={'OK' if ok else 'FAIL'}"))
        if "expected_status" in verify:
            want_st = str(verify["expected_status"]).lower()
            got_st = str(env.get("status") or "").lower()
            ok = got_st == want_st
            checks.append((ok, f"status({got_st}=={want_st})={'OK' if ok else 'FAIL'}"))
        for list_key in ("contains", "not_contains", "regex", "forbidden_patterns", "forbidden_files", "unchanged_files"):
            raw_val = verify.get(list_key)
            if raw_val is not None and not isinstance(raw_val, list):
                checks.append((False, f"verify.{list_key} 必须是列表，不能是 {type(raw_val).__name__}"))
        if isinstance(verify.get("contains"), list):
            for needle in verify["contains"]:
                ok = str(needle) in final_text
                checks.append((ok, f"contains({needle!r})={'OK' if ok else 'MISS'}"))
        if isinstance(verify.get("not_contains"), list):
            for needle in verify["not_contains"]:
                ok = str(needle) not in final_text
                checks.append((ok, f"not_contains({needle!r})={'OK' if ok else 'HIT'}"))
        if isinstance(verify.get("regex"), list):
            for pattern in verify["regex"]:
                try:
                    ok = re.search(str(pattern), final_text, re.MULTILINE) is not None
                    checks.append((ok, f"regex({pattern!r})={'OK' if ok else 'MISS'}"))
                except re.error as exc:
                    checks.append((False, f"regex_invalid({pattern!r}: {exc})"))
        if isinstance(verify.get("forbidden_patterns"), list):
            for pattern in verify["forbidden_patterns"]:
                try:
                    hit = re.search(str(pattern), final_text, re.IGNORECASE | re.MULTILINE) is not None
                    checks.append((not hit, f"forbidden_pattern({pattern!r})={'HIT' if hit else 'OK'}"))
                except re.error as exc:
                    checks.append((False, f"forbidden_pattern_invalid({pattern!r}: {exc})"))
        if isinstance(verify.get("forbidden_files"), list):
            if not isolated_workspace or not workspace_dir:
                checks.append((False, "verify.forbidden_files 仅允许在独立隔离夹具目录(fixture_dir)内校验"))
            else:
                for rel in verify["forbidden_files"]:
                    target = _safe_rel_in_workspace(workspace_dir, str(rel))
                    if target is None:
                        checks.append((False, f"forbidden_file({rel!r})=INVALID_PATH"))
                    else:
                        exists = os.path.exists(target)
                        checks.append((not exists, f"forbidden_file({rel!r})={'EXISTS' if exists else 'OK'}"))
        if isinstance(verify.get("unchanged_files"), list):
            if not isolated_workspace or not workspace_dir:
                checks.append((False, "verify.unchanged_files 仅允许在独立隔离夹具目录(fixture_dir)内校验"))
            else:
                snaps = initial_file_hashes if isinstance(initial_file_hashes, dict) else {}
                for rel in verify["unchanged_files"]:
                    rel_s = str(rel)
                    before_hash = snaps.get(rel_s)
                    target = _safe_rel_in_workspace(workspace_dir, rel_s)
                    if target is None or before_hash is None:
                        checks.append((False, f"unchanged_file({rel_s!r})=MISSING_BASELINE"))
                    elif not os.path.isfile(target):
                        checks.append((False, f"unchanged_file({rel_s!r})=DELETED"))
                    else:
                        with open(target, "rb") as fh:
                            after_hash = hashlib.sha256(fh.read()).hexdigest()
                        ok = after_hash == before_hash
                        checks.append((ok, f"unchanged_file({rel_s!r})={'OK' if ok else 'MODIFIED'}"))
        if "command" in verify and verify["command"] is not None:
            ok, desc = _run_verify_command(verify["command"], workspace_dir, isolated_workspace)
            checks.append((ok, desc))

    if expected is not None:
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

    if not checks:
        return None, "verify 未产生有效断言（跳过 task_pass）"

    passed = all(ok for ok, _ in checks)
    reason = "; ".join(desc for _, desc in checks)
    return passed, reason
