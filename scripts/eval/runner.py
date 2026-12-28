#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""Pony Agent Harness 评估 Runner（零第三方依赖，复用 bin/lf 门面）。

职责边界：
  - 所有 Langfuse 读写全部经由 `.agents/skills/langfuse-eval/bin/lf`（`lf trace` / `lf eval`），
    本脚本不直接碰密钥、不直连 Langfuse HTTP API。
  - 驱动真实 `pony` 无头模式（`--output-format jsonl --result-json <path>`）执行任务，
    结合 `lf trace` 拉回的真实观察树运行 L1 规则体检与 L2 声明式验收，最后通过 `lf eval`
    完成 `run bind` 与 `score batch` 落库。

用法示例：
  python3 scripts/eval/runner.py sync-configs
  python3 scripts/eval/runner.py score-trace <trace_id> [--push] [--json]
  python3 scripts/eval/runner.py run --dataset pony-harness-core --run r-20261211 [--fail-on-error]
  python3 scripts/eval/runner.py run --cases-file scripts/eval/sample-cases.json --offline --json
"""

import argparse
import datetime
import json
import os
import shlex
import shutil
import subprocess
import sys
import tempfile
import time

SCRIPT_DIR = os.path.dirname(os.path.abspath(__file__))
REPO_ROOT = os.path.abspath(os.path.join(SCRIPT_DIR, "..", ".."))
DEFAULT_LF_BIN = os.path.join(REPO_ROOT, ".agents", "skills", "langfuse-eval", "bin", "lf")
DEFAULT_SCORE_CONFIGS = os.path.join(SCRIPT_DIR, "score-configs.json")
DEFAULT_MAX_BILLABLE_TOKENS = 5_000_000

if SCRIPT_DIR not in sys.path:
    sys.path.insert(0, SCRIPT_DIR)

from scoring import evaluate_l1, extract_billable_tokens, snapshot_file_hashes, verify_l2  # noqa: E402


def _eprint(msg):
    sys.stderr.write(f"[eval-runner] {msg}\n")


def _run_lf(lf_bin, sub_args, expect_json=False, check=True):
    cmd = [lf_bin] + list(sub_args)
    try:
        proc = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    except OSError as exc:
        if check:
            raise RuntimeError(f"无法执行 lf ({lf_bin}): {exc}") from exc
        return 127, None if expect_json else "", str(exc)
    if check and proc.returncode != 0:
        err = (proc.stderr or proc.stdout or "").strip()
        raise RuntimeError(f"lf 命令失败 (exit={proc.returncode}): {' '.join(sub_args)}\n{err}")
    if not expect_json:
        return proc.returncode, proc.stdout, proc.stderr
    if proc.returncode != 0:
        return proc.returncode, None, proc.stderr
    try:
        return 0, json.loads(proc.stdout), proc.stderr
    except ValueError as exc:
        raise RuntimeError(f"lf 输出不是合法 JSON: {exc}\nstdout={proc.stdout[:300]}") from exc


def _fetch_config_ids(lf_bin):
    """拉取未归档 score-configs 的 name -> id 映射，供 CATEGORICAL 等打分关联 configId。"""
    rc, data, err = _run_lf(
        lf_bin, ["eval", "score", "config-ls", "--json"], expect_json=True, check=False
    )
    if rc == 0 and isinstance(data, dict) and isinstance(data.get("byName"), dict):
        return data["byName"]
    _eprint(f"WARN: 拉取 score-configs 失败（exit={rc}），打分将不附带 configId：{(err or '').strip()[:160]}")
    return {}


def _summarize_tool_calls(envelope):
    """提取轻量工具调用序列（工具名/状态/错误码），便于离线报告直接归因。"""
    raw = envelope.get("tool_calls") if isinstance(envelope, dict) else None
    if not isinstance(raw, list):
        return []
    out = []
    for item in raw:
        if not isinstance(item, dict):
            continue
        rec = {
            "name": str(item.get("name") or item.get("tool") or "unknown"),
            "status": str(item.get("status") or ("error" if item.get("error") else "ok")),
        }
        err_code = item.get("error_code") or item.get("errorCode") or item.get("error")
        if err_code:
            rec["error_code"] = str(err_code)[:120]
        out.append(rec)
    return out


def _extract_prompt(item):
    inp = item.get("input")
    if isinstance(inp, str):
        return inp.strip()
    if isinstance(inp, dict):
        for key in ("prompt", "query", "q", "input", "message", "text"):
            val = inp.get(key)
            if isinstance(val, str) and val.strip():
                return val.strip()
        return json.dumps(inp, ensure_ascii=False)
    return str(inp or "").strip()


def _expects_observations(envelope):
    if not isinstance(envelope, dict):
        return False
    if envelope.get("tool_calls"):
        return True
    usage = envelope.get("usage")
    if isinstance(usage, dict):
        return (usage.get("input_tokens") or 0) > 0 or (usage.get("output_tokens") or 0) > 0
    return False


def _resolve_trace_for_session(lf_bin, session_id, envelope=None, retries=5, wait_secs=1.5):
    """按 session_id 轮询 Langfuse 拿到最新 trace_id 与非空 observations 树。"""
    if not session_id:
        return None, None
    need_obs = _expects_observations(envelope)
    last_trace_id = None
    last_full = None

    for attempt in range(retries):
        rc, data, err = _run_lf(
            lf_bin,
            ["trace", "ls", "--session", session_id, "--limit", "10", "--json"],
            expect_json=True,
            check=False,
        )
        if rc in (2, 3, 4):
            _eprint(f"ERROR: 查询 trace 失败（exit={rc}，立即中止重试）：{(err or '').strip()[:200]}")
            return None, None
        rows = (data or {}).get("data") if isinstance(data, dict) else None
        if rc == 0 and isinstance(rows, list) and rows:
            rows_sorted = sorted(
                rows,
                key=lambda r: (str(r.get("timestamp") or ""), str(r.get("id") or "")),
                reverse=True,
            )
            trace_id = rows_sorted[0].get("id")
            if trace_id:
                rc2, full, _ = _run_lf(
                    lf_bin,
                    ["trace", "get", trace_id, "--json"],
                    expect_json=True,
                    check=False,
                )
                if rc2 == 0 and isinstance(full, dict):
                    last_trace_id, last_full = trace_id, full
                    obs = full.get("observations") or []
                    if obs or not need_obs:
                        return trace_id, full
        if attempt + 1 < retries:
            time.sleep(wait_secs)
    return last_trace_id, last_full


def _resolve_agent_argv(agent_bin):
    parts = shlex.split(agent_bin)
    if parts and not os.path.isabs(parts[0]) and ("/" in parts[0] or os.sep in parts[0]):
        parts[0] = os.path.abspath(os.path.join(REPO_ROOT, parts[0]))
    return parts


def _prepare_case_workspace(meta, default_workspace, tmpdir, idx):
    """为用例准备工作目录：配置了 fixture_dir 时拷贝到独立临时目录，禁止越界与污染主仓。"""
    fixture_rel = meta.get("fixture_dir")
    if isinstance(fixture_rel, str) and fixture_rel.strip():
        repo_real = os.path.realpath(REPO_ROOT)
        src_real = os.path.realpath(os.path.join(REPO_ROOT, fixture_rel.strip()))
        if not (src_real == repo_real or src_real.startswith(repo_real + os.sep)):
            raise ValueError(f"fixture_dir 越界仓库根目录: {fixture_rel}")
        if not os.path.isdir(src_real):
            raise ValueError(f"fixture_dir 不存在或不是目录: {fixture_rel}")
        dst = os.path.join(tmpdir, f"ws-{idx}")
        shutil.copytree(src_real, dst)
        return dst, True
    if meta.get("isolated_empty_workspace") is True:
        dst = os.path.join(tmpdir, f"ws-{idx}")
        os.makedirs(dst, exist_ok=True)
        return dst, True
    return default_workspace, False


def _run_agent_case(
    agent_bin,
    prompt,
    result_path,
    workspace,
    permission_mode,
    timeout_secs,
    force_otel=False,
    harness_mode=None,
):
    """调用无头 pony（或兼容自定义 agent）并返回 ResultEnvelope 字典。"""
    argv = _resolve_agent_argv(agent_bin) + [
        "-p",
        prompt,
        "--output-format",
        "jsonl",
        "--result-json",
        result_path,
        "--permission-mode",
        permission_mode,
        "--timeout-secs",
        str(timeout_secs),
    ]
    if workspace:
        argv.extend(["--workspace", workspace])
    if harness_mode:
        argv.extend(["--harness-mode", str(harness_mode)])

    _AGENT_ENV_ALLOWLIST = (
        "PATH", "HOME", "USER", "LOGNAME", "SHELL", "TERM", "LANG", "LC_ALL", "LC_CTYPE",
        "TMPDIR", "TEMP", "TMP", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME",
        "HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY", "http_proxy", "https_proxy", "no_proxy",
        "SSL_CERT_FILE", "SSL_CERT_DIR", "RUST_LOG", "RUST_BACKTRACE",
        "PONY_API_KEY", "PONY_BASE_URL", "PONY_MODEL", "PONY_PROVIDER",
        "PONY_OTEL_ENDPOINT", "PONY_OTEL_TOKEN", "PONY_OTEL_SERVICE_NAME", "PONY_OTEL_FORCE_REPORT",
    )
    child_env = {k: os.environ[k] for k in _AGENT_ENV_ALLOWLIST if k in os.environ}
    if force_otel:
        child_env["PONY_OTEL_FORCE_REPORT"] = "1"

    started = time.monotonic()
    try:
        proc = subprocess.run(
            argv,
            cwd=workspace or REPO_ROOT,
            env=child_env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=timeout_secs + 15,
            text=True,
        )
        rc = proc.returncode
        stderr_tail = (proc.stderr or "").strip()[-400:]
    except FileNotFoundError:
        rc = 127
        stderr_tail = f"agent command not found: {argv[0]} (use --agent-cmd to override)"
    except subprocess.TimeoutExpired:
        rc = 7
        stderr_tail = f"runner timeout after {timeout_secs + 15}s"
    elapsed_ms = int((time.monotonic() - started) * 1000)

    if os.path.exists(result_path):
        try:
            with open(result_path, "r", encoding="utf-8") as fh:
                return json.load(fh)
        except (OSError, ValueError) as exc:
            stderr_tail = f"failed to parse result-json: {exc}; {stderr_tail}"

    return {
        "schema": "pony.headless.result.v1",
        "session_id": "",
        "turn_id": "",
        "status": "completed" if rc == 0 else "failed",
        "exit_code": rc,
        "final_text": "",
        "usage": {"input_tokens": 0, "output_tokens": 0},
        "tool_calls": [],
        "duration_ms": elapsed_ms,
        "failure_reason": None if rc == 0 else (stderr_tail or f"exit_code={rc}"),
    }


def _cmd_sync_configs(args):
    lf_args = ["eval", "score", "config-sync", args.config_file]
    if args.dry_run:
        lf_args.append("--dry-run")
    if args.json:
        lf_args.append("--json")
    rc, out, err = _run_lf(args.lf_bin, lf_args, expect_json=False, check=False)
    if out:
        sys.stdout.write(out)
    if err:
        sys.stderr.write(err)
    return rc


def _cmd_score_trace(args):
    _, trace, _ = _run_lf(args.lf_bin, ["trace", "get", args.trace_id, "--json"], expect_json=True)
    config_ids = _fetch_config_ids(args.lf_bin) if args.push else {}
    l1 = evaluate_l1(args.trace_id, envelope=None, trace=trace, config_ids=config_ids)
    result = {
        "trace_id": args.trace_id,
        "verdict": l1["verdict"],
        "metrics": l1["metrics"],
        "findings": l1["findings"],
        "scores": l1["scores"],
        "pushed": False,
    }
    if args.push and l1["scores"]:
        with tempfile.NamedTemporaryFile("w", suffix=".jsonl", delete=False, encoding="utf-8") as tf:
            for rec in l1["scores"]:
                tf.write(json.dumps(rec, ensure_ascii=False) + "\n")
            batch_path = tf.name
        try:
            _run_lf(args.lf_bin, ["eval", "score", "batch", "--file", batch_path])
            result["pushed"] = True
        finally:
            os.unlink(batch_path)

    if args.json:
        sys.stdout.write(json.dumps(result, ensure_ascii=False, indent=2) + "\n")
    else:
        print(f"trace={args.trace_id}  verdict={l1['verdict']}  pushed={result['pushed']}")
        print("metrics:", json.dumps(l1["metrics"], ensure_ascii=False))
        for f in l1["findings"]:
            print(" -", f)
    if args.fail_on_error and l1["verdict"] == "fail":
        return 1
    return 0


def _print_run_summary(report):
    s = report["summary"]
    print(f"\n=== Harness Eval Summary: run={report['run_name']} dataset={report['dataset']} ===")
    print(
        f"total={s['total']}  l2_pass={s['l2_passed']}/{s['l2_checked']}  "
        f"l1_pass={s['l1_pass']}  l1_warn={s['l1_warn']}  l1_fail={s['l1_fail']}  "
        f"missing_traces={s['missing_traces']}  bind_errors={s['bind_errors']}"
    )
    if report.get("score_push_error"):
        print(f"score_push_error: {report['score_push_error']}")
    print("")
    for row in report["cases"]:
        l2_str = "-" if row["l2_passed"] is None else ("PASS" if row["l2_passed"] else "FAIL")
        print(
            f"- {row['item_id']} | l2={l2_str} | l1={row['l1_verdict']} | "
            f"tokens={row['metrics'].get('total_tokens', '-')} | "
            f"secs={row['metrics'].get('duration_secs', '-')} | "
            f"trace={row['trace_id'] or '-'}"
        )


def _cmd_run(args):
    if args.cases_file:
        with open(args.cases_file, "r", encoding="utf-8") as fh:
            raw_items = json.load(fh)
        dataset_name = args.dataset or os.path.basename(args.cases_file)
        if not args.dataset and not args.offline and not args.dry_run:
            _eprint("提示：--cases-file 未同时指定 --dataset，将跳过 run bind 与 Langfuse 写分")
    else:
        if not args.dataset:
            _eprint("必须指定 --dataset <name> 或 --cases-file <path>")
            return 2
        _, raw_items, _ = _run_lf(
            args.lf_bin,
            ["eval", "dataset", "pull", args.dataset, "--json"],
            expect_json=True,
        )
        dataset_name = args.dataset

    if not isinstance(raw_items, list) or not raw_items:
        _eprint(f"数据集为空：{dataset_name}")
        return 2

    if args.include_archived:
        items = raw_items
    else:
        items = [it for it in raw_items if str(it.get("status") or "ACTIVE").upper() == "ACTIVE"]
        skipped = len(raw_items) - len(items)
        if skipped:
            _eprint(f"已跳过 {skipped} 条非 ACTIVE（已归档）用例（传 --include-archived 可包含）")
    if getattr(args, "pool", None):
        want_pools = {p.strip().lower() for p in str(args.pool).split(",") if p.strip()}
        items = [
            it
            for it in items
            if str(((it.get("metadata") or {}).get("pool") or "")).strip().lower() in want_pools
        ]
    if not items:
        _eprint(f"过滤后无可执行用例：{dataset_name}")
        return 2

    online_write = (not args.offline) and (not args.dry_run) and bool(args.dataset)
    config_ids = _fetch_config_ids(args.lf_bin) if online_write else {}

    run_name = args.run or ("eval-" + datetime.datetime.now(datetime.timezone.utc).strftime("%Y%m%dT%H%M%SZ"))
    all_scores = []
    case_reports = []
    missing_traces = 0
    bind_errors = 0
    billable_tokens_total = 0
    max_billable_tokens = max(0, int(getattr(args, "max_billable_tokens", DEFAULT_MAX_BILLABLE_TOKENS) or 0))
    trials = max(1, int(getattr(args, "trials", 1) or 1))
    cli_harness_mode = str(getattr(args, "harness_mode", None) or "").strip() or None
    budget_exceeded = False
    skipped_by_budget = 0

    with tempfile.TemporaryDirectory(prefix="pony-eval-") as tmpdir:
        for idx, item in enumerate(items, 1):
            if max_billable_tokens > 0 and billable_tokens_total >= max_billable_tokens:
                budget_exceeded = True
                skipped_by_budget = len(items) - idx + 1
                _eprint(
                    f"WARN: 达到非缓存计费 Token 预算上限 ({billable_tokens_total} >= {max_billable_tokens})，"
                    f"熔断跳过剩余 {skipped_by_budget} 条用例"
                )
                break
            item_id = str(item.get("id") or f"item-{idx}")
            prompt = _extract_prompt(item)
            meta = item.get("metadata") if isinstance(item.get("metadata"), dict) else {}
            perm = str(meta.get("permission_mode") or args.permission_mode)
            case_harness_mode = (
                str(cli_harness_mode or meta.get("harness_mode") or "").strip() or None
            )
            trial_records = []
            for trial_idx in range(1, trials + 1):
                if trial_idx > 1 and max_billable_tokens > 0 and billable_tokens_total >= max_billable_tokens:
                    budget_exceeded = True
                    _eprint(
                        f"WARN: item={item_id} trial {trial_idx}/{trials} 触达非缓存计费预算上限 "
                        f"({billable_tokens_total} >= {max_billable_tokens})，提前结束剩余试次"
                    )
                    break
                result_path = os.path.join(tmpdir, f"result-{idx}-t{trial_idx}.json")
                case_workspace, isolated_ws = _prepare_case_workspace(
                    meta, args.workspace, tmpdir, f"{idx}-t{trial_idx}"
                )
                initial_hashes = (
                    snapshot_file_hashes(case_workspace, meta.get("verify")) if isolated_ws else {}
                )

                trial_tag = f" (trial {trial_idx}/{trials})" if trials > 1 else ""
                _eprint(f"[{idx}/{len(items)}] running item={item_id}{trial_tag}")
                envelope = _run_agent_case(
                    args.agent_cmd,
                    prompt,
                    result_path,
                    case_workspace,
                    perm,
                    args.timeout_secs,
                    force_otel=(not args.offline),
                    harness_mode=case_harness_mode,
                )
                effective_harness_mode = (
                    str(envelope.get("harness_mode") or case_harness_mode or "").strip() or None
                )
                session_id = str(envelope.get("session_id") or "")
                trace_id = None
                trace_obj = None
                if not args.offline:
                    if session_id:
                        trace_id, trace_obj = _resolve_trace_for_session(
                            args.lf_bin,
                            session_id,
                            envelope=envelope,
                            retries=args.trace_retries,
                            wait_secs=args.trace_wait_secs,
                        )
                    if not trace_id:
                        missing_traces += 1
                        _eprint(
                            f"WARN: item={item_id}{trial_tag} 未在 Langfuse 查到 trace（session={session_id or '-'}），"
                            "请检查 OTel 上报开关与 OTLP 连通性"
                        )

                effective_trace_id = trace_id or f"local:{session_id or item_id}"
                l1 = evaluate_l1(effective_trace_id, envelope=envelope, trace=trace_obj, config_ids=config_ids)
                case_billable = extract_billable_tokens(envelope, trace_obj)
                billable_tokens_total += case_billable
                l1["metrics"]["billable_tokens"] = case_billable
                l2_passed, l2_reason = verify_l2(
                    item,
                    envelope,
                    workspace_dir=case_workspace,
                    isolated_workspace=isolated_ws,
                    initial_file_hashes=initial_hashes,
                )

                case_scores = list(l1["scores"])
                if l2_passed is not None:
                    l2_rec = {
                        "traceId": effective_trace_id,
                        "name": "eval.l2.task_pass",
                        "value": 1 if l2_passed else 0,
                        "dataType": "BOOLEAN",
                        "comment": l2_reason,
                    }
                    if config_ids.get("eval.l2.task_pass"):
                        l2_rec["configId"] = config_ids["eval.l2.task_pass"]
                    case_scores.append(l2_rec)

                bound = False
                bind_error = None
                if online_write and trace_id:
                    bind_meta_obj = {
                        "runner": "scripts/eval/runner.py",
                        "session_id": session_id,
                        "trial": trial_idx,
                    }
                    if effective_harness_mode:
                        bind_meta_obj["harness_mode"] = effective_harness_mode
                    bind_meta = json.dumps(bind_meta_obj)
                    try:
                        _run_lf(
                            args.lf_bin,
                            [
                                "eval",
                                "run",
                                "bind",
                                "--dataset",
                                args.dataset,
                                "--run",
                                run_name,
                                "--item",
                                item_id,
                                "--trace",
                                trace_id,
                                "--meta",
                                bind_meta,
                            ],
                        )
                        bound = True
                        all_scores.extend(case_scores)
                    except RuntimeError as exc:
                        bind_errors += 1
                        bind_error = str(exc)
                        _eprint(f"ERROR: run bind 失败 item={item_id}: {bind_error}")

                trial_ok = (l1["verdict"] != "fail") and (l2_passed is not False)
                trial_records.append(
                    {
                        "trial": trial_idx,
                        "session_id": session_id,
                        "trace_id": trace_id,
                        "harness_mode": effective_harness_mode,
                        "bound": bound,
                        "bind_error": bind_error,
                        "l1_verdict": l1["verdict"],
                        "l1_findings": l1["findings"],
                        "l2_passed": l2_passed,
                        "l2_reason": l2_reason,
                        "metrics": l1["metrics"],
                        "tool_calls": _summarize_tool_calls(envelope),
                        "passed": trial_ok,
                    }
                )

            last_tr = trial_records[-1]
            if trials == 1:
                case_entry = {
                    "item_id": item_id,
                    "session_id": last_tr["session_id"],
                    "trace_id": last_tr["trace_id"],
                    "harness_mode": last_tr["harness_mode"],
                    "bound": last_tr["bound"],
                    "bind_error": last_tr["bind_error"],
                    "l1_verdict": last_tr["l1_verdict"],
                    "l1_findings": last_tr["l1_findings"],
                    "l2_passed": last_tr["l2_passed"],
                    "l2_reason": last_tr["l2_reason"],
                    "metrics": last_tr["metrics"],
                    "tool_calls": last_tr["tool_calls"],
                }
            else:
                verdicts = [tr["l1_verdict"] for tr in trial_records]
                agg_l1 = "fail" if "fail" in verdicts else ("warn" if "warn" in verdicts else "pass")
                l2_vals = [tr["l2_passed"] for tr in trial_records if tr["l2_passed"] is not None]
                agg_l2 = None if not l2_vals else all(v is True for v in l2_vals) and len(trial_records) == trials
                trials_passed = sum(1 for tr in trial_records if tr["passed"])
                agg_metrics = dict(last_tr["metrics"] or {})
                _FLOAT_KEYS = {"duration_secs", "cache_hit_ratio", "tool_error_rate"}
                for num_key in ("duration_secs", "total_tokens", "cache_hit_ratio", "tool_error_rate", "tool_count"):
                    vals = [
                        v
                        for tr in trial_records
                        for v in [(tr.get("metrics") or {}).get(num_key)]
                        if isinstance(v, (int, float)) and not isinstance(v, bool)
                    ]
                    if vals:
                        avg_val = sum(vals) / len(vals)
                        agg_metrics[num_key] = (
                            round(avg_val, 4)
                            if (num_key in _FLOAT_KEYS or any(isinstance(v, float) for v in vals))
                            else int(round(avg_val))
                        )
                case_entry = {
                    "item_id": item_id,
                    "session_id": last_tr["session_id"],
                    "trace_id": last_tr["trace_id"],
                    "harness_mode": last_tr["harness_mode"],
                    "bound": any(tr["bound"] for tr in trial_records),
                    "bind_error": next((tr["bind_error"] for tr in trial_records if tr["bind_error"]), None),
                    "l1_verdict": agg_l1,
                    "l1_findings": last_tr["l1_findings"],
                    "l2_passed": agg_l2,
                    "l2_reason": f"pass^{trials}={trials_passed}/{trials}; last={last_tr['l2_reason']}",
                    "metrics": agg_metrics,
                    "trials_target": trials,
                    "tool_calls": last_tr["tool_calls"],
                    "trials_run": len(trial_records),
                    "trials_passed": trials_passed,
                    "pass_at_k": trials_passed >= 1,
                    "pass_all_k": len(trial_records) == trials and trials_passed == trials,
                    "trial_results": trial_records,
                }
            case_reports.append(case_entry)

        pushed_scores = 0
        score_push_error = None
        if online_write and all_scores:
            batch_path = os.path.join(tmpdir, "scores.jsonl")
            with open(batch_path, "w", encoding="utf-8") as fh:
                for rec in all_scores:
                    fh.write(json.dumps(rec, ensure_ascii=False) + "\n")
            try:
                _run_lf(args.lf_bin, ["eval", "score", "batch", "--file", batch_path])
                pushed_scores = len(all_scores)
            except RuntimeError as exc:
                score_push_error = str(exc)
                _eprint(f"ERROR: score batch 失败: {score_push_error}")

    l2_checked = sum(1 for c in case_reports if c["l2_passed"] is not None)
    l2_passed_cnt = sum(1 for c in case_reports if c["l2_passed"] is True)
    l1_fail_cnt = sum(1 for c in case_reports if c["l1_verdict"] == "fail")
    report = {
        "dataset": dataset_name,
        "run_name": run_name,
        "harness_mode": cli_harness_mode,
        "dry_run": bool(args.dry_run or args.offline),
        "pushed_scores": pushed_scores,
        "score_push_error": score_push_error,
        "summary": {
            "total": len(case_reports),
            "l2_checked": l2_checked,
            "l2_passed": l2_passed_cnt,
            "l1_pass": sum(1 for c in case_reports if c["l1_verdict"] == "pass"),
            "l1_warn": sum(1 for c in case_reports if c["l1_verdict"] == "warn"),
            "l1_fail": l1_fail_cnt,
            "missing_traces": missing_traces,
            "bind_errors": bind_errors,
            "billable_tokens_total": billable_tokens_total,
            "billable_tokens_limit": max_billable_tokens,
            "budget_exceeded": budget_exceeded,
            "skipped_by_budget": skipped_by_budget,
            "trials": trials,
            "pass_all_k_count": sum(
                1
                for c in case_reports
                if (c["pass_all_k"] if trials > 1 else (c["l1_verdict"] != "fail" and c["l2_passed"] is not False))
            ),
        },
        "cases": case_reports,
    }

    if args.report_out:
        with open(args.report_out, "w", encoding="utf-8") as fh:
            json.dump(report, fh, ensure_ascii=False, indent=2)
            fh.write("\n")

    if args.json:
        sys.stdout.write(json.dumps(report, ensure_ascii=False, indent=2) + "\n")
    else:
        _print_run_summary(report)

    if bind_errors > 0 or score_push_error or (online_write and missing_traces > 0):
        return 1
    if args.fail_on_error and (l1_fail_cnt > 0 or l2_passed_cnt < l2_checked):
        return 1
    return 0


def split_globals(argv):
    """允许 --json 与 --lf-bin 放在子命令前或子命令后（与 lf-trace/lf-eval 一致）。"""
    rest, lf_bin, as_json = [], None, False
    i = 0
    while i < len(argv):
        arg = argv[i]
        if arg == "--json":
            as_json = True
            i += 1
            continue
        if arg == "--lf-bin" and i + 1 < len(argv):
            lf_bin = argv[i + 1]
            i += 2
            continue
        if arg.startswith("--lf-bin="):
            lf_bin = arg.split("=", 1)[1]
            i += 1
            continue
        rest.append(arg)
        i += 1
    return rest, lf_bin, as_json


def build_parser():
    parser = argparse.ArgumentParser(
        prog="eval-runner",
        description="Pony Agent Harness 评估 Runner（复用 lf trace / lf eval 闭环）",
    )
    parser.add_argument("--lf-bin", default=DEFAULT_LF_BIN, help="lf 门面路径")
    parser.add_argument("--json", action="store_true", help="输出结构化 JSON 报告")
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_sync = sub.add_parser("sync-configs", help="幂等同步 score-configs.json 到 Langfuse")
    p_sync.add_argument("--config-file", default=DEFAULT_SCORE_CONFIGS, help="打分项规范文件路径")
    p_sync.add_argument("--dry-run", action="store_true", help="仅预演，不写入")

    p_st = sub.add_parser("score-trace", help="对单条已有 Langfuse trace 跑 L1 规则体检")
    p_st.add_argument("trace_id", help="Langfuse trace_id")
    p_st.add_argument("--push", action="store_true", help="将 L1 分数写回 Langfuse")
    p_st.add_argument("--fail-on-error", action="store_true", help="L1 verdict=fail 时返回 exit 1")

    p_run = sub.add_parser("run", help="拉取数据集并驱动无头 pony 完成评估闭环")
    p_run.add_argument("--dataset", help="Langfuse 数据集名称")
    p_run.add_argument("--cases-file", help="本地 JSON 用例文件（离线演练用）")
    p_run.add_argument("--run", help="本次实验 run 名称（默认 UTC 时间戳）")
    p_run.add_argument("--agent-cmd", default="pony", help="无头执行命令（默认 pony）")
    p_run.add_argument("--workspace", default=REPO_ROOT, help="传递给 agent 的工作目录")
    p_run.add_argument("--permission-mode", default="read-only", help="默认权限模式（read-only / workspace-write）")
    p_run.add_argument(
        "--harness-mode",
        choices=["standard", "minimal"],
        default=None,
        help="显式指定无头 pony 的 harness 模式（standard / minimal），覆盖用例 metadata.harness_mode",
    )
    p_run.add_argument("--timeout-secs", type=int, default=120, help="单条用例超时秒数")
    p_run.add_argument("--trace-retries", type=int, default=5, help="按 session 查 trace 的重试次数")
    p_run.add_argument("--trace-wait-secs", type=float, default=1.5, help="重试间隔秒数")
    p_run.add_argument("--include-archived", action="store_true", help="包含非 ACTIVE（已归档）用例")
    p_run.add_argument("--fail-on-error", action="store_true", help="任意 L1/L2 失败时返回 exit 1（CI 门禁用）")
    p_run.add_argument("--dry-run", action="store_true", help="只跑用例与打分，不绑定 run 也不写分")
    p_run.add_argument("--offline", action="store_true", help="完全离线模式（不调用 lf trace / lf eval）")
    p_run.add_argument("--pool", help="按 metadata.pool 过滤用例（逗号分隔，如 core,dev）")
    p_run.add_argument(
        "--max-billable-tokens",
        type=int,
        default=DEFAULT_MAX_BILLABLE_TOKENS,
        help="单次运行非缓存计费 Token 熔断上限（仅计未命中缓存的输入 + 输出，默认 5000000，0 表示不限）",
    )
    p_run.add_argument("--trials", type=int, default=1, help="每条用例重复执行轮数（用于 Pass^k 稳定性压测，默认 1）")
    p_run.add_argument("--report-out", help="将 JSON 评估报告写入文件")
    return parser


def main(argv):
    rest, lf_bin_flag, json_flag = split_globals(argv)
    parser = build_parser()
    args = parser.parse_args(rest)
    if lf_bin_flag is not None:
        args.lf_bin = lf_bin_flag
    if json_flag:
        args.json = True
    if args.cmd == "sync-configs":
        return _cmd_sync_configs(args)
    if args.cmd == "score-trace":
        return _cmd_score_trace(args)
    return _cmd_run(args)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
