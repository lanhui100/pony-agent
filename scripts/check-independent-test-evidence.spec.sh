#!/usr/bin/env bash
# ============================================================
# check-independent-test-evidence.spec.sh —— 「非执行者测试证据」门的正负样本自检
#
# 为什么必须有：本门判的是「dev-team 批次是否有一条非执行者产生的测试证据」。它一旦判错方向，
# 后果不对称——误判通过 ⇒ 单点自证（执行者自跑 exit 0）继续放行，正是 `backlog:B1795571368443`
# 要消灭的那类软约束；误判失败 ⇒ 只是多一条显式证据要补。故正反两侧各打一枪，另加两条
# 「不该判」的边界（无 dev-team 标记 / 纯文档）与两条 fail-closed 边界（无法解析 base）。
#
# 用法：bash scripts/check-independent-test-evidence.spec.sh
# 退出码：全通过 exit 0；任一断言失败 exit 1（逐项打印 FAIL）。
# 隔离：全程在 mktemp -d 下建独立 git 仓库，不触碰真实工作区/真实 .git。
# ============================================================
set -u

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CHECK="$ROOT/scripts/check-independent-test-evidence.mjs"
FAIL=0

fail() { printf 'FAIL  %s\n' "$*" >&2; FAIL=1; }
ok()   { printf 'PASS  %s\n' "$*"; }

[ -f "$CHECK" ] || { echo "test-evidence.spec: 缺 $CHECK" >&2; exit 1; }
command -v node >/dev/null 2>&1 || { echo "test-evidence.spec: 需要 node" >&2; exit 1; }
command -v git  >/dev/null 2>&1 || { echo "test-evidence.spec: 需要 git"  >&2; exit 1; }

WORK="$(mktemp -d "${TMPDIR:-/tmp}/test-evidence-spec.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT

REPO="$WORK/repo"
mkdir -p "$REPO"
(
  cd "$REPO" || exit 1
  git init -q
  git config user.email lead@example.com
  git config user.name lead
  git config commit.gpgsign false
  mkdir -p src
  printf 'fn main() {}\n' > src/lib.rs
  git add src/lib.rs
  git commit -qm "chore: init" >/dev/null 2>&1
) || { echo "test-evidence.spec: 初始化临时仓库失败" >&2; exit 1; }

BASE_SHA="$(cd "$REPO" && git rev-parse HEAD)"

# commit_case <名字> <路径> <提交信息文件内容>
# 在 BASE 之上建一条提交（每条都基于同一 BASE，用分支隔离），回显 head sha。
commit_case() {
  local name="$1" path="$2" message="$3"
  (
    cd "$REPO" || exit 1
    git checkout -q -B "case-$name" "$BASE_SHA"
    mkdir -p "$(dirname "$path")"
    printf '// %s\n' "$name" >> "$path"
    git add -A
    printf '%s\n' "$message" | git commit -q -F - >/dev/null 2>&1
    git rev-parse HEAD
  )
}

# expect_rc <期望退出码> <名字> <sha> [额外参数...]
expect_rc() {
  local want="$1" name="$2" sha="$3"
  shift 3
  local out rc
  out="$(cd "$REPO" && node "$CHECK" --base "$BASE_SHA" --head "$sha" "$@" 2>&1)"; rc=$?
  if [ "$rc" -ne "$want" ]; then
    fail "$name：期望 exit $want，实际 $rc；输出：$out"
  else
    ok "$name（exit $rc）"
  fi
}

# ---- P1：非执行者证据 ⇒ 放行 ------------------------------------------------
SHA="$(commit_case p1 src/feature.rs "feat: dev-team 批次实现

Team-Run: 2026-11-25-b1795571368443
Test-Evidence: test-agent | cargo test -p pony-agent-core | exit=0
")"
expect_rc 0 "P1 非执行者证据放行" "$SHA"

# ---- P2：只有执行者自证 ⇒ 拒绝 ---------------------------------------------
SHA="$(commit_case p2 src/feature.rs "feat: dev-team 批次实现

Team-Run: 2026-11-25-b1795571368443
Test-Evidence: lead | cargo test -p pony-agent-core | exit=0
")"
expect_rc 1 "P2 执行者自证必须判红" "$SHA"

# ---- P3：dev-team 批次但完全没有证据 ⇒ 拒绝 --------------------------------
SHA="$(commit_case p3 src/feature.rs "feat: dev-team 批次实现

Team-Run: 2026-11-25-b1795571368443
")"
expect_rc 1 "P3 缺证据必须判红" "$SHA"

# ---- P4：无 dev-team 标记 ⇒ 跳过（不打扰普通 PR）--------------------------
SHA="$(commit_case p4 src/feature.rs "fix(provider): 普通修复，无团队标记
")"
expect_rc 0 "P4 无团队标记跳过" "$SHA"

# ---- P5：dev-team 批次但只改文档/账本 ⇒ 跳过 -------------------------------
SHA="$(commit_case p5 docs/note.md "docs: dev-team 批次只改文档

Team-Run: 2026-11-25-b1795571368443
")"
expect_rc 0 "P5 纯文档跳过" "$SHA"

# ---- P6：Dev-Team-Batch trailer 同样触发判定 ---------------------------------
SHA="$(commit_case p6 src/feature.rs "feat: 团队批次实现

Dev-Team-Batch: 2026-12-04-wave1
")"
expect_rc 1 "P6 Dev-Team-Batch trailer 触发判定" "$SHA"

# ---- N3：正文提及 .dev-team/ 或 dev-team 但无 trailer ⇒ 跳过（防误伤普通说明）--
SHA="$(commit_case n3 src/feature.rs "chore: 清理 .dev-team/receipts 历史回执目录

删除 dev-team 历史回执文件以瘦身仓库，无团队批次 trailer。
")"
expect_rc 0 "N3 正文提及 dev-team/.dev-team/ 无 trailer 时跳过" "$SHA"

# ---- N3b：空值 Team-Run: 后换行接普通正文 ⇒ 不得跨行误匹配（跳过 exit 0）----
SHA="$(commit_case n3b src/feature.rs "chore: 说明 trailer 格式

Team-Run:
next-line-not-a-value
")"
expect_rc 0 "N3b 空值 Team-Run 换行不跨行误匹配" "$SHA"

# ---- P7：证据产出者大小写/空格不匹配作者 ⇒ 视为独立（严格字面比较）---------
SHA="$(commit_case p7 src/feature.rs "feat: dev-team 批次实现

Team-Run: 2026-11-25-b1795571368443
Test-Evidence: test-agent | cargo test | exit=0
Test-Evidence: lead | cargo check | exit=0
")"
expect_rc 0 "P7 混合证据里有一条独立即放行" "$SHA"

# ---- N1：全零 base 哨兵（新分支首推）⇒ 明确跳过 exit 0（不是「解析失败」）-----
out="$(cd "$REPO" && node "$CHECK" --base "0000000000000000000000000000000000000000" --head HEAD 2>&1)"; rc=$?
if [ "$rc" -eq 0 ] && printf '%s' "$out" | grep -qF 'no-base-sentinel'; then
  ok "N1 全零 base 哨兵 ⇒ skipping(no-base-sentinel) exit 0"
else
  fail "N1 期望 exit 0 且含 no-base-sentinel，实际 exit $rc；输出：$out"
fi

# ---- N1b：给了 base 但解析不出（坏 ref / 浅克隆）⇒ 仍 fail-closed exit 2 ------
out="$(cd "$REPO" && node "$CHECK" --base "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef" --head HEAD 2>&1)"; rc=$?
if [ "$rc" -eq 2 ]; then
  ok "N1b 坏 ref 时 fail-closed（exit 2，不伪装通过）"
else
  fail "N1b 期望 exit 2，实际 $rc；输出：$out"
fi

# ---- N2：未知参数不改变语义但 --help 可用 ---------------------------------
out="$(cd "$REPO" && node "$CHECK" --help 2>&1)"; rc=$?
if [ "$rc" -eq 0 ] && printf '%s' "$out" | grep -qF 'Test-Evidence'; then
  ok "N2 --help 打印载体格式并 exit 0"
else
  fail "N2 --help 期望 exit 0 且含载体说明，实际 exit $rc；输出：$out"
fi

if [ "$FAIL" -ne 0 ]; then
  echo "== check-independent-test-evidence.spec：FAIL（见上）==" >&2
  exit 1
fi
echo "== check-independent-test-evidence.spec：全部通过（P1–P7 正负样本 + N1/N1b/N2/N3/N3b 边界）=="
