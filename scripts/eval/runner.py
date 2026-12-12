#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""Pony Agent Harness 评估 Runner（零第三方依赖，复 bin/lf 门面）。

职责边界：
  - 所有 Langfuse 读写全部经由 `.agents/skills/langfuse-eval/bin/lf`（`lf trace` / `lf eval`），
    本脚本不直接碰密钥、不直连 Langfuse HTTP API。
  - 驱动真实 `ponycli` 无头模式（`--output-format jsonl --result-json <path>`）执行任务，
    结合 `lf trace` 拉回的真实观察树运行 L1 规则体检与 L2 确定性验收，最后通过 `lf eval`
    完成 `run bind` 与 `score batch` 落库。

用法示例：
  python3 scripts/eval/runner.py sync-configs
  python3 scripts/eval/runner.py score-trace <trace_id> [--push]
  python3 scripts/eval/runner.py run --dataset pony-harness-core --run r-20261211
  python3 scripts/eval/runner.py run --cases-file scripts/eval/sample-cases.json --dry-run
"""

import argparse
import datetime
import json
import os
import shlex
import subprocess
import sys
import tempfile
import time

SCRIPT_DIR = os.path.dirname(os.path.abspath(__file__))
REPO_ROOT = os.path.abspath(os.path.join(SCRIPT_DIR, "..", ".."))
DEFAULT_LF_BIN = os.path.join(REPO_ROOT, ".agents", "skills", "langfuse-eval", "bin", "lf")
DEFAULT_SCORE_CONFIGS = os.path.join(SCRIPT_DIR, "score-configs.json")

if SCRIPT_DIR not in sys.path:
    sys.path.insert(0, SCRIPT_DIR)

from scoring import evaluate_l1, verify_l2  # noqa: E402


def _eprint(msg):
    sys.stderr.write(f"[eval-runner] {msg}\n")


def _run_lf(lf_bin, sub_args, expect_json=False, check=True):
    cmd = [lf_bin] + list(sub_args)
    proc = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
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


def _resolve_trace_for_session(lf_bin, session_id, retries=5, wait_secs=1.5):
    """按 session_id 轮询 Langfuse 拿到最新 trace_id 与完整 trace 详情。"""
    if not session_id:
        return None, None
    for attempt in range(retries):
        rc, data, _ = _run_lf(
            lf_bin,
            ["trace", "ls", "--session", session_id, "--limit", "5", "--json"],
            expect_json=True,
            check=False,
        )
        rows = (data or {}).get("data") if isinstance(data, dict) else None
        if rc == 0 and isinstance(rows, list) and rows:
            trace_id = rows[0].get("id")
            if trace_id:
                rc2, full, _ = _run_lf(
                    lf_bin,
                    ["trace", "get", trace_id, "--json"],
                    expect_json=True,
                    check=False,
                )
                return trace_id, (full if rc2 == 0 else None)
        if attempt + 1 < retries:
            time.sleep(wait_secs)
    return None, None


def _run_agent_case(agent_bin, prompt, result_path, workspace, permission_mode, timeout_secs):
    """调用无头 ponycli（或兼容的自定义 agent 二进制）并返回 ResultEnvelope 字典。"""
    argv = shlex.split(agent_bin) + [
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

    started = time.monotonic()
    try:
        proc = subprocess.run(
            argv,
            cwd=workspace or REPO_ROOT,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=timeout_secs + 15,
            text=True,
        )
        rc = proc.returncode
        stderr_tail = (proc.stderr or "").strip()[-400:]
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
    l1 = evaluate_l1(args.trace_id, envelope=None, trace=trace)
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
    return 0


def _print_run_summary(report):
    print(f"\n=== Harness Eval Summary: run={report['run_name']} dataset={report['dataset']} ===")
    print(
        f"total={report['summary']['total']}  "
        f"l2_pass={report['summary']['l2_passed']}/{report['summary']['l2_checked']}  "
        f"l1_pass={report['summary']['l1_pass']}  "
        f"l1_warn={report['summary']['l1_warn']}  "
        f"l1_fail={report['summary']['l1_fail']}"
    )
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
            items = json.load(fh)
        dataset_name = args.dataset or os.path.basename(args.cases_file)
    else:
        if not args.dataset:
            _eprint("必须指定 --dataset <name> 或 --cases-file <path>")
            return 2
        _, items, _ = _run_lf(
            args.lf_bin,
            ["eval", "dataset", "pull", args.dataset, "--json"],
            expect_json=True,
        )
        dataset_name = args.dataset

    if not isinstance(items, list) or not items:
        _eprint(f"数据集为空：{dataset_name}")
        return 2

    run_name = args.run or ("eval-" + datetime.datetime.now(datetime.timezone.utc).strftime("%Y%m%dT%H%M%SZ"))
    all_scores = []
    case_reports = []

    with tempfile.TemporaryDirectory(prefix="pony-eval-") as tmpdir:
        for idx, item in enumerate(items, 1):
            item_id = str(item.get("id") or f"item-{idx}")
            prompt = _extract_prompt(item)
            meta = item.get("metadata") if isinstance(item.get("metadata"), dict) else {}
            perm = str(meta.get("permission_mode") or args.permission_mode)
            result_path = os.path.join(tmpdir, f"result-{idx}.json")

            _eprint(f"[{idx}/{len(items)}] running item={item_id}")
            envelope = _run_agent_case(
                args.agent_cmd,
                prompt,
                result_path,
                args.workspace,
                perm,
                args.timeout_secs,
            )
            session_id = str(envelope.get("session_id") or "")
            trace_id = None
            trace_obj = None
            if not args.offline and session_id:
                trace_id, trace_obj = _resolve_trace_for_session(
                    args.lf_bin,
                    session_id,
                    retries=args.trace_retries,
                    wait_secs=args.trace_wait_secs,
                )

            effective_trace_id = trace_id or f"local:{session_id or item_id}"
            l1 = evaluate_l1(effective_trace_id, envelope=envelope, trace=trace_obj)
            l2_passed, l2_reason = verify_l2(item, envelope)

            case_scores = list(l1["scores"])
            if l2_passed is not None:
                case_scores.append(
                    {
                        "traceId": effective_trace_id,
                        "name": "eval.l2.task_pass",
                        "value": 1 if l2_passed else 0,
                        "dataType": "BOOLEAN",
                        "comment": l2_reason,
                    }
                )

            bound = False
            if not args.dry_run and not args.offline and trace_id and args.dataset:
                bind_meta = json.dumps({"runner": "scripts/eval/runner.py", "session_id": session_id})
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

            case_reports.append(
                {
                    "item_id": item_id,
                    "session_id": session_id,
                    "trace_id": trace_id,
                    "bound": bound,
                    "l1_verdict": l1["verdict"],
                    "l1_findings": l1["findings"],
                    "l2_passed": l2_passed,
                    "l2_reason": l2_reason,
                    "metrics": l1["metrics"],
                }
            )

        pushed_scores = 0
        if not args.dry_run and not args.offline and all_scores:
            batch_path = os.path.join(tmpdir, "scores.jsonl")
            with open(batch_path, "w", encoding="utf-8") as fh:
                for rec in all_scores:
                    fh.write(json.dumps(rec, ensure_ascii=False) + "\n")
            _run_lf(args.lf_bin, ["eval", "score", "batch", "--file", batch_path])
            pushed_scores = len(all_scores)

    l2_checked = sum(1 for c in case_reports if c["l2_passed"] is not None)
    l2_passed_cnt = sum(1 for c in case_reports if c["l2_passed"] is True)
    report = {
        "dataset": dataset_name,
        "run_name": run_name,
        "dry_run": bool(args.dry_run or args.offline),
        "pushed_scores": pushed_scores,
        "summary": {
            "total": len(case_reports),
            "l2_checked": l2_checked,
            "l2_passed": l2_passed_cnt,
            "l1_pass": sum(1 for c in case_reports if c["l1_verdict"] == "pass"),
            "l1_warn": sum(1 for c in case_reports if c["l1_verdict"] == "warn"),
            "l1_fail": sum(1 for c in case_reports if c["l1_verdict"] == "fail"),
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
    return 0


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

    p_run = sub.add_parser("run", help="拉取数据集并驱动无头 ponycli 完成评估闭环")
    p_run.add_argument("--dataset", help="Langfuse 数据集名称")
    p_run.add_argument("--cases-file", help="本地 JSON 用例文件（离线演练用）")
    p_run.add_argument("--run", help="本次实验 run 名称（默认 UTC 时间戳）")
    p_run.add_argument("--agent-cmd", default="ponycli", help="无头执行命令（默认 ponycli）")
    p_run.add_argument("--workspace", default=REPO_ROOT, help="传递给 agent 的工作目录")
    p_run.add_argument("--permission-mode", default="read-only", help="默认权限模式（read-only / workspace-write）")
    p_run.add_argument("--timeout-secs", type=int, default=120, help="单条用例超时秒数")
    p_run.add_argument("--trace-retries", type=int, default=5, help="按 session 查 trace 的重试次数")
    p_run.add_argument("--trace-wait-secs", type=float, default=1.5, help="重试间隔秒数")
    p_run.add_argument("--dry-run", action="store_true", help="只跑用例与打分，不绑定 run 也不写分")
    p_run.add_argument("--offline", action="store_true", help="完全离线模式（不调用 lf trace / lf eval）")
    p_run.add_argument("--report-out", help="将 JSON 评估报告写入文件")
    return parser


def main(argv):
    parser = build_parser()
    args = parser.parse_args(argv)
    if args.cmd == "sync-configs":
        return _cmd_sync_configs(args)
    if args.cmd == "score-trace":
        return _cmd_score_trace(args)
    return _cmd_run(args)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
