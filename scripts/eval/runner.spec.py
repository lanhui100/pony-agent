#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""端到端自测：真实 lf 门面（lf-trace + lf-eval）+ 评估 Runner + 本地 Mock Langfuse v3 Server。

验证完整闭环：
  1. `runner.py sync-configs` 幂等同步 9 条 score-configs（首次 create=9，二次 unchanged=9）
  2. `runner.py run` 从 Mock Langfuse 拉取 2 条用例（1 条健康通过、1 条工具死循环+高上下文）
     → 驱动 Mock 无头 agent 写入 `pony.headless.result.v1`
     → `lf trace ls --session` / `lf trace get` 拉回真实观察树
     → 计算 L1 规则体检与 L2 验收分
     → `lf eval run bind` + `lf eval score batch` 写回 Mock Langfuse
  3. 校验 Mock Langfuse 落库的 run bind、BOOLEAN (1/0)、NUMERIC、CATEGORICAL 分数与预期完全一致
  4. `runner.py score-trace <id> --push` 独立对已有 trace 打分并写回
"""

import base64
import http.server
import json
import os
import subprocess
import sys
import tempfile
import threading
import urllib.parse

SCRIPT_DIR = os.path.dirname(os.path.abspath(__file__))
REPO_ROOT = os.path.abspath(os.path.join(SCRIPT_DIR, "..", ".."))
RUNNER_PY = os.path.join(SCRIPT_DIR, "runner.py")
LF_BIN = os.path.join(REPO_ROOT, ".agents", "skills", "langfuse-eval", "bin", "lf")

TEST_PUB = "pk-mock-selftest"
TEST_SEC = "sk-mock-selftest"
TEST_EVAL_TOKEN = "eval-token-mock-selftest"
EXPECTED_BASIC = "Basic " + base64.b64encode(f"{TEST_PUB}:{TEST_SEC}".encode()).decode()


class MockLangfuseState:
    def __init__(self):
        self.datasets = {
            "pony-harness-selftest": {
                "id": "ds_001",
                "name": "pony-harness-selftest",
                "updatedAt": "2026-12-11T00:00:00Z",
            }
        }
        self.items = [
            {
                "id": "item_ok",
                "datasetName": "pony-harness-selftest",
                "status": "ACTIVE",
                "input": {"prompt": "CASE_OK: compute 17 * 23"},
                "expectedOutput": "391",
                "metadata": {"verify": {"contains": ["391"]}},
            },
            {
                "id": "item_loop",
                "datasetName": "pony-harness-selftest",
                "status": "ACTIVE",
                "input": {"prompt": "CASE_LOOP: trigger repeated tool calls"},
                "expectedOutput": {"status": "ok"},
                "metadata": {},
            },
        ]
        self.traces = {
            "tr_ok_001": {
                "id": "tr_ok_001",
                "name": "pony-agent#turn-1",
                "sessionId": "sess_case_ok",
                "latency": 1.25,
                "observations": [
                    {
                        "id": "obs_llm_1",
                        "type": "GENERATION",
                        "name": "llm.chat",
                        "startTime": "2026-12-11T00:00:01Z",
                        "usage": {"input": 500, "output": 120},
                        "metadata": {
                            "attributes": {
                                "llm.context.ratio": 0.22,
                                "llm.context.cache_hit_ratio": 0.75,
                            }
                        },
                    },
                    {
                        "id": "obs_tool_1",
                        "type": "TOOL",
                        "name": "read_file",
                        "startTime": "2026-12-11T00:00:02Z",
                        "input": {"path": "package.json"},
                        "level": "DEFAULT",
                        "metadata": {"attributes": {"gen_ai.tool.name": "read_file", "agent.tool.status": "ok"}},
                    },
                ],
            },
            "tr_loop_002": {
                "id": "tr_loop_002",
                "name": "pony-agent#turn-2",
                "sessionId": "sess_case_loop",
                "latency": 4.8,
                "observations": [
                    {
                        "id": "obs_llm_2",
                        "type": "GENERATION",
                        "name": "llm.chat",
                        "startTime": "2026-12-11T00:01:01Z",
                        "usage": {"input": 3000, "output": 400},
                        "metadata": {
                            "attributes": {
                                "llm.context.ratio": 0.91,
                                "llm.context.cache_hit_ratio": 0.15,
                            }
                        },
                    },
                ]
                + [
                    {
                        "id": f"obs_loop_{i}",
                        "type": "TOOL",
                        "name": "grep_search",
                        "startTime": f"2026-12-11T00:01:0{i+2}Z",
                        "input": {"query": "missing_symbol"},
                        "level": "ERROR" if i >= 2 else "DEFAULT",
                        "metadata": {
                            "attributes": {
                                "gen_ai.tool.name": "grep_search",
                                "agent.tool.status": "error" if i >= 2 else "ok",
                            }
                        },
                    }
                    for i in range(4)
                ],
            },
        }
        self.score_configs = []
        self.run_items = []
        self.scores = []


def make_handler(state):
    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, fmt, *args):
            pass

        def _send(self, code, payload):
            raw = json.dumps(payload, ensure_ascii=False).encode("utf-8")
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

        def _read_json(self):
            n = int(self.headers.get("Content-Length", "0"))
            return json.loads(self.rfile.read(n).decode("utf-8")) if n else {}

        def _check_auth(self, is_eval):
            if is_eval and self.headers.get("X-Eval-Token") != TEST_EVAL_TOKEN:
                self._send(401, {"message": "missing or invalid X-Eval-Token"})
                return False
            if self.headers.get("Authorization") != EXPECTED_BASIC:
                self._send(401, {"message": "invalid basic auth"})
                return False
            return True

        def _strip_prefix(self):
            parsed = urllib.parse.urlsplit(self.path)
            path = parsed.path
            qs = urllib.parse.parse_qs(parsed.query)
            is_eval = path.startswith("/eval/")
            if is_eval:
                path = path[len("/eval"):]
            return is_eval, path, qs

        def do_GET(self):
            is_eval, path, qs = self._strip_prefix()
            if path == "/api/public/health":
                self._send(200, {"status": "OK", "version": "3.225.11-mock"})
                return
            if not self._check_auth(is_eval):
                return
            if path == "/api/public/v2/datasets":
                name_q = (qs.get("name") or [""])[0]
                rows = [d for d in state.datasets.values() if not name_q or name_q in d["name"]]
                self._send(200, {"data": rows, "meta": {"page": 1, "totalPages": 1, "totalItems": len(rows)}})
                return
            if path == "/api/public/dataset-items":
                ds = (qs.get("datasetName") or [""])[0]
                rows = [it for it in state.items if it["datasetName"] == ds]
                self._send(200, {"data": rows, "meta": {"page": 1, "totalPages": 1, "totalItems": len(rows)}})
                return
            if path == "/api/public/traces":
                sid = (qs.get("sessionId") or [""])[0]
                rows = [t for t in state.traces.values() if not sid or t["sessionId"] == sid]
                self._send(200, {"data": rows, "meta": {"page": 1, "totalPages": 1, "totalItems": len(rows)}})
                return
            if path.startswith("/api/public/traces/"):
                tid = urllib.parse.unquote(path[len("/api/public/traces/"):])
                tr = state.traces.get(tid)
                if not tr:
                    self._send(404, {"message": "trace not found"})
                else:
                    self._send(200, tr)
                return
            if path == "/api/public/score-configs":
                self._send(200, {"data": state.score_configs, "meta": {"page": 1, "totalPages": 1, "totalItems": len(state.score_configs)}})
                return
            self._send(404, {"message": f"unknown GET {path}"})

        def do_POST(self):
            is_eval, path, _ = self._strip_prefix()
            if not is_eval:
                self._send(405, {"message": "read-only route"})
                return
            if not self._check_auth(is_eval=True):
                return
            body = self._read_json()
            if path == "/api/public/score-configs":
                cfg = dict(body)
                cfg["id"] = f"cfg_{len(state.score_configs) + 1}"
                cfg["isArchived"] = False
                state.score_configs.append(cfg)
                self._send(200, cfg)
                return
            if path == "/api/public/dataset-run-items":
                rec = {
                    "datasetRunId": "run_001",
                    "datasetRunName": body["runName"],
                    "datasetItemId": body["datasetItemId"],
                    "traceId": body["traceId"],
                    "metadata": body.get("metadata"),
                }
                state.run_items.append(rec)
                self._send(200, rec)
                return
            if path == "/api/public/scores":
                dt = body.get("dataType")
                val = body.get("value")
                if dt == "BOOLEAN" and not isinstance(val, (int, float)):
                    self._send(400, {"message": "expected number for BOOLEAN"})
                    return
                if dt == "CATEGORICAL" and not isinstance(val, str):
                    self._send(400, {"message": "expected string for CATEGORICAL"})
                    return
                rec = dict(body)
                rec["id"] = f"sc_{len(state.scores) + 1}"
                state.scores.append(rec)
                self._send(200, {"id": rec["id"]})
                return
            self._send(404, {"message": f"unknown POST {path}"})

    return Handler


MOCK_AGENT_SCRIPT = """#!/usr/bin/env python3
import argparse, json, sys

p = argparse.ArgumentParser()
p.add_argument("-p", required=True)
p.add_argument("--output-format")
p.add_argument("--result-json", required=True)
p.add_argument("--permission-mode")
p.add_argument("--timeout-secs")
p.add_argument("--workspace")
args = p.parse_args()

if "CASE_OK" in args.p:
    env = {
        "schema": "pony.headless.result.v1",
        "session_id": "sess_case_ok",
        "turn_id": "turn_1",
        "status": "completed",
        "exit_code": 0,
        "final_text": "391",
        "usage": {"input_tokens": 500, "output_tokens": 120},
        "tool_calls": [{"name": "read_file", "status": "ok"}],
        "duration_ms": 1250,
        "failure_reason": None,
    }
    rc = 0
else:
    env = {
        "schema": "pony.headless.result.v1",
        "session_id": "sess_case_loop",
        "turn_id": "turn_2",
        "status": "completed",
        "exit_code": 0,
        "final_text": "not json output",
        "usage": {"input_tokens": 3000, "output_tokens": 400},
        "tool_calls": [{"name": "grep_search", "status": "error"}],
        "duration_ms": 4800,
        "failure_reason": None,
    }
    rc = 0

with open(args.result_json, "w", encoding="utf-8") as fh:
    json.dump(env, fh)
sys.exit(rc)
"""


def main():
    state = MockLangfuseState()
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), make_handler(state))
    port = server.server_address[1]
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()

    try:
        with tempfile.TemporaryDirectory(prefix="pony-eval-spec-") as tmpdir:
            agent_py = os.path.join(tmpdir, "mock_ponycli.py")
            with open(agent_py, "w", encoding="utf-8") as fh:
                fh.write(MOCK_AGENT_SCRIPT)
            os.chmod(agent_py, 0o755)

            env = dict(os.environ)
            env["LANGFUSE_PUBLIC_KEY"] = TEST_PUB
            env["LANGFUSE_SECRET_KEY"] = TEST_SEC
            env["LANGFUSE_EVAL_TOKEN"] = TEST_EVAL_TOKEN
            env["LANGFUSE_TRACE_HOST"] = f"http://127.0.0.1:{port}"
            env["LANGFUSE_EVAL_HOST"] = f"http://127.0.0.1:{port}/eval"

            # 1) sync-configs 首次建 9 条，二次全 unchanged
            p1 = subprocess.run(
                [sys.executable, RUNNER_PY, "--lf-bin", LF_BIN, "--json", "sync-configs"],
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                check=True,
            )
            assert len(state.score_configs) == 9, f"expected 9 score configs, got {len(state.score_configs)}"

            p2 = subprocess.run(
                [sys.executable, RUNNER_PY, "--lf-bin", LF_BIN, "--json", "sync-configs"],
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                check=True,
            )
            assert len(state.score_configs) == 9, "second sync-configs must be idempotent"

            # 2) run 完整闭环
            report_path = os.path.join(tmpdir, "report.json")
            p_run = subprocess.run(
                [
                    sys.executable,
                    RUNNER_PY,
                    "--lf-bin",
                    LF_BIN,
                    "--json",
                    "run",
                    "--dataset",
                    "pony-harness-selftest",
                    "--run",
                    "selftest-run-1",
                    "--agent-cmd",
                    f"{sys.executable} {agent_py}",
                    "--trace-retries",
                    "2",
                    "--trace-wait-secs",
                    "0.1",
                    "--report-out",
                    report_path,
                ],
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                check=True,
            )
            report = json.loads(p_run.stdout)
            assert report["summary"]["total"] == 2, report
            assert report["summary"]["l2_passed"] == 1 and report["summary"]["l2_checked"] == 2, report
            assert report["summary"]["l1_pass"] == 1 and report["summary"]["l1_fail"] == 1, report
            assert len(state.run_items) == 2, f"expected 2 bound run items, got {state.run_items}"

            # 校验写入 Mock Langfuse 的关键分数
            by_trace = {}
            for sc in state.scores:
                by_trace.setdefault(sc["traceId"], {})[sc["name"]] = sc

            assert by_trace["tr_ok_001"]["eval.l2.task_pass"]["value"] == 1
            assert by_trace["tr_ok_001"]["eval.l1.health_verdict"]["value"] == "pass"
            assert by_trace["tr_ok_001"]["eval.l1.loop_count"]["value"] == 0

            assert by_trace["tr_loop_002"]["eval.l2.task_pass"]["value"] == 0
            assert by_trace["tr_loop_002"]["eval.l1.loop_count"]["value"] == 2  # 4 consecutive calls -> 2 loops beyond threshold=3
            assert by_trace["tr_loop_002"]["eval.l1.context_peak"]["value"] == 0.91
            assert by_trace["tr_loop_002"]["eval.l1.health_verdict"]["value"] == "fail"

            # 3) score-trace 独立对已有 trace 打分并写回
            before_scores = len(state.scores)
            p_st = subprocess.run(
                [sys.executable, RUNNER_PY, "--lf-bin", LF_BIN, "--json", "score-trace", "tr_loop_002", "--push"],
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                check=True,
            )
            st_out = json.loads(p_st.stdout)
            assert st_out["pushed"] is True and st_out["verdict"] == "fail", st_out
            assert len(state.scores) > before_scores

            print("EVAL_RUNNER_E2E_SELFTEST_OK (configs=9, bound=2, scores=%d)" % len(state.scores))
    finally:
        server.shutdown()


if __name__ == "__main__":
    main()
