#!/usr/bin/env bash
# ============================================================
# ci-scope.spec.sh —— scripts/ci-scope.mjs 的正负样本自检
#
# 为什么必须有：ci-scope.mjs 决定「本次改动要不要跑 Rust 全量门（cargo check /
# clippy 棘轮 / cargo test）」。它一旦判错方向，门禁不是变红而是**静默消失**——
# 纯文档 PR 被误判为「不需要 Rust」只是省了几分钟；代码 PR 被误判为「不需要」
# 却是整块门禁跳过，而 CI 依然全绿。收益与代价不对称，所以两个方向各打一枪。
#
# 用法：bash scripts/ci-scope.spec.sh
# 退出码：全通过 exit 0；任一断言失败 exit 1（逐项打印 FAIL）。
# 隔离：全程在 mktemp -d 下建独立 git 仓库，不触碰真实工作区/真实 .git。
# ============================================================
set -u

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CI_SCOPE="$ROOT/scripts/ci-scope.mjs"
FAIL=0

fail() { printf 'FAIL  %s\n' "$*" >&2; FAIL=1; }
ok()   { printf 'PASS  %s\n' "$*"; }

[ -f "$CI_SCOPE" ] || { echo "ci-scope.spec: 缺 $CI_SCOPE" >&2; exit 1; }
command -v node >/dev/null 2>&1 || { echo "ci-scope.spec: 需要 node" >&2; exit 1; }
command -v git  >/dev/null 2>&1 || { echo "ci-scope.spec: 需要 git"  >&2; exit 1; }

WORK="$(mktemp -d "${TMPDIR:-/tmp}/ci-scope-spec.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT

REPO="$WORK/repo"
mkdir -p "$REPO"
(
  cd "$REPO" || exit 1
  git init -q
  git config user.email spec@example.com
  git config user.name spec
  git config commit.gpgsign false
  printf 'initial\n' > .keep
  git add .keep
  git commit -qm "chore: init" >/dev/null 2>&1
) || { echo "ci-scope.spec: 初始化临时仓库失败" >&2; exit 1; }

BASE_SHA="$(cd "$REPO" && git rev-parse HEAD)"

# commit_case <名字> <路径...>：在 BASE 之上建一条只含这些文件的提交，回显 head sha。
commit_case() {
  local name="$1"
  shift
  local file
  (
    cd "$REPO" || exit 1
    git checkout -q -B "case/$name" "$BASE_SHA"
    for file in "$@"; do
      mkdir -p "$(dirname "$file")"
      printf 'x\n' > "$file"
    done
    git add -A
    git commit -qm "chore: $name" >/dev/null 2>&1
    git rev-parse HEAD
  )
}

# assert_scope <用例名> <base> <期望 needs_rust> <期望 scope_reason> [head]
assert_scope() {
  local name="$1" base="$2" want_needs="$3" want_reason="$4" head="${5:-HEAD}"
  local out code needs reason
  out="$(cd "$REPO" && node "$CI_SCOPE" --base "$base" --head "$head" 2>&1)"
  code=$?
  needs="$(printf '%s\n' "$out" | sed -n 's/^needs_rust=//p')"
  reason="$(printf '%s\n' "$out" | sed -n 's/^scope_reason=//p')"

  if [ "$code" -ne 0 ]; then
    fail "$name：脚本必须恒 exit 0，实测 exit=$code（输出：$out）"
    return
  fi
  if [ "$needs" != "$want_needs" ]; then
    fail "$name：needs_rust 期望 $want_needs，实测 ${needs:-<空>}"
    return
  fi
  # reason 只对前缀做匹配：error 分支带自由文本
  case "$reason" in
    "$want_reason"*) ok "$name（needs_rust=$needs, reason=$reason）" ;;
    *) fail "$name：scope_reason 期望 ${want_reason}*，实测 ${reason:-<空>}" ;;
  esac
}

# assert_flag <用例名> <base> <head> <字段名> <期望值>
assert_flag() {
  local name="$1" base="$2" head="$3" key="$4" want="$5"
  local out got code
  out="$(cd "$REPO" && node "$CI_SCOPE" --base "$base" --head "$head" 2>&1)"
  code=$?
  # ci-scope 的硬契约第 2 条：永远 exit 0（它的输出是下游 job 的 if 输入，
  # 非零退出会让 changes job 失败、Rust job 被 skip、required check 消失）。
  if [ "$code" -ne 0 ]; then
    fail "$name：脚本必须恒 exit 0，实测 exit=$code（输出：$out）"
    return
  fi
  got="$(printf '%s\n' "$out" | sed -n "s/^${key}=//p")"
  if [ "$got" != "$want" ]; then
    fail "$name：${key} 期望 ${want}，实测 ${got:-<空>}"
  else
    ok "$name（${key}=${got}）"
  fi
}

# ---------- 负样本：纯文档/账本改动必须跳过 Rust ----------
HEAD_DOCS="$(commit_case docs-only docs/architecture/guide.md)"
assert_scope "A 文档树改动跳过 Rust" "$BASE_SHA" false docs-only "$HEAD_DOCS"

HEAD_BACKLOG="$(commit_case backlog-only backlog/tasks.jsonl)"
assert_scope "B 账本归档跳过 Rust" "$BASE_SHA" false docs-only "$HEAD_BACKLOG"

HEAD_ROOT_MD="$(commit_case root-md README.md)"
assert_scope "C 根级 markdown 跳过 Rust" "$BASE_SHA" false docs-only "$HEAD_ROOT_MD"

HEAD_ADR="$(commit_case adr-only .agents/notes/implemented/process/2026-01-01-x.md)"
assert_scope "D 决策记录跳过 Rust" "$BASE_SHA" false docs-only "$HEAD_ADR"

# ---------- 正样本：编译面与门禁真值源必须跑 Rust ----------
HEAD_CRATE="$(commit_case crate-src crates/pony-agent-core/src/lib.rs)"
assert_scope "E crate 源码触发 Rust" "$BASE_SHA" true code "$HEAD_CRATE"

HEAD_SCRIPT="$(commit_case scripts scripts/ci-scope.mjs)"
assert_scope "F scripts 自身触发 Rust" "$BASE_SHA" true code "$HEAD_SCRIPT"

HEAD_CI="$(commit_case ci-yaml .github/workflows/ci.yml)"
assert_scope "G CI 定义触发 Rust（改门禁必须自验）" "$BASE_SHA" true code "$HEAD_CI"

# 关键防退化点：.meta 下的 markdown 是 lint 表/门禁真值源，不能因后缀是 .md 就放行。
HEAD_META="$(commit_case meta-md .meta/lints/README.md)"
assert_scope "H .meta 下的 markdown 仍触发 Rust" "$BASE_SHA" true code "$HEAD_META"

# 前端纯 UI 面（src/ 下除 src/types/）不进入任何 Rust 编译单元 ⇒ 只跑前端 job。
# 这条曾经判 needs_rust=true，代价是每次改一个 .vue/.ts 都付 Windows 近 30min + 三平台矩阵。
HEAD_FRONT="$(commit_case frontend src/lib/open-external-url.ts)"
assert_scope "I1 纯前端 UI 改动跳过 Rust" "$BASE_SHA" false frontend-only "$HEAD_FRONT"
assert_flag "I2 纯前端 UI 改动 needs_frontend=true" "$BASE_SHA" "$HEAD_FRONT" needs_frontend true
assert_flag "I3 纯前端 UI 改动 needs_core=false" "$BASE_SHA" "$HEAD_FRONT" needs_core false
assert_flag "I4 纯前端 UI 改动 needs_tauri=false" "$BASE_SHA" "$HEAD_FRONT" needs_tauri false

# src/types/ 是 Rust serde 线缆键的 TS 镜像，漏改即前端静默丢字段 ⇒ 必须跑 Rust。
HEAD_TYPES="$(commit_case frontend-types src/types/runtime.ts)"
assert_scope "I5 src/types 改动仍触发 Rust" "$BASE_SHA" true code "$HEAD_TYPES"

# docs/contracts 是 Rust 侧 conformance / ts_contract_snapshot 测试的读盘事实源，
# 虽在 docs/ 下也不得被「纯文档」白名单放行。
HEAD_CONTRACTS="$(commit_case contracts docs/contracts/hooks.v1.schema.json)"
assert_scope "I6 docs/contracts 改动仍触发 Rust" "$BASE_SHA" true code "$HEAD_CONTRACTS"
assert_flag "I7 docs/contracts 改动 needs_core=true" "$BASE_SHA" "$HEAD_CONTRACTS" needs_core true

# ---------- fail-safe 分支 ----------
assert_scope "J base 不可解析时回落全量" "0000000000000000000000000000000000000000" true no-base
assert_scope "K 空 diff 视为无需 Rust" "$BASE_SHA" false empty-diff "$BASE_SHA"

# ---------- B1795615060519 细粒度 crate / 前端分流 ----------
HEAD_TUI="$(commit_case tui-only crates/pony-tui/src/tui.rs)"
assert_flag "L1 仅改 pony-tui -> needs_tui=true" "$BASE_SHA" "$HEAD_TUI" needs_tui true
assert_flag "L2 仅改 pony-tui -> needs_core=false" "$BASE_SHA" "$HEAD_TUI" needs_core false
assert_flag "L3 仅改 pony-tui -> needs_cli=false" "$BASE_SHA" "$HEAD_TUI" needs_cli false
assert_flag "L4 仅改 pony-tui -> needs_frontend=false" "$BASE_SHA" "$HEAD_TUI" needs_frontend false

HEAD_CLI="$(commit_case cli-only crates/pony-cli/src/main.rs)"
assert_flag "M1 仅改 pony-cli -> needs_cli=true" "$BASE_SHA" "$HEAD_CLI" needs_cli true
assert_flag "M2 仅改 pony-cli -> needs_tui=false" "$BASE_SHA" "$HEAD_CLI" needs_tui false
assert_flag "M3 仅改 pony-cli -> needs_core=false" "$BASE_SHA" "$HEAD_CLI" needs_core false

HEAD_PROTO="$(commit_case proto-only crates/pony-protocol/src/lib.rs)"
assert_flag "N1 底层 pony-protocol 传递触发 needs_core=true" "$BASE_SHA" "$HEAD_PROTO" needs_core true
assert_flag "N2 底层 pony-protocol 传递触发 needs_tui=true" "$BASE_SHA" "$HEAD_PROTO" needs_tui true
assert_flag "N3 底层 pony-protocol 传递触发 needs_cli=true" "$BASE_SHA" "$HEAD_PROTO" needs_cli true
assert_flag "N4 底层 pony-protocol 传递触发 needs_tauri=true" "$BASE_SHA" "$HEAD_PROTO" needs_tauri true
assert_flag "N5 底层 pony-protocol 不触发 needs_frontend" "$BASE_SHA" "$HEAD_PROTO" needs_frontend false

HEAD_WORKFLOW="$(commit_case workflow-only crates/pony-workflow/src/lib.rs)"
assert_flag "N6 pony-workflow 命中核心面 needs_core=true" "$BASE_SHA" "$HEAD_WORKFLOW" needs_core true
assert_flag "N7 pony-workflow 不误触发 needs_frontend" "$BASE_SHA" "$HEAD_WORKFLOW" needs_frontend false

HEAD_HTTP="$(commit_case http-only crates/pony-http/src/lib.rs)"
assert_flag "N8 pony-http 命中核心面 needs_core=true" "$BASE_SHA" "$HEAD_HTTP" needs_core true
assert_flag "N9 pony-http 不误触发 needs_frontend" "$BASE_SHA" "$HEAD_HTTP" needs_frontend false

assert_flag "O no-base fail-safe -> needs_tui=true" "0000000000000000000000000000000000000000" HEAD needs_tui true
assert_flag "P docs-only -> needs_frontend=false" "$BASE_SHA" "$HEAD_DOCS" needs_frontend false

# ---------- 审查面（needs_review）：docs-only 跳过 LLM 审查，其余一律审 ----------
# 负样本：纯文档/账本/ADR/根级 md 不跑 LLM 审查（省 ~20min + 网关 token）
assert_flag "Q1 文档树跳过审查" "$BASE_SHA" "$HEAD_DOCS" needs_review false
assert_flag "Q2 账本归档跳过审查" "$BASE_SHA" "$HEAD_BACKLOG" needs_review false
assert_flag "Q3 根级 markdown 跳过审查" "$BASE_SHA" "$HEAD_ROOT_MD" needs_review false
assert_flag "Q4 决策记录跳过审查" "$BASE_SHA" "$HEAD_ADR" needs_review false

# 正样本：代码面/前端面/skills 必须审查（skills 是 agent 的可执行契约，不是低价值文档）
assert_flag "R1 crate 源码必须审查" "$BASE_SHA" "$HEAD_CRATE" needs_review true
assert_flag "R2 前端 UI 必须审查" "$BASE_SHA" "$HEAD_FRONT" needs_review true
assert_flag "R3 CI 定义必须审查" "$BASE_SHA" "$HEAD_CI" needs_review true

HEAD_SKILL="$(commit_case skill-md .agents/skills/dev-team/SKILL.md)"
assert_flag "R4 .agents/skills 改动必须审查（可执行契约）" "$BASE_SHA" "$HEAD_SKILL" needs_review true
# 同时确认它与 Rust 面口径不同：skills 对 Rust 仍是文档面（不跑 Rust）
assert_scope "R5 .agents/skills 改动仍跳过 Rust" "$BASE_SHA" false docs-only "$HEAD_SKILL"

# 混合改动：一条代码 + 一条文档 ⇒ 必须审查（不能被文档那条「稀释」成跳过）
HEAD_MIXED="$(commit_case mixed docs/architecture/guide.md crates/pony-agent-core/src/lib.rs)"
assert_flag "R6 混合改动必须审查" "$BASE_SHA" "$HEAD_MIXED" needs_review true

# 空 diff：没有东西可审
assert_flag "S 空 diff 不审查" "$BASE_SHA" "$BASE_SHA" needs_review false

# fail-safe：base 不可解析时必须审查（宁可多跑一次）
assert_flag "T no-base fail-safe -> needs_review=true" "0000000000000000000000000000000000000000" HEAD needs_review true

# ---------- 重命名绕过（独立审查 P1）：把代码/契约文件 git mv 到文档面必须仍触发门禁 ----------
# git 默认开重命名检测：`git mv crates/x/src/lib.rs docs/x.md` 只输出目标路径，
# 分类器会看成"纯文档改动"，Rust 门与 LLM 审查同时被静默跳过。故 listChanged 必须 --no-renames。
RENAME_REPO="$WORK/rename-repo"
mkdir -p "$RENAME_REPO"
(
  cd "$RENAME_REPO" || exit 1
  git init -q
  git config user.email spec@example.com
  git config user.name spec
  git config commit.gpgsign false
  mkdir -p crates/pony-agent-core/src docs .agents/skills/pr-review
  printf 'fn x() {}\n' > crates/pony-agent-core/src/lib.rs
  printf '# skill\n' > .agents/skills/pr-review/SKILL.md
  git add -A
  git commit -qm "chore: init"
)
RENAME_BASE="$(cd "$RENAME_REPO" && git rev-parse HEAD)"
(
  cd "$RENAME_REPO" || exit 1
  git mv crates/pony-agent-core/src/lib.rs docs/moved-code.md
  git commit -qm "chore: mv code into docs"
)
RENAME_HEAD="$(cd "$RENAME_REPO" && git rev-parse HEAD)"
rename_out="$(cd "$RENAME_REPO" && node "$CI_SCOPE" --base "$RENAME_BASE" --head "$RENAME_HEAD" 2>&1)"
rename_review="$(printf '%s\n' "$rename_out" | sed -n 's/^needs_review=//p')"
rename_rust="$(printf '%s\n' "$rename_out" | sed -n 's/^needs_rust=//p')"
if [ "$rename_review" = "true" ] && [ "$rename_rust" = "true" ]; then
  ok "U1 代码文件 git mv 进 docs/ 仍触发 Rust 门与 LLM 审查"
else
  fail "U1 代码文件 git mv 进 docs/ 被误判为文档面（needs_review=$rename_review needs_rust=$rename_rust）—— 重命名绕过"
fi

# U2 必须用**独立 baseline**：若沿用 RENAME_BASE，diff 里始终残留 U1 已删除的 crates 代码路径，
# 那条路径本身就会让 needs_review=true ⇒ 即使 skills 误入跳过面也会假绿（假阳性回归样本）。
SKILL_REPO="$WORK/skill-rename-repo"
mkdir -p "$SKILL_REPO"
(
  cd "$SKILL_REPO" || exit 1
  git init -q
  git config user.email spec@example.com
  git config user.name spec
  git config commit.gpgsign false
  mkdir -p .agents/skills/pr-review docs
  printf '# skill\n' > .agents/skills/pr-review/SKILL.md
  printf 'x\n' > docs/keep.md
  git add -A
  git commit -qm "chore: init"
)
SKILL_BASE="$(cd "$SKILL_REPO" && git rev-parse HEAD)"
(
  cd "$SKILL_REPO" || exit 1
  git mv .agents/skills/pr-review/SKILL.md docs/skill-moved.md
  git commit -qm "chore: mv skill into docs"
)
SKILL_HEAD="$(cd "$SKILL_REPO" && git rev-parse HEAD)"
rename_review2="$(cd "$SKILL_REPO" && node "$CI_SCOPE" --base "$SKILL_BASE" --head "$SKILL_HEAD" 2>&1 | sed -n 's/^needs_review=//p')"
if [ "$rename_review2" = "true" ]; then
  ok "U2 .agents/skills 文件 git mv 进 docs/ 仍触发审查（独立 baseline）"
else
  fail "U2 .agents/skills 文件 git mv 进 docs/ 被误判为文档面（needs_review=$rename_review2）"
fi

# ---------- 目录里混入非文案文件（独立审查 note）：docs/ 下的 .yaml 是真值源，不能跳过审查 ----------
HEAD_DOC_YAML="$(commit_case docs-yaml docs/observability.yaml)"
assert_flag "V1 docs/observability.yaml 必须审查（声明真值源）" "$BASE_SHA" "$HEAD_DOC_YAML" needs_review true
HEAD_OPENSPEC="$(commit_case openspec-cfg openspec/specs/x/config.yaml)"
assert_flag "V2 openspec 下的 yaml 必须审查（配置非文案）" "$BASE_SHA" "$HEAD_OPENSPEC" needs_review true
# 反向：同目录的纯文案仍跳过
HEAD_DOC_MD="$(commit_case docs-md docs/architecture/note.md)"
assert_flag "V3 docs 下的 markdown 仍跳过审查" "$BASE_SHA" "$HEAD_DOC_MD" needs_review false

# ---------- agent 常载治理契约（第三轮独立审查 P1）：是 .md 但改它即改 agent 行为 ----------
# 与 `.agents/skills/` 同款理由：判定依据是「谁会自动读它」，不是扩展名。
HEAD_ROOT_AGENTS="$(commit_case root-agents AGENTS.md)"
assert_flag "W1 根 AGENTS.md 必须审查（常载 standing orders）" "$BASE_SHA" "$HEAD_ROOT_AGENTS" needs_review true
assert_scope "W2 根 AGENTS.md 仍跳过 Rust（文案不改编译面）" "$BASE_SHA" false docs-only "$HEAD_ROOT_AGENTS"

HEAD_DOCS_AGENTS="$(commit_case docs-agents docs/AGENTS.md)"
assert_flag "W3 docs/AGENTS.md 必须审查（文档标准真源）" "$BASE_SHA" "$HEAD_DOCS_AGENTS" needs_review true

HEAD_STANDARDS="$(commit_case standards docs/standards/engineering.md)"
assert_flag "W4 docs/standards/ 必须审查（编码前必读规范）" "$BASE_SHA" "$HEAD_STANDARDS" needs_review true

# 反向：同目录的普通文档仍跳过（避免「整棵树都不跳」的过度收紧）
HEAD_DOC_ARCH="$(commit_case doc-arch docs/architecture/overview.md)"
assert_flag "W5 docs/architecture 普通文档仍跳过审查" "$BASE_SHA" "$HEAD_DOC_ARCH" needs_review false

# ---------- 第四轮独立审查：常载契约的别名绕过 ----------
# W6：CLAUDE.md 是指向 AGENTS.md 的被跟踪软链，只改软链指向同样能改 agent 读到的指令。
HEAD_CLAUDE="$(commit_case claude-md CLAUDE.md)"
assert_flag "W6 CLAUDE.md（指向 AGENTS.md 的软链）必须审查" "$BASE_SHA" "$HEAD_CLAUDE" needs_review true

# W7/W8：Windows/macOS 大小写不敏感，agents.md 与 AGENTS.md 是同一文件。
HEAD_LOWER_ROOT="$(commit_case agents-lower agents.md)"
assert_flag "W7 根 agents.md（大小写变体）必须审查" "$BASE_SHA" "$HEAD_LOWER_ROOT" needs_review true

HEAD_LOWER_DOCS="$(commit_case docs-agents-lower docs/agents.md)"
assert_flag "W8 docs/agents.md（大小写变体）必须审查" "$BASE_SHA" "$HEAD_LOWER_DOCS" needs_review true

# W9–W11：常载文件是**递归**约定——子目录里的 AGENTS.md / CLAUDE.md 同样被 agent 自动加载。
# 只登记根级那几条精确路径时，这几种会被「跳过前缀 + .md」判可跳过（第五轮审查 P1）。
HEAD_SUB_CLAUDE="$(commit_case docs-claude docs/CLAUDE.md)"
assert_flag "W9 docs/CLAUDE.md 必须审查（递归常载）" "$BASE_SHA" "$HEAD_SUB_CLAUDE" needs_review true

HEAD_SUB_AGENTS="$(commit_case docs-arch-agents docs/architecture/AGENTS.md)"
assert_flag "W10 docs/architecture/AGENTS.md 必须审查（递归常载）" "$BASE_SHA" "$HEAD_SUB_AGENTS" needs_review true

HEAD_NOTES_CLAUDE="$(commit_case notes-claude .agents/notes/CLAUDE.md)"
assert_flag "W11 .agents/notes/CLAUDE.md 必须审查（递归常载）" "$BASE_SHA" "$HEAD_NOTES_CLAUDE" needs_review true

# W12：`.claude/CLAUDE.md` 是 Claude Code 的项目级布局，basename 仍命中。
HEAD_DOTCLAUDE="$(commit_case dot-claude .claude/CLAUDE.md)"
assert_flag "W12 .claude/CLAUDE.md 必须审查" "$BASE_SHA" "$HEAD_DOTCLAUDE" needs_review true

# W13–W15：local overlay 常载文件（AGENTS.local.md / CLAUDE.local.md）。
# 它们排在基础候选之后加载 ⇒ 同目录内**优先级更高**，能覆盖 AGENTS.md 的指令。
# 第六轮审查 P1：只登记 agents.md/claude.md 会留下「把指令写进 .local.md」的绕过路径。
HEAD_LOCAL_ROOT="$(commit_case agents-local AGENTS.local.md)"
assert_flag "W13 根 AGENTS.local.md 必须审查（覆盖层）" "$BASE_SHA" "$HEAD_LOCAL_ROOT" needs_review true

HEAD_LOCAL_DOCS="$(commit_case docs-claude-local docs/CLAUDE.local.md)"
assert_flag "W14 docs/CLAUDE.local.md 必须审查（覆盖层 + 递归）" "$BASE_SHA" "$HEAD_LOCAL_DOCS" needs_review true

HEAD_LOCAL_NOTES="$(commit_case notes-agents-local .agents/notes/AGENTS.local.md)"
assert_flag "W15 .agents/notes/AGENTS.local.md 必须审查（覆盖层 + 递归）" "$BASE_SHA" "$HEAD_LOCAL_NOTES" needs_review true

if [ "$FAIL" -ne 0 ]; then
  echo "ci-scope.spec: 有断言失败" >&2
  exit 1
fi
echo "ci-scope.spec: 全部通过"
exit 0
