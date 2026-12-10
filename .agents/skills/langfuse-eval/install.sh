#!/usr/bin/env bash
# ============================================================
# install.sh —— 把 langfuse-eval 技能装到目标仓库（或全局 agent 目录）
#
# 用法：
#   bash install.sh [--global] [--force] [<repo-path>]
#
#   <repo-path>   目标仓库根，默认当前目录；装到 <repo>/.agents/skills/langfuse-eval
#   --global      装到 $HOME/.agents/skills/langfuse-eval
#   --force       目标已存在时先备份到 <target>.bak-<时间戳> 再覆盖
#   --help        打印本帮助
#
# 退出码：
#   0 安装成功 / 打印帮助
#   1 目标已存在（未给 --force；零写入）
#   2 用法错误（未知参数、缺依赖、无法写入）
#
# 纪律：本脚本只复制技能文件，**不写任何凭据**；凭据只由 lf-eval 在运行时从
#   环境变量 / 本机凭据文件读取（见 SKILL.md「凭据」）。
# ============================================================
set -u

PROG=langfuse-eval/install
SRC=$(cd "$(dirname "$0")" && pwd) || {
  printf '[%s] FAIL：无法定位技能源目录\n' "$PROG" >&2
  exit 2
}
SKILL_NAME=langfuse-eval
GLOBAL=0
FORCE=0
REPO=""

usage() {
  cat <<EOF
用法：bash install.sh [--global] [--force] [<repo-path>]

  <repo-path>  目标仓库根（默认当前目录 $PWD）
  --global     安装到 \$HOME/.agents/skills/$SKILL_NAME
  --force      目标已存在时先备份再覆盖
  --help       打印本帮助

示例：
  bash install.sh                      # 装到当前仓库
  bash install.sh --global             # 装到 ~/.agents/skills
  bash install.sh --force ~/other-repo # 覆盖安装到指定仓库（先备份）

退出码：0 成功 / 1 目标已存在 / 2 用法错误
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --help | -h)
      usage
      exit 0
      ;;
    --global)
      GLOBAL=1
      shift
      ;;
    --force)
      FORCE=1
      shift
      ;;
    -*)
      printf '[%s] FAIL：未知参数 %s\n' "$PROG" "$1" >&2
      usage >&2
      exit 2
      ;;
    *)
      if [ -n "$REPO" ]; then
        printf '[%s] FAIL：只接受一个 <repo-path>（已给 %s）\n' "$PROG" "$REPO" >&2
        exit 2
      fi
      REPO=$1
      shift
      ;;
  esac
done

if [ "$GLOBAL" -eq 1 ] && [ -n "$REPO" ]; then
  printf '[%s] FAIL：--global 与 <repo-path> 互斥\n' "$PROG" >&2
  exit 2
fi

if [ ! -f "$SRC/SKILL.md" ] || [ ! -f "$SRC/bin/lf-eval" ]; then
  printf '[%s] FAIL：源目录缺文件（需要 SKILL.md 与 bin/lf-eval）：%s\n' "$PROG" "$SRC" >&2
  exit 2
fi

if [ "$GLOBAL" -eq 1 ]; then
  DEST="$HOME/.agents/skills/$SKILL_NAME"
else
  [ -n "$REPO" ] || REPO=$PWD
  if [ ! -d "$REPO" ]; then
    # 目标仓库根不存在时自动创建（允许装到全新的空目录/临时目录）；
    # 只是 mkdir -p 目标路径，不触碰任何已有文件。
    if ! mkdir -p "$REPO" 2>/dev/null; then
      printf '[%s] FAIL：无法创建 <repo-path>：%s\n' "$PROG" "$REPO" >&2
      exit 2
    fi
  fi
  REPO=$(cd "$REPO" && pwd) || exit 2
  DEST="$REPO/.agents/skills/$SKILL_NAME"
fi

# 目标与源是同一目录（在技能自己的仓库里跑默认安装）→ 视为已安装，零写入。
SRC_REAL=$(cd "$SRC" && pwd -P)
if [ -e "$DEST" ]; then
  DEST_REAL=$(cd "$DEST" 2>/dev/null && pwd -P || printf '%s' "$DEST")
  if [ "$SRC_REAL" = "$DEST_REAL" ]; then
    printf '[%s] 目标即源目录（技能已在此仓库）：%s\n' "$PROG" "$DEST" >&2
    exit 1
  fi
  if [ "$FORCE" -ne 1 ]; then
    printf '[%s] 拒绝：目标已存在，不覆盖：%s\n' "$PROG" "$DEST" >&2
    printf '[%s] 处理：加 --force 覆盖（会先备份），或先手工移除目标目录\n' "$PROG" >&2
    exit 1
  fi
  BACKUP="$DEST.bak-$(date +%Y%m%d%H%M%S 2>/dev/null || printf 'unknown')"
  if ! mv "$DEST" "$BACKUP" 2>/dev/null; then
    printf '[%s] FAIL：无法备份现有目标到 %s（零写入）\n' "$PROG" "$BACKUP" >&2
    exit 2
  fi
  printf '[%s] 已备份旧目标 → %s\n' "$PROG" "$BACKUP"
fi

if ! mkdir -p "$DEST/bin" 2>/dev/null; then
  printf '[%s] FAIL：无法创建目录 %s\n' "$PROG" "$DEST" >&2
  exit 2
fi

for f in SKILL.md README.md install.sh; do
  [ -f "$SRC/$f" ] || continue
  if ! cp "$SRC/$f" "$DEST/$f" 2>/dev/null; then
    printf '[%s] FAIL：复制失败 %s\n' "$PROG" "$f" >&2
    exit 2
  fi
done
if ! cp "$SRC/bin/lf-eval" "$DEST/bin/lf-eval" 2>/dev/null; then
  printf '[%s] FAIL：复制失败 bin/lf-eval\n' "$PROG" >&2
  exit 2
fi
chmod +x "$DEST/bin/lf-eval" 2>/dev/null || true
# 门面命令（跨两个技能转发；单独装本技能时也带上，缺对端时会明确报错而不是静默）
if [ -f "$SRC/bin/lf" ]; then
  cp "$SRC/bin/lf" "$DEST/bin/lf" 2>/dev/null && chmod +x "$DEST/bin/lf" 2>/dev/null || true
fi
[ -f "$DEST/install.sh" ] && chmod +x "$DEST/install.sh" 2>/dev/null || true

printf '[%s] 已安装 → %s\n' "$PROG" "$DEST"
printf '[%s] 下一步：\n' "$PROG"
printf '  %s/bin/lf-eval --help\n' "$DEST"
printf '  %s/bin/lf-eval health\n' "$DEST"
printf '  %s/bin/lf eval health   # 门面（需同时装 langfuse-trace）\n' "$DEST"
printf '  凭据：LANGFUSE_PUBLIC_KEY / LANGFUSE_SECRET_KEY，或 %s/.config/langfuse/credentials（chmod 600）\n' "$HOME"
printf '  写面令牌（公网 /eval）：LANGFUSE_EVAL_TOKEN 或 --eval-token\n'
exit 0
