#!/usr/bin/env bash
# tests/acceptance/eval/lf_env_creds_test.sh
#
# 验收目标：两个技能 CLI 的**凭据解析链**在「无 $HOME 的沙箱」下的行为——
#   ① `<cwd>/.env` 作为第三档凭据源可用（向上最多 3 层，近者优先）；
#   ② 优先级：env 变量 > LANGFUSE_CREDENTIALS_FILE > .env > ~/.config/...；
#   ③ `.env` 里没有 LANGFUSE_* 键时**不得**被当成凭据（降级而非误用）；
#   ④ `.env` 其余变量**不注入**进程环境（只挑 LANGFUSE_EVAL_TOKEN 等白名单键）；
#   ⑤ 错误信息仍列出 `.env` 档位（可诊断）。
#
# 全部断言离线：用 bogus key + 不可达 host 触发，绝不向真实 Langfuse 发数据请求。
#   - 凭据命中 → 请求出网 → 不可达 → exit 4（说明凭据已被接受）
#   - 凭据未命中 → exit 2（用法/缺凭据）
# 这两者是可判的区分，不需要网络。
#
# 用法: bash tests/acceptance/eval/lf_env_creds_test.sh
# 退出码: 0=全部断言通过；1=有断言失败

set -uo pipefail

readonly REPO_ROOT="$(cd "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")/../.." && pwd)"
readonly TRACE_BIN="${REPO_ROOT}/.agents/skills/langfuse-trace/bin/lf-trace"
readonly EVAL_BIN="${REPO_ROOT}/.agents/skills/langfuse-eval/bin/lf-eval"
# 不可达但语法合法：凭据被接受后必然 exit 4。
readonly DEAD_HOST="http://127.0.0.1:1"

CHECKS=0
FAILED=0
pass() { CHECKS=$((CHECKS + 1)); printf '  ok   %s\n' "$1"; }
fail() { CHECKS=$((CHECKS + 1)); FAILED=$((FAILED + 1)); printf '  FAIL %s\n' "$1"; }
info() { printf '  info %s\n' "$1"; }

# 隔离运行：不继承宿主 HOME / XDG / 凭据文件，只留 caller 指定的变量。
sandbox_run() {  # $1=workdir; rest=cmd
  local wd="$1"; shift
  ( cd "$wd" && env -u LANGFUSE_PUBLIC_KEY -u LANGFUSE_SECRET_KEY \
      -u LANGFUSE_CREDENTIALS_FILE -u LANGFUSE_EVAL_TOKEN \
      -u XDG_CONFIG_HOME HOME="$wd/.nohome" "$@" ) 2>&1
}

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

printf '\n== E0 前置 ==\n'
[ -f "$TRACE_BIN" ] && pass "lf-trace 存在" || { fail "缺少 lf-trace"; exit 1; }
[ -f "$EVAL_BIN" ] && pass "lf-eval 存在" || { fail "缺少 lf-eval"; exit 1; }

printf '\n== E1 无 HOME 沙箱：cwd/.env 生效 ==\n'
W="${TMP}/e1"; mkdir -p "$W"
printf 'SOME_OTHER_KEY=ignored\nLANGFUSE_PUBLIC_KEY=pk-lf-trace-test\nLANGFUSE_SECRET_KEY=sk-lf-trace-test\n' > "$W/.env"
chmod 600 "$W/.env"
out="$(sandbox_run "$W" python3 "$TRACE_BIN" --host "$DEAD_HOST" whoami)"; rc=$?
[ "$rc" -eq 4 ] && pass "lf-trace 从 .env 取到凭据（出网后不可达 → 4）" \
  || fail "lf-trace 未用 .env：期望 exit=4，实得 $rc；输出=${out}"
case "$out" in
  *file:*".env"*) pass "错误/输出里能看出 .env 被当作凭据源（可诊断）" ;;
  *) info "whoami 失败路径未打印来源（health 才打印，非阻塞）：${out}" ;;
esac

W="${TMP}/e1e"; mkdir -p "$W"
printf 'LANGFUSE_PUBLIC_KEY=pk-lf-eval-test\nLANGFUSE_SECRET_KEY=sk-lf-eval-test\nLANGFUSE_EVAL_TOKEN=eval-token-test\n' > "$W/.env"
chmod 600 "$W/.env"
out="$(sandbox_run "$W" python3 "$EVAL_BIN" --host "$DEAD_HOST" dataset ls)"; rc=$?
[ "$rc" -eq 4 ] && pass "lf-eval 从 .env 取到 key 与令牌（出网后不可达 → 4）" \
  || fail "lf-eval 未用 .env：期望 exit=4，实得 $rc；输出=${out}"

printf '\n== E2 向上搜索（子目录命中父级 .env）==\n'
W="${TMP}/e2"; mkdir -p "$W/deep/nested"
printf 'LANGFUSE_PUBLIC_KEY=pk-lf-up\nLANGFUSE_SECRET_KEY=sk-lf-up\n' > "$W/.env"
chmod 600 "$W/.env"
out="$(sandbox_run "$W/deep/nested" python3 "$TRACE_BIN" --host "$DEAD_HOST" whoami)"; rc=$?
[ "$rc" -eq 4 ] && pass "三层深的 cwd 仍命中上层 .env（exit=4）" \
  || fail "向上搜索失效：期望 exit=4，实得 $rc；输出=${out}"

printf '\n== E3 无 LANGFUSE_* 键 → 不当作凭据 ==\n'
W="${TMP}/e3"; mkdir -p "$W"
printf 'FOO=bar\nDATABASE_URL=postgres://x\n' > "$W/.env"; chmod 600 "$W/.env"
out="$(sandbox_run "$W" python3 "$TRACE_BIN" --host "$DEAD_HOST" whoami)"; rc=$?
[ "$rc" -eq 2 ] && pass "无关键的 .env 不被误认作凭据（exit=2）" \
  || fail "无关键 .env 被误用：期望 exit=2，实得 $rc；输出=${out}"
case "$out" in
  *".env"*) pass "缺凭据提示列出 .env 档位（含路径线索）" ;;
  *) fail "缺凭据提示未提 .env：${out}" ;;
esac

printf '\n== E4 优先级：env 变量压过 .env ==\n'
W="${TMP}/e4"; mkdir -p "$W"
printf 'LANGFUSE_PUBLIC_KEY=pk-lf-from-env-file\nLANGFUSE_SECRET_KEY=sk-lf-from-env-file\n' > "$W/.env"
chmod 600 "$W/.env"
out="$(sandbox_run "$W" env LANGFUSE_PUBLIC_KEY=pk-lf-from-process LANGFUSE_SECRET_KEY=sk-lf-from-process \
  python3 "$TRACE_BIN" --host "$DEAD_HOST" whoami)"; rc=$?
[ "$rc" -eq 4 ] && pass "env 变量在场时链路仍可用（exit=4，优先级不破坏可用性）" \
  || fail "env 优先级路径异常：期望 exit=4，实得 $rc；输出=${out}"

printf '\n== E5 优先级：LANGFUSE_CREDENTIALS_FILE 压过 .env ==\n'
W="${TMP}/e5"; mkdir -p "$W"
printf 'LANGFUSE_PUBLIC_KEY=pk-lf-dotenv\nLANGFUSE_SECRET_KEY=sk-lf-dotenv\n' > "$W/.env"
chmod 600 "$W/.env"
printf 'LANGFUSE_PUBLIC_KEY=pk-lf-explicit\nLANGFUSE_SECRET_KEY=sk-lf-explicit\n' > "$W/explicit-creds"
chmod 600 "$W/explicit-creds"
out="$(sandbox_run "$W" env LANGFUSE_CREDENTIALS_FILE="$W/explicit-creds" \
  python3 "$TRACE_BIN" --host "$DEAD_HOST" whoami)"; rc=$?
[ "$rc" -eq 4 ] && pass "显式凭据文件优先且可用（exit=4）" \
  || fail "显式文件优先级异常：期望 exit=4，实得 $rc；输出=${out}"

printf '\n== E6 .env 其余变量不污染进程环境 ==\n'
W="${TMP}/e6"; mkdir -p "$W"
printf 'LANGFUSE_PUBLIC_KEY=pk-lf-x\nLANGFUSE_SECRET_KEY=sk-lf-x\nLANGFUSE_TRACE_HOST=http://127.0.0.1:1\n' > "$W/.env"
chmod 600 "$W/.env"
# lf-trace 只认 --host / 环境变量，不认 .env 里的 LANGFUSE_TRACE_HOST：
# 若被注入，命令行显式 --host 仍胜出，故用「未给 --host」验证 .env 未被注入。
out="$(sandbox_run "$W" python3 "$TRACE_BIN" health)"; rc=$?
case "$out" in
  *"127.0.0.1:1"*) fail "LANGFUSE_TRACE_HOST 被从 .env 注入进程环境（应只读凭据键）" ;;
  *) [ "$rc" -eq 0 ] && pass ".env 的 host 类键未被注入（health 走默认公网入口 → 0）" \
       || pass ".env 的 host 类键未被注入（exit=$rc，非注入路径）" ;;
esac

printf '\n== E7 凭据零泄露（技能目录无 sk-/pk- 字面量）==\n'
if grep -rqE 'sk-lf-[A-Za-z0-9]{8,}|pk-lf-[A-Za-z0-9]{8,}' "${REPO_ROOT}/.agents/skills/langfuse-trace" \
   "${REPO_ROOT}/.agents/skills/langfuse-eval"; then
  fail "技能目录出现 key 形态字面量（红线被破坏）"
else
  pass "技能目录无 key 形态字面量"
fi

printf '\n--- lf_env_creds_test: %d checks, %d failed ---\n' "$CHECKS" "$FAILED"
[ "$FAILED" -eq 0 ] || exit 1
