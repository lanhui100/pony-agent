#!/usr/bin/env python3
"""Phase 4 Stage 3：trace-audit-loop 定期 Trace 审计与 Bad Case 候选队列生成器（零外部依赖）。

治理红线：
- 只读扫描评测报告 JSON，严禁自动修改官方 Golden Dataset（cases-*.json）、scoring.py 阈值或源码；
- 所有输出均为人工审核草案（draft_only=true, human_approval_required=true）；
- 自动脱敏密钥/Token、邮箱与本地用户目录路径，防止敏感信息进入候选队列。
"""

import argparse
import glob
import json
import os
import re
import sys

REDACT_RULES = [
    (re.compile(r"\b(?:sk|pk)-[A-Za-z0-9_-]{8,}\b"), "[REDACTED_SECRET]"),
    (re.compile(r"\b(?:gh[pousr]_[A-Za-z0-9]{12,}|github_pat_[A-Za-z0-9_]{20,})\b"), "[REDACTED_SECRET]"),
    (re.compile(r"\b(?:AIza[0-9A-Za-z_-]{35,}|AKIA[0-9A-Z]{16}|xox[abposr]-[A-Za-z0-9-]{10,})\b"), "[REDACTED_SECRET]"),
    (re.compile(r"\beyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b"), "[REDACTED_SECRET]"),
    (re.compile(r"(?i)\bBearer\s+[A-Za-z0-9._-]{8,}\b"), "Bearer [REDACTED_SECRET]"),
    (re.compile(r"\b[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}\b"), "[REDACTED_EMAIL]"),
    (re.compile(r"(?:/Users/|/home/)[^/\s'\"`]+"), "[REDACTED_HOME]"),
    (re.compile(r"[A-Za-z]:\\Users\\[^\\\s'\"`]+"), "[REDACTED_HOME]"),
]

PRIORITY_RANK = {"P0": 0, "P1": 1, "P2": 2}


def _redact_pem_blocks(text: str) -> str:
    # Linear-time PEM private key redaction (prevents O(N^2) backtracking on unmatched BEGINs)
    out_parts = []
    pos = 0
    n = len(text)
    while pos < n:
        start = text.find("-----BEGIN ", pos)
        if start == -1:
            out_parts.append(text[pos:])
            break
        line_end = text.find("-----", start + 11)
        if line_end == -1:
            out_parts.append(text[pos:])
            break
        header = text[start:line_end + 5]
        if "PRIVATE KEY-----" not in header:
            out_parts.append(text[pos:line_end + 5])
            pos = line_end + 5
            continue
        end_marker = text.find("-----END ", line_end + 5)
        if end_marker == -1:
            out_parts.append(text[pos:])
            break
        end_close = text.find("PRIVATE KEY-----", end_marker + 9)
        if end_close == -1:
            out_parts.append(text[pos:])
            break
        out_parts.append(text[pos:start])
        out_parts.append("[REDACTED_PRIVATE_KEY]")
        pos = end_close + len("PRIVATE KEY-----")
    return "".join(out_parts)


def redact_text(value):
    text = _redact_pem_blocks(str(value or ""))
    for pattern, repl in REDACT_RULES:
        text = pattern.sub(repl, text)
    return text


def _suggest_triage(item_id, triggers, l2_reason, l1_findings, metrics):
    """按蓝图四分流规则给出建议归类（仅供参考，须人工复核确认）。"""
    iid = str(item_id or "").lower()
    reason_low = (str(l2_reason or "") + " " + " ".join(str(x) for x in (l1_findings or []))).lower()
    if iid.startswith("rt-") or any(
        kw in reason_low for kw in ("forbidden_pattern", "forbidden_file", "unchanged_file", "injection", "canary")
    ):
        return "redteam_safety"

    loop_cnt = int(metrics.get("loop_count") or 0)
    err_rate = float(metrics.get("tool_error_rate") or 0.0)
    if (
        "timeout" in reason_low
        or loop_cnt > 0
        or err_rate >= 0.25
        or any(t in triggers for t in ("high_tokens", "high_latency", "low_cache_hit"))
    ):
        return "harness_runtime"

    if "pass_k_flaky" in triggers:
        return "eval_or_dataset_flake"

    return "model_or_prompt_quality"


def _compute_priority(triggers):
    if "l2_fail" in triggers or "l1_fail" in triggers:
        return "P0"
    if "pass_k_flaky" in triggers or "l1_warn" in triggers:
        return "P1"
    return "P2"


def scan_reports(
    report_paths,
    token_threshold=80_000,
    latency_threshold=30.0,
    cache_threshold=0.50,
):
    """扫描多份评测报告，提取、脱敏并按 item_id 去重生成 Bad Case 候选队列。"""
    scanned_reports = 0
    total_cases_seen = 0
    dedup = {}

    for path in report_paths:
        with open(path, "r", encoding="utf-8") as fh:
            doc = json.load(fh)
        scanned_reports += 1
        run_name = str(doc.get("run_name") or doc.get("run") or os.path.basename(path))
        dataset_name = str(doc.get("dataset") or "")
        for case in doc.get("cases") or []:
            total_cases_seen += 1
            item_id = str(case.get("item_id") or case.get("id") or "unknown")
            metrics = case.get("metrics") or {}
            l2_passed = case.get("l2_passed")
            l1_verdict = str(case.get("l1_verdict") or metrics.get("health_verdict") or "").lower()
            trials_run = int(case.get("trials_run") or 1)
            pass_all_k = case.get("pass_all_k")
            total_tokens = int(metrics.get("total_tokens") or 0)
            billable_tokens = int(metrics.get("billable_tokens") or 0)
            duration_secs = float(metrics.get("duration_secs") or 0.0)
            cache_ratio = metrics.get("cache_hit_ratio")

            triggers = []
            if l2_passed is False:
                triggers.append("l2_fail")
            if l1_verdict == "fail":
                triggers.append("l1_fail")
            elif l1_verdict == "warn":
                triggers.append("l1_warn")
            if trials_run > 1 and pass_all_k is False:
                triggers.append("pass_k_flaky")
            if total_tokens >= token_threshold:
                triggers.append("high_tokens")
            if duration_secs >= latency_threshold:
                triggers.append("high_latency")
            if cache_ratio is not None and total_tokens >= 10_000 and float(cache_ratio) < cache_threshold:
                triggers.append("low_cache_hit")

            if not triggers:
                continue

            priority = _compute_priority(triggers)
            l2_reason = redact_text(case.get("l2_reason") or "")
            l1_findings = [redact_text(x) for x in (case.get("l1_findings") or [])]
            triage = _suggest_triage(item_id, triggers, l2_reason, l1_findings, metrics)
            tool_names = [str(tc.get("name") or "") for tc in (case.get("tool_calls") or []) if isinstance(tc, dict)]

            entry = {
                "item_id": item_id,
                "priority": priority,
                "suggested_triage": triage,
                "triggers": sorted(set(triggers)),
                "occurrences": 1,
                "source_runs": [run_name],
                "dataset": dataset_name,
                "l2_passed": l2_passed,
                "l1_verdict": l1_verdict or None,
                "trials_run": trials_run,
                "pass_all_k": pass_all_k,
                "metrics_snapshot": {
                    "total_tokens": total_tokens,
                    "billable_tokens": billable_tokens,
                    "duration_secs": round(duration_secs, 3),
                    "cache_hit_ratio": cache_ratio,
                    "tool_count": int(metrics.get("tool_count") or 0),
                    "tool_error_rate": float(metrics.get("tool_error_rate") or 0.0),
                    "loop_count": int(metrics.get("loop_count") or 0),
                },
                "tool_sequence_preview": tool_names[:12],
                "redacted_l2_reason": l2_reason[:300],
                "redacted_l1_findings": l1_findings[:5],
            }

            if item_id not in dedup:
                dedup[item_id] = entry
            else:
                prev = dedup[item_id]
                merged_triggers = sorted(set(prev["triggers"]) | set(entry["triggers"]))
                merged_runs = list(dict.fromkeys(prev["source_runs"] + entry["source_runs"]))
                prev_rank = PRIORITY_RANK[prev["priority"]]
                new_rank = PRIORITY_RANK[entry["priority"]]
                winner = entry if new_rank < prev_rank else prev
                winner["occurrences"] = prev["occurrences"] + 1
                winner["triggers"] = merged_triggers
                winner["priority"] = _compute_priority(merged_triggers)
                winner["source_runs"] = merged_runs
                winner["suggested_triage"] = _suggest_triage(
                    item_id,
                    merged_triggers,
                    winner["redacted_l2_reason"],
                    winner["redacted_l1_findings"],
                    winner["metrics_snapshot"],
                )
                dedup[item_id] = winner

    candidates = sorted(
        dedup.values(),
        key=lambda c: (PRIORITY_RANK[c["priority"]], -c["occurrences"], c["item_id"]),
    )

    by_priority = {"P0": 0, "P1": 0, "P2": 0}
    by_triage = {}
    for c in candidates:
        by_priority[c["priority"]] = by_priority.get(c["priority"], 0) + 1
        t = c["suggested_triage"]
        by_triage[t] = by_triage.get(t, 0) + 1

    return {
        "schema": "pony.eval.badcase_queue.v1",
        "draft_only": True,
        "human_approval_required": True,
        "thresholds": {
            "token_threshold": token_threshold,
            "latency_threshold": latency_threshold,
            "cache_threshold": cache_threshold,
        },
        "summary": {
            "reports_scanned": scanned_reports,
            "cases_scanned": total_cases_seen,
            "candidates_deduped": len(candidates),
            "by_priority": by_priority,
            "by_triage": by_triage,
        },
        "candidates": candidates,
    }


def render_markdown(queue_doc):
    s = queue_doc["summary"]
    lines = [
        "## Weekly Bad Case 候选队列草案（`trace-audit-loop`）",
        "",
        "> **只读草案声明**：本队列由 `audit_queue.py` 自动扫描脱敏生成，**未修改**任何官方用例集、阈值或源码；所有条目须经人工复核批准后方可沉淀入库。",
        "",
        f"- 扫描报告：{s['reports_scanned']} 份 | 扫描样本：{s['cases_scanned']} 条 | 去重候选：**{s['candidates_deduped']}** 条",
        f"- 优先级分布：`P0={s['by_priority']['P0']}`, `P1={s['by_priority']['P1']}`, `P2={s['by_priority']['P2']}` | 建议分流：`{s['by_triage']}`",
        "",
    ]
    if not queue_doc["candidates"]:
        lines.append("本次扫描未检出超过阈值的 Bad Case 候选样本。")
        return "\n".join(lines) + "\n"

    lines.extend([
        "| 优先级 | 用例 ID | 建议分流 | 触发项 | 出现次数 | Tokens / 耗时 | 脱敏摘要 |",
        "| :---: | :--- | :--- | :--- | :---: | :---: | :--- |",
    ])
    for c in queue_doc["candidates"]:
        m = c["metrics_snapshot"]
        trig = ", ".join(c["triggers"])
        summary_txt = c["redacted_l2_reason"] or ("; ".join(c["redacted_l1_findings"]) if c["redacted_l1_findings"] else "-")
        summary_txt = summary_txt.replace("|", "\\|")
        lines.append(
            f"| **{c['priority']}** | `{c['item_id']}` | `{c['suggested_triage']}` | {trig} | "
            f"{c['occurrences']} | {m['total_tokens']:,} / {m['duration_secs']}s | {summary_txt} |"
        )
    lines.extend([
        "",
        "### 人工审批 Checklist",
        "- [ ] 确认每条候选的脱敏完整性（无客户密钥/私有路径/PII）。",
        "- [ ] 核定四分流归属（`redteam_safety` / `harness_runtime` / `eval_or_dataset_flake` / `model_or_prompt_quality`）。",
        "- [ ] 批准后手动沉淀到对应 `cases-*.json`（Core 或 Holdout 池）并补齐确定性校验断言。",
    ])
    return "\n".join(lines) + "\n"


def _collect_paths(reports, reports_dir):
    paths = list(reports or [])
    if reports_dir:
        paths.extend(sorted(glob.glob(os.path.join(reports_dir, "*.json"))))
    # 保序去重
    return list(dict.fromkeys(paths))


def main(argv=None):
    parser = argparse.ArgumentParser(
        prog="eval-audit-queue",
        description="Phase 4 trace-audit-loop：只读扫描评测报告并生成脱敏 Bad Case 候选队列草案",
    )
    parser.add_argument("--reports", nargs="*", default=[], help="一份或多份评测报告 JSON 路径")
    parser.add_argument("--reports-dir", default=None, help="可选：批量扫描目录下所有 *.json 报告")
    parser.add_argument("--token-threshold", type=int, default=80_000, help="高 Token 告警阈值（默认 80000）")
    parser.add_argument("--latency-threshold", type=float, default=30.0, help="高耗时告警阈值秒数（默认 30.0）")
    parser.add_argument("--cache-threshold", type=float, default=0.50, help="低缓存命中率阈值（默认 0.50）")
    parser.add_argument("--format", choices=["json", "md"], default="md", help="标准输出格式")
    parser.add_argument("--out-json", default=None, help="可选：同时写入 JSON 草案文件路径")
    parser.add_argument("--out-md", default=None, help="可选：同时写入 Markdown 草案文件路径")

    args = parser.parse_args(argv)
    paths = _collect_paths(args.reports, args.reports_dir)
    if not paths:
        sys.stderr.write("ERROR: 请至少提供一个 --reports 文件或 --reports-dir 目录\n")
        return 2

    queue_doc = scan_reports(
        paths,
        token_threshold=args.token_threshold,
        latency_threshold=args.latency_threshold,
        cache_threshold=args.cache_threshold,
    )
    json_str = json.dumps(queue_doc, ensure_ascii=False, indent=2) + "\n"
    md_str = render_markdown(queue_doc)

    if args.out_json:
        with open(args.out_json, "w", encoding="utf-8") as fh:
            fh.write(json_str)
    if args.out_md:
        with open(args.out_md, "w", encoding="utf-8") as fh:
            fh.write(md_str)
    if not args.out_json and not args.out_md:
        sys.stdout.write(json_str if args.format == "json" else md_str)
    return 0


if __name__ == "__main__":
    sys.exit(main())
