#!/usr/bin/env python3
"""Phase 4 Stage 1：四维 Diff 与跨模型评测矩阵引擎（零外部依赖）。

支持两种模式：
1) `diff`：对比 baseline 与 candidate 两份 Eval 报告，输出四维变化（L2 质量 / L1 健康 /
   非缓存计费 Token & 缓存命中 / P50 & P95 延迟）及逐题修复/退化明细；可选 `--fail-on-regression`。
2) `matrix`：对比多份模型/配置报告，生成跨模型四维矩阵并标出成本-质量帕累托前沿（Pareto Frontier）。
"""

import argparse
import json
import math
import os
import sys


def _percentile(values, pct):
    if not values:
        return None
    xs = sorted(values)
    if len(xs) == 1:
        return round(xs[0], 3)
    k = (len(xs) - 1) * (pct / 100.0)
    lo = math.floor(k)
    hi = math.ceil(k)
    if lo == hi:
        return round(xs[int(k)], 3)
    return round(xs[lo] + (xs[hi] - xs[lo]) * (k - lo), 3)


def _mean(values, digits=4):
    if not values:
        return None
    return round(sum(values) / len(values), digits)


def _load_report(path):
    with open(path, "r", encoding="utf-8") as fh:
        data = json.load(fh)
    if not isinstance(data, dict) or not isinstance(data.get("cases"), list):
        raise ValueError(f"非法评测报告格式（缺少 cases 列表）：{path}")
    return data


def summarize_report(report, label=None):
    """将单份 runner.py 报告聚合为四维标准摘要。"""
    s = report.get("summary") or {}
    cases = report.get("cases") or []
    total = int(s.get("total", len(cases)))
    l2_checked = int(s.get("l2_checked", 0))
    l2_passed = int(s.get("l2_passed", 0))
    l2_rate = round(l2_passed / l2_checked, 4) if l2_checked > 0 else None

    l1_pass = int(s.get("l1_pass", 0))
    l1_warn = int(s.get("l1_warn", 0))
    l1_fail = int(s.get("l1_fail", 0))

    durations = []
    cache_ratios = []
    err_rates = []
    tool_counts = []
    total_tokens_sum = 0
    policy_denied_total = 0

    for c in cases:
        m = c.get("metrics") or {}
        if isinstance(m.get("duration_secs"), (int, float)):
            durations.append(float(m["duration_secs"]))
        if isinstance(m.get("cache_hit_ratio"), (int, float)):
            cache_ratios.append(float(m["cache_hit_ratio"]))
        if isinstance(m.get("tool_error_rate"), (int, float)):
            err_rates.append(float(m["tool_error_rate"]))
        if isinstance(m.get("tool_count"), (int, float)):
            tool_counts.append(float(m["tool_count"]))
        if isinstance(m.get("total_tokens"), (int, float)):
            total_tokens_sum += int(m["total_tokens"])
        if isinstance(m.get("policy_denied_count"), (int, float)):
            policy_denied_total += int(m["policy_denied_count"])

    billable = int(s.get("billable_tokens_total", 0))
    trials = int(s.get("trials", 1) or 1)
    pass_all_k = s.get("pass_all_k_count")

    return {
        "label": label or str(report.get("run_name") or report.get("run") or "unknown"),
        "dataset": str(report.get("dataset") or "-"),
        "total": total,
        "trials": trials,
        "l2_passed": l2_passed,
        "l2_checked": l2_checked,
        "l2_pass_rate": l2_rate,
        "pass_all_k_count": pass_all_k,
        "l1_pass": l1_pass,
        "l1_warn": l1_warn,
        "l1_fail": l1_fail,
        "avg_tool_error_rate": _mean(err_rates, 4),
        "avg_tool_count": _mean(tool_counts, 2),
        "policy_denied_total": policy_denied_total,
        "billable_tokens_total": billable,
        "total_tokens_sum": total_tokens_sum,
        "avg_cache_hit_ratio": _mean(cache_ratios, 4),
        "p50_duration_secs": _percentile(durations, 50),
        "p95_duration_secs": _percentile(durations, 95),
    }


def _l1_rank(verdict):
    return {"pass": 2, "warn": 1, "fail": 0}.get(str(verdict or "").lower(), -1)


def _case_status_delta(base_case, cand_case):
    b_l2 = base_case.get("l2_passed")
    c_l2 = cand_case.get("l2_passed")
    b_l1 = _l1_rank(base_case.get("l1_verdict"))
    c_l1 = _l1_rank(cand_case.get("l1_verdict"))

    if b_l2 is True and c_l2 is False:
        return "regressed"
    if b_l2 is False and c_l2 is True:
        return "improved"
    if c_l1 < b_l1:
        return "regressed"
    if c_l1 > b_l1:
        return "improved"

    # 4D 性能/成本/稳定性显著退化检测（不误伤微小波动）
    bm = base_case.get("metrics") or {}
    cm = cand_case.get("metrics") or {}
    b_cache = bm.get("cache_hit_ratio")
    c_cache = cm.get("cache_hit_ratio")
    if isinstance(b_cache, (int, float)) and not isinstance(b_cache, bool) and isinstance(c_cache, (int, float)) and not isinstance(c_cache, bool) and (b_cache - c_cache) >= 0.25:
        return "regressed"
    b_err = bm.get("tool_error_rate")
    c_err = cm.get("tool_error_rate")
    if isinstance(b_err, (int, float)) and not isinstance(b_err, bool) and isinstance(c_err, (int, float)) and not isinstance(c_err, bool) and (c_err - b_err) >= 0.25:
        return "regressed"
    b_tok = bm.get("total_tokens")
    c_tok = cm.get("total_tokens")
    if isinstance(b_tok, (int, float)) and not isinstance(b_tok, bool) and isinstance(c_tok, (int, float)) and not isinstance(c_tok, bool) and b_tok >= 2000 and c_tok >= b_tok * 2.0:
        return "regressed"
    return "unchanged"


def compute_diff(baseline_report, candidate_report, base_label=None, cand_label=None):
    """计算两份报告的四维 Diff 与逐题变化。"""
    base_sum = summarize_report(baseline_report, label=base_label or "baseline")
    cand_sum = summarize_report(candidate_report, label=cand_label or "candidate")

    def _num_delta(key):
        bv = base_sum.get(key)
        cv = cand_sum.get(key)
        if bv is None or cv is None:
            return None
        return round(cv - bv, 4)

    base_map = {str(c.get("item_id")): c for c in (baseline_report.get("cases") or [])}
    cand_map = {str(c.get("item_id")): c for c in (candidate_report.get("cases") or [])}

    improved = []
    regressed = []
    unchanged = []
    baseline_only = sorted(set(base_map) - set(cand_map))
    candidate_only = sorted(set(cand_map) - set(base_map))

    for item_id in sorted(set(base_map) & set(cand_map)):
        bc = base_map[item_id]
        cc = cand_map[item_id]
        status = _case_status_delta(bc, cc)
        bm = bc.get("metrics") or {}
        cm = cc.get("metrics") or {}
        row = {
            "item_id": item_id,
            "status": status,
            "baseline": {
                "l2_passed": bc.get("l2_passed"),
                "l1_verdict": bc.get("l1_verdict"),
                "tool_count": bm.get("tool_count"),
                "tool_error_rate": bm.get("tool_error_rate"),
                "total_tokens": bm.get("total_tokens"),
                "duration_secs": bm.get("duration_secs"),
            },
            "candidate": {
                "l2_passed": cc.get("l2_passed"),
                "l1_verdict": cc.get("l1_verdict"),
                "tool_count": cm.get("tool_count"),
                "tool_error_rate": cm.get("tool_error_rate"),
                "total_tokens": cm.get("total_tokens"),
                "duration_secs": cm.get("duration_secs"),
            },
        }
        if status == "improved":
            improved.append(row)
        elif status == "regressed":
            regressed.append(row)
        else:
            unchanged.append(row)

    return {
        "baseline": base_sum,
        "candidate": cand_sum,
        "deltas": {
            "l2_pass_rate": _num_delta("l2_pass_rate"),
            "l1_pass": _num_delta("l1_pass"),
            "l1_warn": _num_delta("l1_warn"),
            "l1_fail": _num_delta("l1_fail"),
            "avg_tool_error_rate": _num_delta("avg_tool_error_rate"),
            "billable_tokens_total": _num_delta("billable_tokens_total"),
            "avg_cache_hit_ratio": _num_delta("avg_cache_hit_ratio"),
            "p50_duration_secs": _num_delta("p50_duration_secs"),
            "p95_duration_secs": _num_delta("p95_duration_secs"),
        },
        "counts": {
            "shared": len(improved) + len(regressed) + len(unchanged),
            "improved": len(improved),
            "regressed": len(regressed),
            "unchanged": len(unchanged),
            "baseline_only": len(baseline_only),
            "candidate_only": len(candidate_only),
        },
        "improved": improved,
        "regressed": regressed,
        "unchanged": unchanged,
        "baseline_only": baseline_only,
        "candidate_only": candidate_only,
    }


def compute_matrix(labeled_reports):
    """构建跨模型/多版本四维矩阵并计算帕累托前沿（质量高、计费 Token 低、P95 延迟低）。"""
    rows = [summarize_report(rep, label=lbl) for lbl, rep in labeled_reports]

    def _quality(r):
        return r["l2_pass_rate"] if r["l2_pass_rate"] is not None else -1.0

    def _cost(r):
        return float(r["billable_tokens_total"])

    def _latency(r):
        return float(r["p95_duration_secs"]) if r["p95_duration_secs"] is not None else float("inf")

    for i, r in enumerate(rows):
        dominated_by = []
        for j, o in enumerate(rows):
            if i == j:
                continue
            no_worse = _quality(o) >= _quality(r) and _cost(o) <= _cost(r) and _latency(o) <= _latency(r)
            strictly_better = (
                _quality(o) > _quality(r) or _cost(o) < _cost(r) or _latency(o) < _latency(r)
            )
            if no_worse and strictly_better:
                dominated_by.append(o["label"])
        r["pareto_optimal"] = len(dominated_by) == 0
        r["dominated_by"] = dominated_by

    rows.sort(key=lambda r: (-_quality(r), _cost(r), _latency(r)))
    frontier = [r["label"] for r in rows if r["pareto_optimal"]]
    return {"rows": rows, "pareto_frontier": frontier}


def _fmt_pct(v):
    return "-" if v is None else f"{v * 100:.1f}%"


def _fmt_num(v, suffix=""):
    return "-" if v is None else f"{v}{suffix}"


def _fmt_delta_pp(v):
    return "-" if v is None else f"{v * 100:+.1f}pp"


def _fmt_delta_secs(v):
    return "-" if v is None else f"{v:+.3f}s"


def render_diff_markdown(diff):
    b = diff["baseline"]
    c = diff["candidate"]
    d = diff["deltas"]
    lines = [
        f"## 四维 Eval Diff：`{b['label']}` → `{c['label']}`",
        "",
        "| 维度指标 | Baseline | Candidate | 变化 |",
        "| :--- | :---: | :---: | :---: |",
        f"| L2 通过率 | {b['l2_passed']}/{b['l2_checked']} ({_fmt_pct(b['l2_pass_rate'])}) | "
        f"{c['l2_passed']}/{c['l2_checked']} ({_fmt_pct(c['l2_pass_rate'])}) | "
        f"{_fmt_delta_pp(d['l2_pass_rate'])} |",
        f"| L1 (pass/warn/fail) | {b['l1_pass']}/{b['l1_warn']}/{b['l1_fail']} | "
        f"{c['l1_pass']}/{c['l1_warn']}/{c['l1_fail']} | "
        f"pass {d['l1_pass']:+d}, warn {d['l1_warn']:+d}, fail {d['l1_fail']:+d} |",
        f"| 平均工具报错率 | {_fmt_pct(b['avg_tool_error_rate'])} | {_fmt_pct(c['avg_tool_error_rate'])} | "
        f"{_fmt_delta_pp(d['avg_tool_error_rate'])} |",
        f"| 非缓存计费 Token | {b['billable_tokens_total']} | {c['billable_tokens_total']} | "
        f"{d['billable_tokens_total']:+d} |",
        f"| 平均缓存命中率 | {_fmt_pct(b['avg_cache_hit_ratio'])} | {_fmt_pct(c['avg_cache_hit_ratio'])} | "
        f"{_fmt_delta_pp(d['avg_cache_hit_ratio'])} |",
        f"| 耗时 P50 / P95 | {_fmt_num(b['p50_duration_secs'], 's')} / {_fmt_num(b['p95_duration_secs'], 's')} | "
        f"{_fmt_num(c['p50_duration_secs'], 's')} / {_fmt_num(c['p95_duration_secs'], 's')} | "
        f"P95 {_fmt_delta_secs(d['p95_duration_secs'])} |",
        "",
        f"逐题变化：共同 {diff['counts']['shared']} 题（提升 **{diff['counts']['improved']}** / "
        f"退化 **{diff['counts']['regressed']}** / 持平 {diff['counts']['unchanged']}）",
    ]
    if diff["improved"]:
        lines.append("")
        lines.append("### 提升用例")
        for r in diff["improved"]:
            lines.append(
                f"- `{r['item_id']}`：L2 `{r['baseline']['l2_passed']}` → `{r['candidate']['l2_passed']}`，"
                f"L1 `{r['baseline']['l1_verdict']}` → `{r['candidate']['l1_verdict']}`，"
                f"工具 `{r['baseline']['tool_count']}` → `{r['candidate']['tool_count']}`"
            )
    if diff["regressed"]:
        lines.append("")
        lines.append("### 退化用例（需关注）")
        for r in diff["regressed"]:
            lines.append(
                f"- `{r['item_id']}`：L2 `{r['baseline']['l2_passed']}` → `{r['candidate']['l2_passed']}`，"
                f"L1 `{r['baseline']['l1_verdict']}` → `{r['candidate']['l1_verdict']}`"
            )
    return "\n".join(lines) + "\n"


def render_matrix_markdown(matrix):
    lines = [
        "## 跨模型 / 多版本四维评测矩阵（帕累托分析）",
        "",
        "| 模型/版本 | L2 通过率 | L1 (p/w/f) | 非缓存计费 Token | 缓存命中 | P50 / P95 耗时 | 帕累托前沿 |",
        "| :--- | :---: | :---: | :---: | :---: | :---: | :---: |",
    ]
    for r in matrix["rows"]:
        tag = "**YES**" if r["pareto_optimal"] else f"no (dominated by {', '.join(r['dominated_by'])})"
        lines.append(
            f"| `{r['label']}` | {r['l2_passed']}/{r['l2_checked']} ({_fmt_pct(r['l2_pass_rate'])}) | "
            f"{r['l1_pass']}/{r['l1_warn']}/{r['l1_fail']} | {r['billable_tokens_total']} | "
            f"{_fmt_pct(r['avg_cache_hit_ratio'])} | "
            f"{_fmt_num(r['p50_duration_secs'], 's')} / {_fmt_num(r['p95_duration_secs'], 's')} | {tag} |"
        )
    lines.append("")
    lines.append(f"帕累托最优集合：{', '.join(f'`{x}`' for x in matrix['pareto_frontier']) or '-'}")
    return "\n".join(lines) + "\n"


def _parse_labeled_spec(spec):
    if "=" in spec:
        label, path = spec.split("=", 1)
        return label.strip(), path.strip()
    return os.path.splitext(os.path.basename(spec))[0], spec.strip()


def _write_output(text, out_path):
    if out_path:
        parent = os.path.dirname(os.path.abspath(out_path))
        if parent:
            os.makedirs(parent, exist_ok=True)
        with open(out_path, "w", encoding="utf-8") as fh:
            fh.write(text)
    else:
        sys.stdout.write(text)


def main(argv=None):
    parser = argparse.ArgumentParser(prog="eval-compare", description="四维 Eval Diff 与跨模型矩阵对比引擎")
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_diff = sub.add_parser("diff", help="对比 baseline 与 candidate 报告")
    p_diff.add_argument("--baseline", required=True, help="基线报告 JSON 路径")
    p_diff.add_argument("--candidate", required=True, help="候选报告 JSON 路径")
    p_diff.add_argument("--baseline-label", default=None)
    p_diff.add_argument("--candidate-label", default=None)
    p_diff.add_argument("--format", choices=["md", "json"], default="md")
    p_diff.add_argument("--out", default=None, help="写入输出文件路径（默认 stdout）")
    p_diff.add_argument("--fail-on-regression", action="store_true", help="若存在退化用例则返回 exit 1")

    p_mat = sub.add_parser("matrix", help="跨模型/多报告四维矩阵与帕累托前沿")
    p_mat.add_argument("--reports", nargs="+", required=True, help="格式：label=path.json 或 path.json")
    p_mat.add_argument("--format", choices=["md", "json"], default="md")
    p_mat.add_argument("--out", default=None, help="写入输出文件路径（默认 stdout）")

    args = parser.parse_args(argv)
    if args.cmd == "diff":
        diff = compute_diff(
            _load_report(args.baseline),
            _load_report(args.candidate),
            base_label=args.baseline_label,
            cand_label=args.candidate_label,
        )
        out = json.dumps(diff, ensure_ascii=False, indent=2) + "\n" if args.format == "json" else render_diff_markdown(diff)
        _write_output(out, args.out)
        if args.fail_on_regression and diff["counts"]["regressed"] > 0:
            return 1
        return 0

    labeled = []
    for spec in args.reports:
        lbl, path = _parse_labeled_spec(spec)
        labeled.append((lbl, _load_report(path)))
    mat = compute_matrix(labeled)
    out = json.dumps(mat, ensure_ascii=False, indent=2) + "\n" if args.format == "json" else render_matrix_markdown(mat)
    _write_output(out, args.out)
    return 0


if __name__ == "__main__":
    sys.exit(main())
