#!/usr/bin/env bash
# install-script.spec.sh —— wave-p4 安装脚本功能验收（真实执行 install.sh + install.ps1 静态契约）。
#
# 契约真值源：.dev-team/contract-matrix-wave-p4-install-and-windows-update.md
#   （C-P4-4/5/6/7 + v2 §5：纯 POSIX 清单解析、sha256/size 校验、asset 名校验、
#    平台映射与拒绝、ps1 静态断言、门禁接线）。
# 用法：bash scripts/install-script.spec.sh
# 退出码：0 全部通过 / 1 存在失败（红相：install.sh/install.ps1/README 等未实现时必须非零）。
# 约束：所有 sha256 运行时计算（不写裸 64 位 hex）；所有夹具在 mktemp 沙箱内，EXIT 清理。
set -uo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
INSTALL_SH="$REPO_ROOT/scripts/install.sh"
INSTALL_PS1="$REPO_ROOT/scripts/install.ps1"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/pony-install-script-spec.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT INT TERM

FAIL=0
pass() { printf 'PASS %s\n' "$1"; }
fail() { printf 'FAIL %s\n' "$1" >&2; FAIL=1; }
check() { local name="$1"; shift; if "$@" >/dev/null 2>&1; then pass "$name"; else fail "$name"; fi; }

VERSION="$(sed -n 's/^[[:space:]]*"version"[[:space:]]*:[[:space:]]*"\([0-9][0-9]*\.[0-9][0-9]*\.[0-9][0-9]*\)".*/\1/p' "$REPO_ROOT/package.json" | head -n 1)"
if [ -z "$VERSION" ]; then
  echo "FAIL 无法从 package.json 解析版本（夹具前置失败）" >&2
  exit 1
fi

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  else
    openssl dgst -sha256 "$1" | awk '{print $NF}'
  fi
}
size_of() { wc -c < "$1" | tr -d '[:space:]'; }

# ── 夹具：三平台 payload（长度刻意不同，便于按 size 行做畸形注入）────────────────
PAYLOAD_DIR="$WORK/payloads"
mkdir -p "$PAYLOAD_DIR"
X86_PAYLOAD="$PAYLOAD_DIR/x86.bin"
ARM_PAYLOAD="$PAYLOAD_DIR/arm.bin"
WIN_PAYLOAD="$PAYLOAD_DIR/win.exe"
printf 'PONY-X86-%s\n' "$VERSION" > "$X86_PAYLOAD"
printf 'PONY-AARCH64-LONGER-PAYLOAD-%s-EXTRA-BYTES\n' "$VERSION" > "$ARM_PAYLOAD"
printf 'MZ-WIN-%s\n' "$VERSION" > "$WIN_PAYLOAD"

ASSET_X86="pony-tui_${VERSION}_linux-x86_64"
ASSET_ARM="pony-tui_${VERSION}_linux-aarch64"
ASSET_WIN="pony-tui_${VERSION}_windows-x86_64.exe"
SHA_X86="$(sha256_of "$X86_PAYLOAD")"
SHA_ARM="$(sha256_of "$ARM_PAYLOAD")"
SHA_WIN="$(sha256_of "$WIN_PAYLOAD")"
SIZE_X86="$(size_of "$X86_PAYLOAD")"
SIZE_ARM="$(size_of "$ARM_PAYLOAD")"
SIZE_WIN="$(size_of "$WIN_PAYLOAD")"

# 与 scripts/build-cli-manifest.mjs 产物同形的 pretty 多行 JSON（键序 schema/surface/version/
# generated_at/platforms；平台按字典序 linux-aarch64 / linux-x86_64 / windows-x86_64）。
write_manifest_full() {
  local out="$1" version="$2" x86_asset="$3" x86_sha="$4" x86_size="$5"
  local arm_asset="$6" arm_sha="$7" arm_size="$8"
  local win_asset="$9" win_sha="${10}" win_size="${11}"
  cat > "$out" <<EOF
{
  "schema": "pony-cli-manifest",
  "surface": "cli",
  "version": "$version",
  "generated_at": "2026-12-17T00:00:00Z",
  "platforms": {
    "linux-aarch64": {
      "asset": "$arm_asset",
      "sha256": "$arm_sha",
      "size": $arm_size
    },
    "linux-x86_64": {
      "asset": "$x86_asset",
      "sha256": "$x86_sha",
      "size": $x86_size
    },
    "windows-x86_64": {
      "asset": "$win_asset",
      "sha256": "$win_sha",
      "size": $win_size
    }
  }
}
EOF
}

base_manifest() { # <out> [version] [x86_sha] [x86_size]
  local out="$1" version="${2:-$VERSION}" x86_sha="${3:-$SHA_X86}" x86_size="${4:-$SIZE_X86}"
  write_manifest_full "$out" "$version" \
    "$ASSET_X86" "$x86_sha" "$x86_size" \
    "$ASSET_ARM" "$SHA_ARM" "$SIZE_ARM" \
    "$ASSET_WIN" "$SHA_WIN" "$SIZE_WIN"
}

fixture_dir() { # <name>：建 case 目录并放入清单同目录的三平台资产；stdout 输出目录路径
  local dir="$WORK/cases/$1"
  mkdir -p "$dir"
  cp "$X86_PAYLOAD" "$dir/$ASSET_X86"
  cp "$ARM_PAYLOAD" "$dir/$ASSET_ARM"
  cp "$WIN_PAYLOAD" "$dir/$ASSET_WIN"
  printf '%s' "$dir"
}

RUN_OUT=""
RUN_CODE=0
run_install() {
  # 清掉外层可能泄漏的变量，再应用调用方给定的 KEY=VALUE 或 PATH=...
  RUN_OUT="$(env -u PONY_MANIFEST_URL -u PONY_INSTALL_DIR -u PONY_INSTALL_PLATFORM \
    "$@" bash "$INSTALL_SH" </dev/null 2>&1)"
  RUN_CODE=$?
}

assert_install_rejected() { # <name> <manifest> [platform] [reason]
  local name="$1" manifest="$2" platform="${3:-linux-x86_64}" reason="${4:-}"
  if [ ! -f "$INSTALL_SH" ]; then
    fail "$name 无法验证：scripts/install.sh 不存在"
    return 0
  fi
  local case_dir inst old
  case_dir="$(dirname "$manifest")"
  inst="$case_dir/bin"
  mkdir -p "$inst"
  old="$case_dir/old-pony.snapshot"
  printf 'OLD-PONY-BINARY\n' > "$inst/pony"
  cp "$inst/pony" "$old"
  run_install PONY_MANIFEST_URL="file://$manifest" PONY_INSTALL_DIR="$inst" \
    PONY_INSTALL_PLATFORM="$platform"
  if [ "$RUN_CODE" -eq 0 ]; then
    fail "$name 必须非零退出（实际 exit 0；输出：$RUN_OUT）"
  else
    pass "$name 拒绝（exit $RUN_CODE）"
  fi
  if [ -n "$reason" ]; then
    case "$RUN_OUT" in
      *"$reason"*) pass "$name 拒绝原因命中：$reason" ;;
      *) fail "$name 拒绝原因缺失（期望含 $reason；实际：$RUN_OUT）" ;;
    esac
  fi
  if cmp -s "$inst/pony" "$old"; then
    pass "$name 旧 pony 不变"
  else
    fail "$name 旧 pony 被改动"
  fi
  local names
  names="$(ls -A "$inst" 2>/dev/null | tr '\n' ' ')"
  if [ "$names" = "pony " ]; then
    pass "$name 无临时残留"
  else
    fail "$name 临时残留或多余文件：[${names}]"
  fi
}

# ── T1：真实平台 Linux x86_64 happy path（不设 PONY_INSTALL_PLATFORM）────────────
D="$(fixture_dir t1)"
base_manifest "$D/pony-cli-latest.json"
run_install PONY_MANIFEST_URL="file://$D/pony-cli-latest.json" PONY_INSTALL_DIR="$D/bin"
if [ "$RUN_CODE" -eq 0 ]; then pass "T1 真 Linux x86_64 安装 exit 0"; else fail "T1 exit $RUN_CODE（输出：$RUN_OUT）"; fi
check "T1 安装产物 pony 存在且可执行" test -x "$D/bin/pony"
check "T1 安装内容 == x86 payload" cmp -s "$D/bin/pony" "$X86_PAYLOAD"
names="$(ls -A "$D/bin" 2>/dev/null | tr '\n' ' ')"
if [ "$names" = "pony " ]; then
  pass "T1 无 ponycli 且无 .new/.part 残留"
else
  fail "T1 安装目录内容异常（期望仅 pony）：[${names}]"
fi
case "$RUN_OUT" in
  *"$VERSION"*) pass "T1 输出含版本号 $VERSION" ;;
  *) fail "T1 输出缺少版本号：$RUN_OUT" ;;
esac
case "$RUN_OUT" in
  *"$D/bin"*) pass "T1 输出含安装路径" ;;
  *) fail "T1 输出缺少安装路径 $D/bin：$RUN_OUT" ;;
esac

# ── T2：PONY_INSTALL_PLATFORM 覆盖 linux-aarch64 + uname 桩真实检测 ─────────────
D="$(fixture_dir t2)"
base_manifest "$D/pony-cli-latest.json"
run_install PONY_MANIFEST_URL="file://$D/pony-cli-latest.json" PONY_INSTALL_DIR="$D/bin" \
  PONY_INSTALL_PLATFORM=linux-aarch64
if [ "$RUN_CODE" -eq 0 ]; then pass "T2 覆盖 linux-aarch64 安装 exit 0"; else fail "T2 覆盖 exit $RUN_CODE（输出：$RUN_OUT）"; fi
check "T2 内容 == aarch64 payload" cmp -s "$D/bin/pony" "$ARM_PAYLOAD"
names="$(ls -A "$D/bin" 2>/dev/null | tr '\n' ' ')"
if [ "$names" = "pony " ]; then pass "T2 目录无 ponycli/无临时残留"; else fail "T2 目录异常：[${names}]"; fi

STUB_ARM="$WORK/stub-aarch64"
mkdir -p "$STUB_ARM"
cat > "$STUB_ARM/uname" <<'SH'
#!/bin/sh
case "${1:-}" in
  -s) echo Linux ;;
  -m) echo aarch64 ;;
  -a) echo "Linux pony 6.0.0 #1 aarch64 GNU/Linux" ;;
  *) echo Linux ;;
esac
SH
chmod +x "$STUB_ARM/uname"
D="$(fixture_dir t2-uname)"
base_manifest "$D/pony-cli-latest.json"
run_install PATH="$STUB_ARM:$PATH" PONY_MANIFEST_URL="file://$D/pony-cli-latest.json" \
  PONY_INSTALL_DIR="$D/bin"
if [ "$RUN_CODE" -eq 0 ]; then pass "T2 uname 桩 aarch64 安装 exit 0"; else fail "T2 uname 桩 exit $RUN_CODE（输出：$RUN_OUT）"; fi
check "T2 uname 桩选中 aarch64 资产" cmp -s "$D/bin/pony" "$ARM_PAYLOAD"

# ── T3/T4：sha256 不符 / 声明 size 不符 → 非零退出、旧件不变、无残留 ─────────────
D="$(fixture_dir t3)"
base_manifest "$D/pony-cli-latest.json" "" "$SHA_ARM"
assert_install_rejected "T3 sha256 不符" "$D/pony-cli-latest.json"

D="$(fixture_dir t4)"
base_manifest "$D/pony-cli-latest.json" "" "$SHA_X86" "$((SIZE_X86 + 1))"
assert_install_rejected "T4 声明 size 不符" "$D/pony-cli-latest.json"

# ── T5：Darwin 拒绝 + macos 覆盖拒绝 ────────────────────────────────────────────
if [ ! -f "$INSTALL_SH" ]; then
  fail "T5 Darwin 平台拒绝 无法验证：scripts/install.sh 不存在"
  fail "T5 macos 覆盖拒绝 无法验证：scripts/install.sh 不存在"
else
STUB_DARWIN="$WORK/stub-darwin"
mkdir -p "$STUB_DARWIN"
cat > "$STUB_DARWIN/uname" <<'SH'
#!/bin/sh
case "${1:-}" in
  -s) echo Darwin ;;
  -m) echo x86_64 ;;
  *) echo Darwin ;;
esac
SH
chmod +x "$STUB_DARWIN/uname"
D="$(fixture_dir t5-darwin)"
base_manifest "$D/pony-cli-latest.json"
run_install PATH="$STUB_DARWIN:$PATH" PONY_MANIFEST_URL="file://$D/pony-cli-latest.json" \
  PONY_INSTALL_DIR="$D/bin"
if [ "$RUN_CODE" -ne 0 ]; then pass "T5 Darwin 平台拒绝（exit $RUN_CODE）"; else fail "T5 Darwin 必须非零退出（输出：$RUN_OUT）"; fi
lower="$(printf '%s' "$RUN_OUT" | tr '[:upper:]' '[:lower:]')"
case "$lower" in
  *macos*|*不支持*|*未发布*) pass "T5 Darwin 输出含拒绝原因" ;;
  *) fail "T5 Darwin 输出缺少原因（期望 macOS/不支持/未发布）：$RUN_OUT" ;;
esac
if [ ! -e "$D/bin/pony" ]; then pass "T5 Darwin 不落盘目标"; else fail "T5 Darwin 竟写入了 pony"; fi

D="$(fixture_dir t5-macos-override)"
base_manifest "$D/pony-cli-latest.json"
run_install PONY_MANIFEST_URL="file://$D/pony-cli-latest.json" PONY_INSTALL_DIR="$D/bin" \
  PONY_INSTALL_PLATFORM=macos-aarch64
if [ "$RUN_CODE" -ne 0 ]; then pass "T5 macos 覆盖拒绝（exit $RUN_CODE）"; else fail "T5 macos 覆盖必须非零退出（输出：$RUN_OUT）"; fi
lower="$(printf '%s' "$RUN_OUT" | tr '[:upper:]' '[:lower:]')"
case "$lower" in
  *macos*|*不支持*|*未发布*) pass "T5 macos 覆盖输出含拒绝原因" ;;
  *) fail "T5 macos 覆盖输出缺少原因：$RUN_OUT" ;;
esac
fi

# ── T6：恶意 asset 名（路径穿越）→ 非零且目录外无写入 ───────────────────────────
t6_case() { # <label> <evil_asset>
  local label="$1" evil_asset="$2"
  if [ ! -f "$INSTALL_SH" ]; then
    fail "T6 $label 无法验证：scripts/install.sh 不存在"
    return 0
  fi
  local root="$WORK/t6/$label"
  local case_dir="$root/case"
  local inst="$root/bin"
  mkdir -p "$case_dir"
  mkdir -p "$case_dir/${ASSET_X86}" # 让 `<asset>/../../evil` 在文件系统上可解析（若未校验）
  local evil_file="$root/evil"
  printf 'EVIL-TRAVERSAL-PAYLOAD\n' > "$evil_file"
  local evil_sha evil_size
  evil_sha="$(sha256_of "$evil_file")"
  evil_size="$(size_of "$evil_file")"
  write_manifest_full "$case_dir/pony-cli-latest.json" "$VERSION" \
    "$evil_asset" "$evil_sha" "$evil_size" \
    "$ASSET_ARM" "$SHA_ARM" "$SIZE_ARM" \
    "$ASSET_WIN" "$SHA_WIN" "$SIZE_WIN"
  run_install PONY_MANIFEST_URL="file://$case_dir/pony-cli-latest.json" \
    PONY_INSTALL_DIR="$inst" PONY_INSTALL_PLATFORM=linux-x86_64
  if [ "$RUN_CODE" -ne 0 ]; then pass "T6 $label 恶意 asset 拒绝（exit $RUN_CODE）"; else fail "T6 $label 恶意 asset 竟成功（输出：$RUN_OUT）"; fi
  if [ ! -e "$inst/pony" ]; then pass "T6 $label 未安装穿越资产"; else fail "T6 $label 安装了穿越资产"; fi
  if [ "$(cat "$evil_file" 2>/dev/null)" = "EVIL-TRAVERSAL-PAYLOAD" ]; then
    pass "T6 $label 目录外文件未被改写"
  else
    fail "T6 $label 目录外文件被改动"
  fi
  local unexpected
  unexpected="$(ls -A "$root" 2>/dev/null | grep -Ev '^(case|evil|bin)$' | tr '\n' ' ')"
  if [ -z "$unexpected" ]; then pass "T6 $label 安装目录外无新增产物"; else fail "T6 $label 越界产物：[${unexpected}]"; fi
  if [ -e "$inst" ]; then
    local inst_names
    inst_names="$(ls -A "$inst" 2>/dev/null | tr '\n' ' ')"
    if [ -n "$inst_names" ]; then fail "T6 $label 安装目录出现残留：[$inst_names]"; else pass "T6 $label 安装目录为空"; fi
  fi
  if [ -e "$WORK/evil" ]; then fail "T6 $label 写到沙箱顶层 evil"; else pass "T6 $label 沙箱无越界文件"; fi
}
t6_case t6a "../evil"
t6_case t6b "pony-tui_${VERSION}_linux-x86_64/../../evil"

# ── T7：畸形清单（缺字段 / 坏 hex / 坏版本 / 重复平台 / 缺当前平台）────────────
D="$(fixture_dir t7-missing-sha)"
base_manifest "$D/pony-cli-latest.json"
sed "/\"sha256\": \"$SHA_X86\"/d" "$D/pony-cli-latest.json" > "$D/pony-cli-latest.json.tmp"
mv "$D/pony-cli-latest.json.tmp" "$D/pony-cli-latest.json"
assert_install_rejected "T7 缺 sha256" "$D/pony-cli-latest.json"

D="$(fixture_dir t7-missing-size)"
base_manifest "$D/pony-cli-latest.json"
sed -e "/\"size\": $SIZE_X86/d" -e "s/\"sha256\": \"$SHA_X86\",/\"sha256\": \"$SHA_X86\"/" \
  "$D/pony-cli-latest.json" > "$D/pony-cli-latest.json.tmp"
mv "$D/pony-cli-latest.json.tmp" "$D/pony-cli-latest.json"
assert_install_rejected "T7 缺 size" "$D/pony-cli-latest.json"

D="$(fixture_dir t7-short-sha)"
base_manifest "$D/pony-cli-latest.json" "" "${SHA_X86%?}"
assert_install_rejected "T7 坏 hex 长度（63 位）" "$D/pony-cli-latest.json"

D="$(fixture_dir t7-bad-version)"
base_manifest "$D/pony-cli-latest.json" "v${VERSION}"
assert_install_rejected "T7 version 非 X.Y.Z" "$D/pony-cli-latest.json"

D="$(fixture_dir t7-bad-surface)"
base_manifest "$D/pony-cli-latest.json"
sed 's/"surface": "cli",/"surface": "desktop",/' \
  "$D/pony-cli-latest.json" > "$D/pony-cli-latest.json.tmp"
mv "$D/pony-cli-latest.json.tmp" "$D/pony-cli-latest.json"
assert_install_rejected "T7 surface 非 cli" "$D/pony-cli-latest.json" "linux-x86_64" "surface must be cli"

D="$(fixture_dir t7-dup-platform)"
{
  printf '{\n'
  printf '  "schema": "pony-cli-manifest",\n'
  printf '  "version": "%s",\n' "$VERSION"
  printf '  "generated_at": "2026-12-17T00:00:00Z",\n'
  printf '  "platforms": {\n'
  printf '    "linux-x86_64": {\n      "asset": "%s",\n      "sha256": "%s",\n      "size": %s\n    },\n' "$ASSET_X86" "$SHA_X86" "$SIZE_X86"
  printf '    "linux-x86_64": {\n      "asset": "%s",\n      "sha256": "%s",\n      "size": %s\n    },\n' "$ASSET_X86" "$SHA_X86" "$SIZE_X86"
  printf '    "linux-aarch64": {\n      "asset": "%s",\n      "sha256": "%s",\n      "size": %s\n    },\n' "$ASSET_ARM" "$SHA_ARM" "$SIZE_ARM"
  printf '    "windows-x86_64": {\n      "asset": "%s",\n      "sha256": "%s",\n      "size": %s\n    }\n' "$ASSET_WIN" "$SHA_WIN" "$SIZE_WIN"
  printf '  }\n}\n'
} > "$D/pony-cli-latest.json"
assert_install_rejected "T7 重复平台块" "$D/pony-cli-latest.json"

D="$(fixture_dir t7-missing-platform)"
{
  printf '{\n'
  printf '  "schema": "pony-cli-manifest",\n'
  printf '  "version": "%s",\n' "$VERSION"
  printf '  "generated_at": "2026-12-17T00:00:00Z",\n'
  printf '  "platforms": {\n'
  printf '    "linux-x86_64": {\n      "asset": "%s",\n      "sha256": "%s",\n      "size": %s\n    }\n' "$ASSET_X86" "$SHA_X86" "$SIZE_X86"
  printf '  }\n}\n'
} > "$D/pony-cli-latest.json"
assert_install_rejected "T7 清单缺当前平台" "$D/pony-cli-latest.json" linux-aarch64

# ── T8：install.ps1 静态断言（本机不执行 PowerShell）─────────────────────────────
if [ ! -f "$INSTALL_PS1" ]; then
  fail "T8 install.ps1 存在"
else
  pass "T8 install.ps1 存在"
  if [ "$(LC_ALL=C tr -d '\000-\177' < "$INSTALL_PS1" | wc -c | tr -d '[:space:]')" -eq 0 ]; then
    pass "T8 install.ps1 全 ASCII"
  else
    fail "T8 install.ps1 含非 ASCII 字节"
  fi
  check "T8 含 Get-FileHash" grep -Fq 'Get-FileHash' "$INSTALL_PS1"
  check "T8 含 SHA256" grep -Fq 'SHA256' "$INSTALL_PS1"
  check "T8 含 windows-x86_64" grep -Fq 'windows-x86_64' "$INSTALL_PS1"
  check "T8 含 pony.exe" grep -Fq 'pony.exe' "$INSTALL_PS1"
  check "T8 含 Invoke-PonyPosixTwin -Name 'install'" grep -Fq "Invoke-PonyPosixTwin -Name 'install'" "$INSTALL_PS1"
  check "T8 含 -WindowsOnly" grep -Fq -- '-WindowsOnly' "$INSTALL_PS1"
  check "T8 含 SmartScreen" grep -Fq 'SmartScreen' "$INSTALL_PS1"
  check "T8 校验 manifest surface" grep -Fq 'manifest.surface' "$INSTALL_PS1"
  check "T8 含 if (\$PSScriptRoot) 守卫" grep -Fq 'if ($PSScriptRoot)' "$INSTALL_PS1"
  if grep -v '^[[:space:]]*#' "$INSTALL_PS1" | grep -q 'PATH'; then
    pass "T8 含 PATH 更新"
  else
    fail "T8 非注释行缺少 PATH 更新"
  fi
  if grep -v '^[[:space:]]*#' "$INSTALL_PS1" | grep -E 'ponycli(\.exe)?' \
    | grep -Eiq 'Copy-Item|Move-Item|Install-|\[System\.IO\.File\]::'; then
    fail "T8 存在安装 ponycli.exe 的 Copy/Move/Install 行"
  else
    pass "T8 不安装 ponycli.exe"
  fi
  if grep -qi 'Invoke-Expression' "$INSTALL_PS1"; then
    fail "T8 不得含 Invoke-Expression"
  else
    pass "T8 不含 Invoke-Expression"
  fi
fi

# ── T9：portability 门禁 + package.json 接线 ────────────────────────────────────
out="$(cd "$REPO_ROOT" && bash scripts/check-ps1-portability.sh 2>&1)"; code=$?
if [ "$code" -eq 0 ]; then pass "T9 check-ps1-portability.sh exit 0"; else fail "T9 check-ps1-portability.sh exit $code：$out"; fi
out="$(cd "$REPO_ROOT" && bash scripts/check-ps1-portability.spec.sh 2>&1)"; code=$?
if [ "$code" -eq 0 ]; then pass "T9 check-ps1-portability.spec.sh exit 0"; else fail "T9 check-ps1-portability.spec.sh exit $code：$out"; fi
check "T9 package.json 登记 install-script:selftest" \
  grep -Fq '"install-script:selftest": "bash scripts/install-script.spec.sh"' "$REPO_ROOT/package.json"
verify_line="$(grep -F '"verify":' "$REPO_ROOT/package.json")"
case "$verify_line" in
  *'npm run install-cli:selftest && npm run install-script:selftest'*)
    pass "T9 verify 紧随 install-cli:selftest 引用 install-script:selftest" ;;
  *) fail "T9 verify 未按契约接入 npm run install-script:selftest" ;;
esac

# ── T10：install.sh 纯 POSIX，不依赖 jq/node ────────────────────────────────────
if [ ! -f "$INSTALL_SH" ]; then
  fail "T10 install.sh 存在"
else
  pass "T10 install.sh 存在"
  if grep -q 'jq ' "$INSTALL_SH"; then fail "T10 install.sh 不得调用 jq"; else pass "T10 install.sh 不含 jq 调用"; fi
  if grep -v '^[[:space:]]*#' "$INSTALL_SH" | grep -Eq '(^|[^A-Za-z0-9_])node([[:space:]]|$)'; then
    fail "T10 install.sh 不得调用 node"
  else
    pass "T10 install.sh 不含 node 调用"
  fi
  first_line="$(head -n 1 "$INSTALL_SH")"
  case "$first_line" in
    *sh) pass "T10 install.sh shebang 为 POSIX sh" ;;
    *) fail "T10 install.sh shebang 非 POSIX sh：$first_line" ;;
  esac
fi

if [ "$FAIL" -ne 0 ]; then
  echo "install-script.spec: FAILED"
  exit 1
fi
echo "install-script.spec: PASS"
