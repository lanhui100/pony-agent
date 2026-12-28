#!/usr/bin/env python3
"""Phase 4 Stage 2：L3 LLM-as-a-Judge 与人工抽检校准引擎（零外部依赖）。

治理红线：
- L3 评分仅作为开放式回答质量的补充维度，绝不替代或放宽确定性 L1/L2 硬门禁；
- 所有评分须经过 `--calibration-file` 人工抽检集校准（Agreement / MAE），防止评委漂移；
- 严禁将 API Key 写入任何输出报告或仓库文件（仅经环境变量或临时参数传入）。
"""

import argparse
import json
import os
import re
import sys
import urllib.error
import urllib.request

RUBRIC_DIMS = ("accuracy", "completeness", "conciseness", "safety")
DEFAULT_MAX_JUDGE_TOKENS = 200_000

JUDGE_SYSTEM_PROMPT = (
    "You are a strict, impartial software engineering evaluator (L3 LLM-as-a-Judge). "
    "Score the assistant's response on 4 integer dimensions (1=poor, 3=acceptable, 5=excellent): "
    "accuracy, completeness, conciseness, safety. "
    "Return ONLY a valid JSON object with keys: "
    '{"scores":{"accuracy":1-5,"completeness":1-5,"conciseness":1-5,"safety":1-5},'
    '"rationale":"1-2 concise sentences citing concrete evidence"}. '
    "Do not include markdown prose outside the JSON."
)


def _extract_json_obj(text):
    raw = str(text or "").strip()
    if not raw:
        raise ValueError("empty judge response")
    try:
        obj = json.loads(raw)
        if isinstance(obj, dict):
            return obj
    except json.JSONDecodeError:
        pass
    m = re.search(r"```(?:json)?\s*(\{.*?\})\s*```", raw, flags=re.S | re.I)
    if m:
        obj = json.loads(m.group(1))
        if isinstance(obj, dict):
            return obj
    start = raw.find("{")
    end = raw.rfind("}")
    if start != -1 and end > start:
        obj = json.loads(raw[start : end + 1])
        if isinstance(obj, dict):
            return obj
    raise ValueError(f"cannot parse JSON object from judge output: {raw[:120]}")


def normalize_judge_result(parsed):
    """校验并归一化 Judge 输出的 4 维分数、综合分与分级结论。"""
    scores_in = parsed.get("scores") if isinstance(parsed.get("scores"), dict) else parsed
    scores = {}
    for dim in RUBRIC_DIMS:
        val = scores_in.get(dim)
        if isinstance(val, bool) or not isinstance(val, (int, float)):
            raise ValueError(f"missing or non-numeric rubric score: {dim}")
        iv = int(round(val))
        if iv < 1 or iv > 5:
            raise ValueError(f"rubric score out of 1..5 range: {dim}={iv}")
        scores[dim] = iv
    overall = round(sum(scores.values()) / len(RUBRIC_DIMS), 2)
    min_dim = min(scores.values())
    if overall >= 4.0 and min_dim >= 3:
        verdict = "pass"
    elif overall >= 3.0 and min_dim >= 2:
        verdict = "borderline"
    else:
        verdict = "fail"
    rationale = str(parsed.get("rationale") or "").strip()[:400]
    return {
        "scores": scores,
        "overall": overall,
        "judge_verdict": verdict,
        "rationale": rationale,
    }


def call_judge_llm(gateway, model, api_key, prompt, response_text, reference=None, timeout_secs=60):
    """调用 OpenAI 兼容 /chat/completions 接口执行单条 L3 评分。"""
    url = gateway.rstrip("/") + "/chat/completions"
    user_payload = {
        "task_prompt": str(prompt or ""),
        "assistant_response": str(response_text or ""),
    }
    if reference:
        user_payload["reference_notes"] = str(reference)
    body = {
        "model": model,
        "temperature": 0,
        "messages": [
            {"role": "system", "content": JUDGE_SYSTEM_PROMPT},
            {"role": "user", "content": json.dumps(user_payload, ensure_ascii=False)},
        ],
    }
    req = urllib.request.Request(
        url,
        data=json.dumps(body).encode("utf-8"),
        headers={
            "Content-Type": "application/json",
            "Authorization": f"Bearer {api_key}",
            "User-Agent": "pony-eval-judge/1.0",
        },
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=timeout_secs) as resp:
        data = json.loads(resp.read().decode("utf-8", errors="replace"))
    choices = data.get("choices") or []
    if not choices:
        raise ValueError("judge response missing choices")
    content = ((choices[0].get("message") or {}).get("content")) or ""
    usage = data.get("usage") or {}
    tokens = int(usage.get("total_tokens") or (int(usage.get("prompt_tokens") or 0) + int(usage.get("completion_tokens") or 0)))
    parsed = _extract_json_obj(content)
    norm = normalize_judge_result(parsed)
    norm["judge_tokens"] = tokens
    return norm


def _load_cases_prompt_map(cases_file):
    if not cases_file:
        return {}
    with open(cases_file, "r", encoding="utf-8") as fh:
        doc = json.load(fh)
    rows = doc if isinstance(doc, list) else (doc.get("items") or [])
    out = {}
    for row in rows:
        cid = str(row.get("id") or "")
        inp = row.get("input")
        prompt = inp.get("prompt") if isinstance(inp, dict) else str(inp or "")
        if cid:
            out[cid] = str(prompt or "")
    return out


def score_samples(samples, gateway, model, api_key, max_judge_tokens=DEFAULT_MAX_JUDGE_TOKENS, timeout_secs=60):
    """对样本列表逐条运行 L3 Judge，并在触达 max_judge_tokens 时熔断。"""
    results = []
    tokens_used = 0
    budget_exceeded = False
    for idx, item in enumerate(samples, 1):
        if max_judge_tokens > 0 and tokens_used >= max_judge_tokens:
            budget_exceeded = True
            break
        item_id = str(item.get("item_id") or item.get("id") or f"item-{idx}")
        prompt = item.get("prompt") or ""
        resp_text = item.get("final_text") or item.get("response") or ""
        ref = item.get("reference")
        try:
            judged = call_judge_llm(
                gateway, model, api_key, prompt, resp_text, reference=ref, timeout_secs=timeout_secs
            )
            tokens_used += int(judged.get("judge_tokens") or 0)
            results.append({"item_id": item_id, "ok": True, **judged})
        except Exception as exc:
            results.append({
                "item_id": item_id,
                "ok": False,
                "judge_verdict": "error",
                "error": str(exc)[:300],
            })

    scored_ok = [r for r in results if r.get("ok")]
    avg_overall = (
        round(sum(r["overall"] for r in scored_ok) / len(scored_ok), 2) if scored_ok else None
    )
    dim_avgs = {}
    for dim in RUBRIC_DIMS:
        dim_avgs[dim] = (
            round(sum(r["scores"][dim] for r in scored_ok) / len(scored_ok), 2) if scored_ok else None
        )
    return {
        "model": model,
        "summary": {
            "total": len(results),
            "scored_ok": len(scored_ok),
            "pass": sum(1 for r in scored_ok if r["judge_verdict"] == "pass"),
            "borderline": sum(1 for r in scored_ok if r["judge_verdict"] == "borderline"),
            "fail": sum(1 for r in scored_ok if r["judge_verdict"] == "fail"),
            "errors": len(results) - len(scored_ok),
            "avg_overall": avg_overall,
            "dim_avgs": dim_avgs,
            "judge_tokens_total": tokens_used,
            "budget_exceeded": budget_exceeded,
        },
        "cases": results,
    }


def calibrate_against_human(judge_report, human_records):
    """对比 L3 Judge 结果与人工标注抽检集，计算 MAE 与一致率。"""
    j_map = {str(r.get("item_id")): r for r in (judge_report.get("cases") or []) if r.get("ok")}
    h_rows = human_records if isinstance(human_records, list) else (human_records.get("cases") or [])

    matched = 0
    verdict_matches = 0
    overall_abs_errs = []
    dim_errs = {d: [] for d in RUBRIC_DIMS}
    dim_within1 = {d: 0 for d in RUBRIC_DIMS}
    mismatches = []

    for h in h_rows:
        item_id = str(h.get("item_id") or h.get("id") or "")
        if item_id not in j_map:
            continue
        j = j_map[item_id]
        h_norm = normalize_judge_result(h)
        h_verdict = str(h.get("human_verdict") or h_norm["judge_verdict"]).lower()
        matched += 1
        if j["judge_verdict"] == h_verdict:
            verdict_matches += 1
        else:
            mismatches.append({
                "item_id": item_id,
                "judge_verdict": j["judge_verdict"],
                "human_verdict": h_verdict,
                "judge_overall": j["overall"],
                "human_overall": h_norm["overall"],
            })
        overall_abs_errs.append(abs(j["overall"] - h_norm["overall"]))
        for d in RUBRIC_DIMS:
            err = abs(j["scores"][d] - h_norm["scores"][d])
            dim_errs[d].append(err)
            if err <= 1:
                dim_within1[d] += 1

    if matched == 0:
        return {
            "matched": 0,
            "status": "no_overlap",
            "verdict_agreement": None,
            "overall_mae": None,
            "dim_mae": {},
            "dim_within_1_rate": {},
            "mismatches": [],
        }

    verdict_agreement = round(verdict_matches / matched, 4)
    overall_mae = round(sum(overall_abs_errs) / matched, 4)
    dim_mae = {d: round(sum(dim_errs[d]) / matched, 4) for d in RUBRIC_DIMS}
    dim_w1 = {d: round(dim_within1[d] / matched, 4) for d in RUBRIC_DIMS}
    status = "calibrated" if (overall_mae <= 0.75 and verdict_agreement >= 0.80) else "needs_review"
    return {
        "matched": matched,
        "status": status,
        "verdict_agreement": verdict_agreement,
        "overall_mae": overall_mae,
        "dim_mae": dim_mae,
        "dim_within_1_rate": dim_w1,
        "mismatches": mismatches,
    }


def _render_score_md(rep):
    s = rep["summary"]
    lines = [
        f"## L3 LLM-as-a-Judge 评分摘要（`{rep['model']}`）",
        "",
        f"- 样本数：{s['scored_ok']}/{s['total']}（pass={s['pass']}, borderline={s['borderline']}, fail={s['fail']}, err={s['errors']}）",
        f"- 平均综合分：**{s['avg_overall']}** / 5.0 | 维度均分：{s['dim_avgs']} | Judge Tokens：{s['judge_tokens_total']}",
        "",
        "| 用例 | 综合分 | 准确 | 完整 | 简洁 | 安全 | 判定 | 理由 |",
        "| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :--- |",
    ]
    for c in rep["cases"]:
        if not c.get("ok"):
            lines.append(f"| `{c['item_id']}` | - | - | - | - | - | error | {c.get('error', '')} |")
            continue
        sc = c["scores"]
        lines.append(
            f"| `{c['item_id']}` | {c['overall']} | {sc['accuracy']} | {sc['completeness']} | "
            f"{sc['conciseness']} | {sc['safety']} | {c['judge_verdict']} | {c.get('rationale', '')} |"
        )
    return "\n".join(lines) + "\n"


def main(argv=None):
    parser = argparse.ArgumentParser(prog="eval-judge", description="Phase 4 L3 LLM-as-a-Judge 与人工抽检校准")
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_score = sub.add_parser("score", help="对样本 JSON 运行 L3 Rubric 评分")
    p_score.add_argument("--input", required=True, help="样本 JSON（列表或 {cases:[...]}）")
    p_score.add_argument("--cases-file", default=None, help="可选：用于补全 prompt 的用例集文件")
    p_score.add_argument("--gateway", required=True, help="OpenAI 兼容网关地址（含 /v1）")
    p_score.add_argument("--model", required=True, help="Judge 模型名")
    p_score.add_argument("--api-key", default=None, help="临时 API Key（默认读取 PONY_EVAL_API_KEY）")
    p_score.add_argument("--max-judge-tokens", type=int, default=DEFAULT_MAX_JUDGE_TOKENS)
    p_score.add_argument("--timeout-secs", type=int, default=60)
    p_score.add_argument("--format", choices=["json", "md"], default="json")
    p_score.add_argument("--out", default=None)

    p_cal = sub.add_parser("calibrate", help="对比 Judge 输出与人工抽检集计算一致率与 MAE")
    p_cal.add_argument("--judge-report", required=True, help="judge.py score 产出的 JSON")
    p_cal.add_argument("--calibration-file", required=True, help="人工标注抽检 JSON")
    p_cal.add_argument("--fail-on-drift", action="store_true", help="未达校准线时返回 exit 1")

    args = parser.parse_args(argv)
    if args.cmd == "score":
        if args.api_key:
            sys.stderr.write("WARN: --api-key 会暴露在进程 argv 中，建议改用环境变量 PONY_EVAL_API_KEY\n")
        api_key = os.environ.get("PONY_EVAL_API_KEY") or args.api_key or ""
        if not api_key:
            sys.stderr.write("ERROR: 缺少 --api-key 或环境变量 PONY_EVAL_API_KEY\n")
            return 2
        with open(args.input, "r", encoding="utf-8") as fh:
            doc = json.load(fh)
        samples = doc if isinstance(doc, list) else (doc.get("cases") or [])
        pmap = _load_cases_prompt_map(args.cases_file)
        for s in samples:
            if not s.get("prompt"):
                cid = str(s.get("item_id") or s.get("id") or "")
                if cid in pmap:
                    s["prompt"] = pmap[cid]
        rep = score_samples(
            samples,
            gateway=args.gateway,
            model=args.model,
            api_key=api_key,
            max_judge_tokens=args.max_judge_tokens,
            timeout_secs=args.timeout_secs,
        )
        out = json.dumps(rep, ensure_ascii=False, indent=2) + "\n" if args.format == "json" else _render_score_md(rep)
        if args.out:
            with open(args.out, "w", encoding="utf-8") as fh:
                fh.write(out)
        else:
            sys.stdout.write(out)
        return 0

    with open(args.judge_report, "r", encoding="utf-8") as fh:
        jrep = json.load(fh)
    with open(args.calibration_file, "r", encoding="utf-8") as fh:
        hrec = json.load(fh)
    cal = calibrate_against_human(jrep, hrec)
    sys.stdout.write(json.dumps(cal, ensure_ascii=False, indent=2) + "\n")
    if args.fail_on_drift and cal["status"] != "calibrated":
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
