#!/usr/bin/env bash
# tests/acceptance/eval/lf_env_creds_test.sh
#
# 验收目标：两个技能 CLI（lf-trace / lf-eval）的**凭据解析链**在「无 $HOME 的沙箱」下的行为——
#   ① `<cwd>/.env` 作为第三档凭据源可用（向上最多 3 层，近者优先）；
#   ② 优先级：env 变量 > LANGFUSE_CREDENTIALS_FILE > .env > ~/.config/...；
#   ③ `.env` 里没有 LANGFUSE_* 键时**不得**被当成凭据（降级而非误用）；
#   ④ `.env` 其余变量**不注入**进程环境（只挑 LANGFUSE_* 凭据键）；
#   ⑤ `.env` 里的 host 类键**不改变** host 解析（LANGFUSE_TRACE_HOST 等不被采纳）；
#   ⑥ 错误信息仍列出 `.env` 档位（可诊断）；
#   ⑦ 负控自证：把 `.env` 档提到最高优先级后，② 的断言必须变红。
#
# ## 判据为什么是「凭据来源」而不是退出码
# 退出码只回答「有没有拿到凭据」（命中→出网→4；未命中→2），回答不了「拿到的是哪一档」。
# 优先级断言若只看退出码，env 与 .env 同时在场时两者都是 4 —— 断言永远绿，等于没断言
# （PR review 第 1 条 blocker 正是这个）。因此本脚本起一个**本地 stub HTTP 服务**
# （127.0.0.1，随机端口，只回固定 JSON）让 `health` 真正成功，再从输出读「凭据来源」行
# （`env` / `file:<path>` / `none`）——这既是可观测量，也是 `lf health` 给使用者的排障抓手。
#
# ## 两侧同跑（review 第 2 条 blocker）
# 每个场景都按同一输入矩阵对 lf-trace 与 lf-eval 各断言一次（`assert_both`）：
# 任一侧实现被改坏（例如只改 lf-eval 的搜索深度或档位顺序）脚本必须 FAIL。
#
# ## 数据纪律
# 全程只打本地 stub（loopback 自动绕开 http_proxy），**不向真实 Langfuse 发任何请求**；
# 凭据用 `pk-lf-*` / `sk-lf-*` 形态的假值，仅用于触发解析路径，不具备任何真实权限。
#
# 用法: bash tests/acceptance/eval/lf_env_creds_test.sh
# 可覆盖环境变量:
#   LF_TRACE_BIN / LF_EVAL_BIN   CLI 路径（负控自证时指向变异副本）
# 退出码: 0=全部断言通过；1=有断言失败

set -uo pipefail

readonly REPO_ROOT="$(cd "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")/../.." && pwd)"
readonly TRACE_BIN="${LF_TRACE_BIN:-${REPO_ROOT}/.agents/skills/langfuse-trace/bin/lf-trace}"
readonly EVAL_BIN="${LF_EVAL_BIN:-${REPO_ROOT}/.agents/skills/langfuse-eval/bin/lf-eval}"

CHECKS=0
FAILED=0
pass() { CHECKS=$((CHECKS + 1)); printf '  ok   %s\n' "$1"; }
fail() { CHECKS=$((CHECKS + 1)); FAILED=$((FAILED + 1)); printf '  FAIL %s\n' "$1"; }
info() { printf '  info %s\n' "$1"; }

TMP="$(mktemp -d)"
STUB_PID=""
cleanup() {
  [ -n "$STUB_PID" ] && kill "$STUB_PID" 2>/dev/null
  rm -rf "$TMP"
}
trap cleanup EXIT

# ---------------------------------------------------------------- 本地 stub

start_stub() {
  cat > "${TMP}/stub.py" <<'PY'
import http.server
import json

PAYLOAD = json.dumps({
    "data": [],
    "meta": {"totalItems": 0},
    "version": "stub",
    "status": "OK",
}).encode()


class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):  # noqa: N802 - http.server 契约
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(PAYLOAD)))
        self.end_headers()
        self.wfile.write(PAYLOAD)

    def log_message(self, *args):
        pass


server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
print(server.server_address[1], flush=True)
server.serve_forever()
PY
  python3 "${TMP}/stub.py" > "${TMP}/stub.port" 2>/dev/null &
  STUB_PID=$!
  local i
  for i in $(seq 1 100); do
    [ -s "${TMP}/stub.port" ] && break
    sleep 0.1
  done
  STUB_HOST="http://127.0.0.1:$(head -1 "${TMP}/stub.port")"
}

# ---------------------------------------------------------------- 运行与取值

# 隔离运行 health：不继承宿主 HOME / XDG / 凭据 / host 变量，只留 caller 指定的。
# $1=bin  $2=workdir  其余=额外 env 赋值（KEY=VALUE）
run_health() {
  local bin="$1" wd="$2"
  shift 2
  ( cd "$wd" && env \
      -u LANGFUSE_PUBLIC_KEY -u LANGFUSE_SECRET_KEY \
      -u LANGFUSE_CREDENTIALS_FILE -u LANGFUSE_EVAL_TOKEN \
      -u LANGFUSE_TRACE_HOST -u LANGFUSE_EVAL_HOST -u LANGFUSE_HOST \
      -u XDG_CONFIG_HOME HOME="$wd/.nohome" \
      "$@" python3 "$bin" --host "$STUB_HOST" health ) 2>&1
}

# 从 health 输出里取「凭据来源」值（env / file:<path> / none）。
cred_src() {
  printf '%s\n' "$1" | sed -n 's/^凭据来源  *//p' | head -1
}

# 从 health 输出里取「host 来源」值。
host_src() {
  printf '%s\n' "$1" | sed -n 's/^host 来源  *//p' | head -1
}

assert_eq() {  # $1=label $2=期望 $3=实得
  if [ "$2" = "$3" ]; then pass "$1（$3）"; else fail "$1：期望=[$2] 实得=[$3]"; fi
}

# 两侧统一跑同一场景：$1=label $2=期望凭据来源 $3=workdir  其余=额外 env
assert_both() {
  local label="$1" want="$2" wd="$3"
  shift 3
  local out
  out="$(run_health "$TRACE_BIN" "$wd" "$@")"
  assert_eq "${label}｜lf-trace 凭据来源" "$want" "$(cred_src "$out")"
  out="$(run_health "$EVAL_BIN" "$wd" "$@")"
  assert_eq "${label}｜lf-eval 凭据来源" "$want" "$(cred_src "$out")"
}

# ---------------------------------------------------------------- 前置

printf '\n== E0 前置 ==\n'
[ -f "$TRACE_BIN" ] && pass "lf-trace 存在" || { fail "缺少 lf-trace：$TRACE_BIN"; exit 1; }
[ -f "$EVAL_BIN" ] && pass "lf-eval 存在" || { fail "缺少 lf-eval：$EVAL_BIN"; exit 1; }
start_stub
if [ -n "${STUB_HOST:-}" ]; then pass "本地 stub 已就绪（$STUB_HOST）"; else fail "stub 未起来"; exit 1; fi

# ---------------------------------------------------------------- E1 沙箱命中

printf '\n== E1 无 HOME 沙箱：cwd/.env 生效 ==\n'
W="${TMP}/e1"; mkdir -p "$W"
printf 'SOME_OTHER_KEY=ignored\nLANGFUSE_PUBLIC_KEY=pk-lf-trace-test\nLANGFUSE_SECRET_KEY=sk-lf-trace-test\n' > "$W/.env"
chmod 600 "$W/.env"
assert_both "E1 从 cwd/.env 取凭据" "file:${W}/.env" "$W"

# ---------------------------------------------------------------- E2 向上搜索

printf '\n== E2 向上搜索（子目录命中父级 .env）==\n'
W="${TMP}/e2"; mkdir -p "$W/deep/nested"
printf 'LANGFUSE_PUBLIC_KEY=pk-lf-up\nLANGFUSE_SECRET_KEY=sk-lf-up\n' > "$W/.env"
chmod 600 "$W/.env"
assert_both "E2 三层深 cwd 命中上层 .env" "file:${W}/.env" "$W/deep/nested"

# ---------------------------------------------------------------- E3 降级

printf '\n== E3 无 LANGFUSE_* 键 → 不当作凭据 ==\n'
W="${TMP}/e3"; mkdir -p "$W"
printf 'FOO=bar\nDATABASE_URL=postgres://x\n' > "$W/.env"; chmod 600 "$W/.env"
# 两个 CLI 的行为不同，判据必须各自说清：
#   lf-trace: `health` 打的是免认证的 /api/public/health，能成功，故会打印「凭据来源 none」；
#   lf-eval : `health` 打的是需认证的白名单端点，缺凭据直接 exit 2 且不打印来源行。
out="$(run_health "$TRACE_BIN" "$W")"
assert_eq "E3a lf-trace 无关键 .env 降级为 none" "none" "$(cred_src "$out")"
out="$(run_health "$EVAL_BIN" "$W")"; rc=$?
assert_eq "E3b lf-eval 无关键 .env → 报缺凭据 exit 2" "2" "$rc"
case "$out" in
  *".env"*) pass "E3c 缺凭据提示列出 .env 档位（可诊断）" ;;
  *) fail "E3c 缺凭据提示未提 .env：${out}" ;;
esac

# ---------------------------------------------------------------- E4/E5 优先级

printf '\n== E4 优先级：env 变量压过 .env ==\n'
W="${TMP}/e4"; mkdir -p "$W"
printf 'LANGFUSE_PUBLIC_KEY=pk-lf-from-env-file\nLANGFUSE_SECRET_KEY=sk-lf-from-env-file\n' > "$W/.env"
chmod 600 "$W/.env"
assert_both "E4 env 变量优先（来源须为 env，不得为 .env）" "env" "$W" \
  LANGFUSE_PUBLIC_KEY=pk-lf-from-process LANGFUSE_SECRET_KEY=sk-lf-from-process

printf '\n== E5 优先级：LANGFUSE_CREDENTIALS_FILE 压过 .env ==\n'
W="${TMP}/e5"; mkdir -p "$W"
printf 'LANGFUSE_PUBLIC_KEY=pk-lf-dotenv\nLANGFUSE_SECRET_KEY=sk-lf-dotenv\n' > "$W/.env"
chmod 600 "$W/.env"
printf 'LANGFUSE_PUBLIC_KEY=pk-lf-explicit\nLANGFUSE_SECRET_KEY=sk-lf-explicit\n' > "$W/explicit-creds"
chmod 600 "$W/explicit-creds"
assert_both "E5 显式凭据文件优先（不得为 .env）" "file:${W}/explicit-creds" "$W" \
  LANGFUSE_CREDENTIALS_FILE="$W/explicit-creds"

# ---------------------------------------------------------------- E6 不注入

printf '\n== E6 .env 只读指定键，其余变量不注入进程环境 ==\n'
# 诱饵判据：在 `.env` 里放 `LANGFUSE_CREDENTIALS_FILE=<decoy>`。
#   - 实现正确（只挑凭据键）：该行不算候选路径，来源仍是 `file:<...>/.env`；
#   - 实现退化成 source：该行会变成环境变量，而它优先级最高 → 来源会是 decoy 文件。
# 一个离线调用即可判别，且能抓到"把 .env 当 shell 脚本执行"这类回退。
W="${TMP}/e6"; mkdir -p "$W"
printf 'LANGFUSE_PUBLIC_KEY=pk-lf-x\nLANGFUSE_SECRET_KEY=sk-lf-x\n' > "$W/decoy-creds"
chmod 600 "$W/decoy-creds"
printf 'LANGFUSE_PUBLIC_KEY=pk-lf-x\nLANGFUSE_SECRET_KEY=sk-lf-x\nLANGFUSE_CREDENTIALS_FILE=%s\nLANGFUSE_TRACE_HOST=http://127.0.0.1:1\nLANGFUSE_EVAL_HOST=http://127.0.0.1:1\n' "$W/decoy-creds" > "$W/.env"
chmod 600 "$W/.env"
assert_both "E6 .env 里的 LANGFUSE_CREDENTIALS_FILE 不生效（未注入）" "file:${W}/.env" "$W"

# ---------------------------------------------------------------- E7 零泄露

printf '\n== E7 凭据零泄露（技能目录无 sk-/pk- 字面量）==\n'
if grep -rqE 'sk-lf-[A-Za-z0-9]{8,}|pk-lf-[A-Za-z0-9]{8,}' \
    "${REPO_ROOT}/.agents/skills/langfuse-trace" "${REPO_ROOT}/.agents/skills/langfuse-eval"; then
  fail "E7 技能目录出现 key 形态字面量（红线被破坏）"
else
  pass "E7 技能目录无 key 形态字面量"
fi

# ---------------------------------------------------------------- E8 负控自证

printf '\n== E8 负控自证：把 .env 提到最高优先级后，E4 必须变红 ==\n'
# 只改 resolve_creds 开头：先查 .env 再查 env。若 E4 的断言对这类破坏仍然绿，
# 说明它没在测优先级（即「假门禁」）。
mutate_bin() {  # $1=源 CLI $2=输出路径
  python3 - "$1" "$2" <<'PY'
import sys

src, dst = sys.argv[1], sys.argv[2]
with open(src, "r", encoding="utf-8") as fh:
    text = fh.read()
anchor = "    got = _creds_from_env()\n    if got:\n        return got\n"
inject = (
    "    for path in ENV_FILE_CANDIDATES:\n"
    "        got = _creds_from_path(path)\n"
    "        if got:\n"
    "            return got\n"
)
if text.count(anchor) != 1:
    sys.stderr.write("mutate: 锚点命中 %d 次\n" % text.count(anchor))
    raise SystemExit(1)
with open(dst, "w", encoding="utf-8") as fh:
    fh.write(text.replace(anchor, inject + anchor, 1))
PY
}

W="${TMP}/e8"; mkdir -p "$W"
printf 'LANGFUSE_PUBLIC_KEY=pk-lf-mut-dotenv\nLANGFUSE_SECRET_KEY=sk-lf-mut-dotenv\n' > "$W/.env"
chmod 600 "$W/.env"

for pair in "lf-trace:${TRACE_BIN}" "lf-eval:${EVAL_BIN}"; do
  name="${pair%%:*}"; bin="${pair#*:}"
  mut="${TMP}/mut-${name}"
  if ! mutate_bin "$bin" "$mut"; then
    fail "E8 ${name} 变异失败（锚点漂移，负控需更新）"
    continue
  fi
  out="$(run_health "$mut" "$W" LANGFUSE_PUBLIC_KEY=pk-lf-mut-process LANGFUSE_SECRET_KEY=sk-lf-mut-process)"
  src="$(cred_src "$out")"
  case "$src" in
    env) fail "E8 ${name} 变异后仍报来源=env（优先级断言是假门禁）" ;;
    *".env") pass "E8 ${name} 变异后来源变为 .env（E4 断言确有判别力）" ;;
    *) fail "E8 ${name} 变异后来源异常=[$src]（无法判定负控）" ;;
  esac
done

printf '\n--- lf_env_creds_test: %d checks, %d failed ---\n' "$CHECKS" "$FAILED"
[ "$FAILED" -eq 0 ] || exit 1
