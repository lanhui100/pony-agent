#!/usr/bin/env bash
# install-script-adversarial.spec.sh —— wave-p4 L2-AT 对抗破坏测试（install.sh / install.ps1 / 契约静态）
#
# 契约真值源：.dev-team/contract-matrix-wave-p4-install-and-windows-update.md
#   （C-P4-4/5/6/7 + v2 §5；恶意清单/路径穿越/哈希/尺寸/脚本静态安全不变量）
# 判定口径：
#   - 恶意或畸形输入必须 fail-closed（非零退出），且既有 pony 不被破坏、无临时残留/越界文件、无 ponycli；
#   - 合法但对抗的输入（大写 sha256、含空格安装目录、1 字节 payload）不得被误杀；
#   - install.ps1 / install.sh / package.json 的静态安全不变量逐条断言。
# 约束：全部 sha256 运行时计算（不写裸 64 位 hex）；夹具在 mktemp 沙箱内，trap EXIT 清理。
# 环境标注：[L2-AT DEGRADED: 无新增运行时注入面(无新增常驻HTTP服务/线程/锁（CI 夹具含一次性本地 python http.server）)；对抗面=恶意清单/路径/哈希/脚本静态]
#
# 用法：bash scripts/install-script-adversarial.spec.sh
# 退出码：0 全部通过 / 1 存在失败（红相：install.sh/install.ps1 未实现时必须非零）/ 2 夹具前置失败
set -uo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
INSTALL_SH="$REPO_ROOT/scripts/install.sh"
INSTALL_PS1="$REPO_ROOT/scripts/install.ps1"
PACKAGE_JSON="$REPO_ROOT/package.json"

SANDBOX="$(mktemp -d "${TMPDIR:-/tmp}/pony-install-adv.XXXXXX")" || {
  echo "夹具前置失败：mktemp -d 失败" >&2
  exit 2
}
trap 'rm -rf "$SANDBOX"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

PASS_COUNT=0
FAIL_COUNT=0

pass() {
  PASS_COUNT=$((PASS_COUNT + 1))
  printf 'PASS %s\n' "$1"
}

fail() {
  FAIL_COUNT=$((FAIL_COUNT + 1))
  if [ "$#" -ge 2 ] && [ -n "${2:-}" ]; then
    printf 'FAIL %s :: %s\n' "$1" "$(printf '%s' "$2" | tr '\n' ' ' | head -c 240)"
  else
    printf 'FAIL %s\n' "$1"
  fi
}

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  elif command -v openssl >/dev/null 2>&1; then
    openssl dgst -sha256 "$1" | awk '{print $NF}'
  else
    echo "夹具前置失败：无 sha256 工具" >&2
    return 127
  fi
}

size_of() { wc -c < "$1" | tr -d '[:space:]'; }

# 确定性填充载荷（size 字节全 'A'）
make_payload() {
  head -c "$2" /dev/zero | tr '\000' 'A' > "$1"
}

VERSION="$(sed -n 's/^[[:space:]]*"version"[[:space:]]*:[[:space:]]*"\([0-9][0-9]*\.[0-9][0-9]*\.[0-9][0-9]*\)".*/\1/p' "$PACKAGE_JSON" | head -n 1)"
if [ -z "$VERSION" ]; then
  echo "夹具前置失败：无法从 package.json 解析版本号" >&2
  exit 2
fi
ASSET="pony-tui_${VERSION}_linux-x86_64"

# 夹具自检：确保后续失败来自实现缺失/违约，而非夹具工具异常
make_payload "$SANDBOX/sanity.bin" 100
SANITY_SHA="$(sha256_of "$SANDBOX/sanity.bin")"
if printf '%s' "$SANITY_SHA" | grep -Eq '^[0-9a-f]{64}$' && [ "$(size_of "$SANDBOX/sanity.bin")" = "100" ]; then
  pass "夹具自检：确定性 payload/sha256/size 工具可用（version=$VERSION）"
else
  fail "夹具自检失败：sha256/size 工具输出异常" "$SANITY_SHA"
fi

snapshot_tree() { (cd "$1" && find . -mindepth 1 | LC_ALL=C sort); }

RUN_OUT=""
RUN_CODE=0
run_install() {
  RUN_OUT="$(env -u PONY_MANIFEST_URL -u PONY_INSTALL_DIR -u PONY_INSTALL_PLATFORM \
    "$@" bash "$INSTALL_SH" </dev/null 2>&1)"
  RUN_CODE=$?
}

write_manifest() { # <out> <version> <platforms_body>
  local out="$1" version="$2" body="$3"
  {
    printf '{\n'
    printf '  "schema": "pony-cli-manifest",\n'
    printf '  "version": "%s",\n' "$version"
    printf '  "generated_at": "2026-12-17T00:00:00Z",\n'
    printf '  "platforms": {\n'
    printf '%s\n' "$body"
    printf '  }\n'
    printf '}\n'
  } > "$out"
}

block_full() { # platform asset sha size_raw
  printf '    "%s": {\n      "asset": "%s",\n      "sha256": "%s",\n      "size": %s\n    }' "$1" "$2" "$3" "$4"
}
block_no_sha() { # platform asset size_raw
  printf '    "%s": {\n      "asset": "%s",\n      "size": %s\n    }' "$1" "$2" "$3"
}
block_no_size() { # platform asset sha
  printf '    "%s": {\n      "asset": "%s",\n      "sha256": "%s"\n    }' "$1" "$2" "$3"
}
block_no_asset() { # platform sha size_raw
  printf '    "%s": {\n      "sha256": "%s",\n      "size": %s\n    }' "$1" "$2" "$3"
}

write_manifest_raw_asset() { # out asset_json_content sha size platform
  local out="$1" asset_content="$2" sha="$3" size="$4" platform="$5"
  {
    printf '{\n'
    printf '  "schema": "pony-cli-manifest",\n'
    printf '  "version": "%s",\n' "$VERSION"
    printf '  "generated_at": "2026-12-17T00:00:00Z",\n'
    printf '  "platforms": {\n'
    printf '    "%s": {\n' "$platform"
    printf '      "asset": "%s",\n' "$asset_content"
    printf '      "sha256": "%s",\n' "$sha"
    printf '      "size": %s\n' "$size"
    printf '    }\n'
    printf '  }\n'
    printf '}\n'
  } > "$out"
}

RC_NAME=""
RC_DIR=""
RC_MANIFEST=""
RC_PLATFORM="linux-x86_64"
RC_PAYLOAD=""
RC_SHA=""
RC_SIZE=100

prepare_reject() { # <case-name>
  RC_NAME="$1"
  RC_PLATFORM="linux-x86_64"
  RC_DIR="$SANDBOX/case-$1"
  RC_MANIFEST="$RC_DIR/dist/pony-cli-latest.json"
  mkdir -p "$RC_DIR/dist" "$RC_DIR/bin"
  printf 'OLD-PONY-SENTINEL\n' > "$RC_DIR/bin/pony"
  chmod 755 "$RC_DIR/bin/pony"
  RC_PAYLOAD="$RC_DIR/dist/$ASSET"
  make_payload "$RC_PAYLOAD" 100
  RC_SHA="$(sha256_of "$RC_PAYLOAD")"
  RC_SIZE=100
}

run_reject_case() {
  local name="$RC_NAME" manifest="$RC_MANIFEST" platform="$RC_PLATFORM" case_dir="$RC_DIR"
  if [ ! -f "$INSTALL_SH" ]; then
    fail "$name：scripts/install.sh 缺失（实现未落盘，无法执行对抗用例）"
    return 0
  fi
  local before after
  before="$(snapshot_tree "$case_dir")"
  run_install PONY_MANIFEST_URL="file://$manifest" PONY_INSTALL_DIR="$case_dir/bin" PONY_INSTALL_PLATFORM="$platform"
  if [ "$RUN_CODE" -ne 0 ]; then
    pass "$name：拒绝（exit $RUN_CODE）"
  else
    fail "$name：应 fail-closed 非零退出却 exit 0" "$RUN_OUT"
  fi
  if [ ! -L "$case_dir/bin/pony" ] && [ -f "$case_dir/bin/pony" ] && [ "$(cat "$case_dir/bin/pony")" = "OLD-PONY-SENTINEL" ]; then
    pass "$name：既有 pony 未被破坏"
  else
    fail "$name：既有 pony 被破坏/删除"
  fi
  after="$(snapshot_tree "$case_dir")"
  if [ "$before" = "$after" ]; then
    pass "$name：目录树无变化（无临时残留/无越界文件）"
  else
    fail "$name：目录树发生变化（残留或越界写入）" \
      "before=[$(printf '%s' "$before" | tr '\n' ';')] after=[$(printf '%s' "$after" | tr '\n' ';')]"
  fi
  if find "$case_dir" -name 'ponycli*' -print | grep -q .; then
    fail "$name：竟创建 ponycli"
  else
    pass "$name：未创建 ponycli"
  fi
}

# ── A. 恶意/畸形清单注入（全部期望 fail-closed 且不破坏既有 pony）────────────────
# A1 重复平台键（platforms 内两个 linux-x86_64 对象）
prepare_reject dup-platform-key
write_manifest "$RC_MANIFEST" "$VERSION" "$(block_full "$RC_PLATFORM" "$ASSET" "$RC_SHA" "$RC_SIZE"),
$(block_full "$RC_PLATFORM" "$ASSET" "$RC_SHA" "$RC_SIZE")"
run_reject_case

# A2 缺 sha256
prepare_reject missing-sha256
write_manifest "$RC_MANIFEST" "$VERSION" "$(block_no_sha "$RC_PLATFORM" "$ASSET" "$RC_SIZE")"
run_reject_case

# A3 缺 size
prepare_reject missing-size
write_manifest "$RC_MANIFEST" "$VERSION" "$(block_no_size "$RC_PLATFORM" "$ASSET" "$RC_SHA")"
run_reject_case

# A4 缺 asset
prepare_reject missing-asset
write_manifest "$RC_MANIFEST" "$VERSION" "$(block_no_asset "$RC_PLATFORM" "$RC_SHA" "$RC_SIZE")"
run_reject_case

# A5 sha256 太短（63 位）
prepare_reject sha-too-short
write_manifest "$RC_MANIFEST" "$VERSION" "$(block_full "$RC_PLATFORM" "$ASSET" "${RC_SHA:0:63}" "$RC_SIZE")"
run_reject_case

# A6 sha256 太长（65 位）
prepare_reject sha-too-long
write_manifest "$RC_MANIFEST" "$VERSION" "$(block_full "$RC_PLATFORM" "$ASSET" "${RC_SHA}0" "$RC_SIZE")"
run_reject_case

# A7 sha256 非 hex（64 位但含 g）
prepare_reject sha-non-hex
write_manifest "$RC_MANIFEST" "$VERSION" "$(block_full "$RC_PLATFORM" "$ASSET" "${RC_SHA:0:63}g" "$RC_SIZE")"
run_reject_case

# A8 size 为负数
prepare_reject size-negative
write_manifest "$RC_MANIFEST" "$VERSION" "$(block_full "$RC_PLATFORM" "$ASSET" "$RC_SHA" -1)"
run_reject_case

# A9 size 为 0
prepare_reject size-zero
write_manifest "$RC_MANIFEST" "$VERSION" "$(block_full "$RC_PLATFORM" "$ASSET" "$RC_SHA" 0)"
run_reject_case

# A10 size 科学计数法（1e9）
prepare_reject size-scientific
write_manifest "$RC_MANIFEST" "$VERSION" "$(block_full "$RC_PLATFORM" "$ASSET" "$RC_SHA" 1e9)"
run_reject_case

# A11 size 非十进制（字符串 12abc）
prepare_reject size-non-decimal
write_manifest "$RC_MANIFEST" "$VERSION" "$(block_full "$RC_PLATFORM" "$ASSET" "$RC_SHA" '"12abc"')"
run_reject_case

# A12 version 非 X.Y.Z（0.1）
prepare_reject version-short
write_manifest "$RC_MANIFEST" "0.1" "$(block_full "$RC_PLATFORM" "pony-tui_0.1_linux-x86_64" "$RC_SHA" "$RC_SIZE")"
run_reject_case

# A13 version 带 v 前缀
prepare_reject version-v-prefix
write_manifest "$RC_MANIFEST" "v${VERSION}" "$(block_full "$RC_PLATFORM" "pony-tui_v${VERSION}_linux-x86_64" "$RC_SHA" "$RC_SIZE")"
run_reject_case

# A14 version 路径穿越
prepare_reject version-traversal
write_manifest "$RC_MANIFEST" "../../x" "$(block_full "$RC_PLATFORM" "$ASSET" "$RC_SHA" "$RC_SIZE")"
run_reject_case

# A15 截断 JSON（去掉末尾 }）
prepare_reject json-truncated
write_manifest "$RC_MANIFEST" "$VERSION" "$(block_full "$RC_PLATFORM" "$ASSET" "$RC_SHA" "$RC_SIZE")"
sed -i '$d' "$RC_MANIFEST"
run_reject_case

# A16 HTML 错误页
prepare_reject html-error-page
printf '<!DOCTYPE html>\n<html><body>404 Not Found</body></html>\n' > "$RC_MANIFEST"
run_reject_case

# A17 asset 路径穿越 ../evil
prepare_reject asset-traversal-dotdot
EVIL_DOTDOT="$RC_DIR/evil"
printf 'EVIL-DOTDOT-PAYLOAD\n' > "$EVIL_DOTDOT"
write_manifest "$RC_MANIFEST" "$VERSION" \
  "$(block_full "$RC_PLATFORM" "../evil" "$(sha256_of "$EVIL_DOTDOT")" "$(size_of "$EVIL_DOTDOT")")"
run_reject_case

# A18 asset 绝对路径 /tmp/evil
prepare_reject asset-absolute
TMP_EVIL="/tmp/evil"
if [ -e "$TMP_EVIL" ]; then TMP_EVIL_PRE="$(sha256_of "$TMP_EVIL" 2>/dev/null || echo UNREADABLE)"; else TMP_EVIL_PRE="ABSENT"; fi
write_manifest "$RC_MANIFEST" "$VERSION" "$(block_full "$RC_PLATFORM" "/tmp/evil" "$RC_SHA" "$RC_SIZE")"
run_reject_case
if [ -e "$TMP_EVIL" ]; then TMP_EVIL_POST="$(sha256_of "$TMP_EVIL" 2>/dev/null || echo UNREADABLE)"; else TMP_EVIL_POST="ABSENT"; fi
if [ "$TMP_EVIL_PRE" = "$TMP_EVIL_POST" ]; then
  pass "asset-absolute：/tmp/evil 未被创建/改写"
else
  fail "asset-absolute：/tmp/evil 被越界写入"
fi

# A19 asset 嵌套路径穿越 <asset>/../../evil
prepare_reject asset-nested-traversal
write_manifest "$RC_MANIFEST" "$VERSION" \
  "$(block_full "$RC_PLATFORM" "${ASSET}/../../evil" "$RC_SHA" "$RC_SIZE")"
run_reject_case

# A20 asset 含换行（JSON 转义 \n）
prepare_reject asset-newline
write_manifest_raw_asset "$RC_MANIFEST" "$ASSET"'\nEVIL' "$RC_SHA" "$RC_SIZE" "$RC_PLATFORM"
run_reject_case

# A21 asset 含引号（JSON 转义 \"）
prepare_reject asset-quote
write_manifest_raw_asset "$RC_MANIFEST" "$ASSET"'\" ; EVIL' "$RC_SHA" "$RC_SIZE" "$RC_PLATFORM"
run_reject_case

# A22 声明 size 偏大（实际 100，声明 101）
prepare_reject size-mismatch-too-big
write_manifest "$RC_MANIFEST" "$VERSION" "$(block_full "$RC_PLATFORM" "$ASSET" "$RC_SHA" "$((RC_SIZE + 1))")"
run_reject_case

# A23 声明 size 偏小（实际 100，声明 99）
prepare_reject size-mismatch-too-small
write_manifest "$RC_MANIFEST" "$VERSION" "$(block_full "$RC_PLATFORM" "$ASSET" "$RC_SHA" "$((RC_SIZE - 1))")"
run_reject_case

# A24 清单 platforms 无当前平台（只给 linux-aarch64，请求 linux-x86_64）
prepare_reject platform-missing
write_manifest "$RC_MANIFEST" "$VERSION" \
  "$(block_full "linux-aarch64" "pony-tui_${VERSION}_linux-aarch64" "$RC_SHA" "$RC_SIZE")"
run_reject_case
if [ ! -f "$INSTALL_SH" ]; then
  fail "platform-missing：明确原因无法验证（scripts/install.sh 缺失）"
elif [ -n "${RUN_OUT:-}" ] && printf '%s' "$RUN_OUT" | grep -Eiq 'linux-x86_64|platform|平台|缺失|未提供|missing|not found'; then
  pass "platform-missing：输出给出明确原因"
else
  fail "platform-missing：输出未给出明确原因" "$RUN_OUT"
fi

# ── B. 合法但对抗的输入（应成功，防门禁过严误杀）──────────────────────────────
assert_accept_success() { # <name> <manifest> <install_dir> <expected_payload>
  local name="$1" manifest="$2" inst="$3" expected="$4"
  if [ ! -f "$INSTALL_SH" ]; then
    fail "$name：scripts/install.sh 缺失（实现未落盘，无法执行正向对抗用例）"
    return 0
  fi
  run_install PONY_MANIFEST_URL="file://$manifest" PONY_INSTALL_DIR="$inst" PONY_INSTALL_PLATFORM="linux-x86_64"
  if [ "$RUN_CODE" -eq 0 ]; then
    pass "$name：安装 exit 0"
  else
    fail "$name：应成功却 exit $RUN_CODE" "$RUN_OUT"
  fi
  if [ -f "$inst/pony" ] && [ ! -L "$inst/pony" ] && [ -x "$inst/pony" ]; then
    pass "$name：pony 为可执行常规文件"
  else
    fail "$name：未安装可执行 pony"
  fi
  if [ -f "$inst/pony" ] && cmp -s "$inst/pony" "$expected"; then
    pass "$name：安装内容与 payload 一致"
  else
    fail "$name：安装内容与 payload 不一致"
  fi
  local names
  names="$(ls -A "$inst" 2>/dev/null | LC_ALL=C sort | tr '\n' ' ')"
  if [ "$names" = "pony " ]; then
    pass "$name：安装目录仅含 pony（无 ponycli/无临时残留）"
  else
    fail "$name：安装目录内容异常" "[$names]"
  fi
}

# B1 manifest sha256 用大写 hex → 归一化后成功
UP_DIR="$SANDBOX/accept-uppercase"
mkdir -p "$UP_DIR/dist"
UP_PAYLOAD="$UP_DIR/dist/$ASSET"
make_payload "$UP_PAYLOAD" 100
UP_SHA_LOWER="$(sha256_of "$UP_PAYLOAD")"
UP_SHA_UPPER="$(printf '%s' "$UP_SHA_LOWER" | tr 'a-f' 'A-F')"
if [ "$UP_SHA_UPPER" != "$UP_SHA_LOWER" ] && [ "${#UP_SHA_UPPER}" -eq 64 ]; then
  pass "夹具自检：大写 sha256 与原始不同（真实覆盖大小写归一化）"
else
  fail "夹具自检：大写 sha256 夹具未产生差异" "$UP_SHA_UPPER"
fi
write_manifest "$UP_DIR/dist/pony-cli-latest.json" "$VERSION" \
  "$(block_full "linux-x86_64" "$ASSET" "$UP_SHA_UPPER" 100)"
assert_accept_success "accept-uppercase-sha256" "$UP_DIR/dist/pony-cli-latest.json" \
  "$UP_DIR/bin" "$UP_PAYLOAD"

# B2 PONY_INSTALL_DIR 含空格
SP_DIR="$SANDBOX/accept-space"
mkdir -p "$SP_DIR/dist"
SP_PAYLOAD="$SP_DIR/dist/$ASSET"
make_payload "$SP_PAYLOAD" 100
SP_SHA="$(sha256_of "$SP_PAYLOAD")"
write_manifest "$SP_DIR/dist/pony-cli-latest.json" "$VERSION" \
  "$(block_full "linux-x86_64" "$ASSET" "$SP_SHA" 100)"
assert_accept_success "accept-install-dir-with-spaces" "$SP_DIR/dist/pony-cli-latest.json" \
  "$SP_DIR/my pony bin" "$SP_PAYLOAD"

# B3 极小 payload（1 字节，size 匹配）→ 成功（大小本身不是合法性判据）
TINY_DIR="$SANDBOX/accept-tiny"
mkdir -p "$TINY_DIR/dist"
TINY_PAYLOAD="$TINY_DIR/dist/$ASSET"
printf 'X' > "$TINY_PAYLOAD"
TINY_SHA="$(sha256_of "$TINY_PAYLOAD")"
write_manifest "$TINY_DIR/dist/pony-cli-latest.json" "$VERSION" \
  "$(block_full "linux-x86_64" "$ASSET" "$TINY_SHA" 1)"
assert_accept_success "accept-one-byte-payload" "$TINY_DIR/dist/pony-cli-latest.json" \
  "$TINY_DIR/bin" "$TINY_PAYLOAD"

# ── C. install.ps1 静态对抗断言（缺失也应报红）───────────────────────────────
PS1_CODE=""
ps1_contains() { # label fixed_string
  if printf '%s\n' "$PS1_CODE" | grep -qF -- "$2"; then
    pass "$1"
  else
    fail "$1"
  fi
}

if [ ! -f "$INSTALL_PS1" ]; then
  fail "install.ps1：存在（实现未落盘）"
else
  pass "install.ps1：存在"
  NON_ASCII="$(LC_ALL=C tr -d '\000-\177' < "$INSTALL_PS1" | wc -c | tr -d '[:space:]')"
  if [ "$NON_ASCII" -eq 0 ]; then
    pass "install.ps1：全 ASCII"
  else
    fail "install.ps1：含非 ASCII 字节（$NON_ASCII 字节）"
  fi
  PS1_CODE="$(grep -v -E '^[[:space:]]*#' "$INSTALL_PS1")"

  if printf '%s\n' "$PS1_CODE" | grep -Eiq 'Invoke-Expression|(^|[^A-Za-z0-9_])iex([^A-Za-z0-9_]|$)'; then
    fail "install.ps1：不得含 Invoke-Expression / iex 调用" \
      "$(printf '%s\n' "$PS1_CODE" | grep -Ei 'Invoke-Expression|(^|[^A-Za-z0-9_])iex([^A-Za-z0-9_]|$)' | head -n 1)"
  else
    pass "install.ps1：不含 Invoke-Expression / iex 调用"
  fi

  if printf '%s\n' "$PS1_CODE" | grep -Eiq 'SkipCertificateCheck|ServerCertificateValidationCallback'; then
    fail "install.ps1：不得含证书校验绕过" \
      "$(printf '%s\n' "$PS1_CODE" | grep -Ei 'SkipCertificateCheck|ServerCertificateValidationCallback' | head -n 1)"
  else
    pass "install.ps1：不含证书校验绕过"
  fi

  PONYCLI_LINES="$(printf '%s\n' "$PS1_CODE" | grep -Ei 'ponycli' \
    | grep -Evi '^[[:space:]]*(Write-Host|Write-Warning|Write-Output|Write-Verbose|echo)([[:space:]]|$)' || true)"
  PONYCLI_BAD="$(printf '%s\n' "$PONYCLI_LINES" \
    | grep -Ei 'Copy|Move|Install|Set-Content|Out-File|New-Item|Join-Path|\[System\.IO\.File\]::' | head -n 1 || true)"
  if [ -n "$PONYCLI_BAD" ]; then
    fail "install.ps1：不得含 ponycli.exe 的 Copy/Move/Install 目标" "$PONYCLI_BAD"
  else
    pass "install.ps1：无 ponycli.exe 的 Copy/Move/Install 目标"
  fi

  ps1_contains "install.ps1：含 Get-FileHash" "Get-FileHash"
  ps1_contains "install.ps1：含 SHA256" "SHA256"
  ps1_contains "install.ps1：含 windows-x86_64" "windows-x86_64"
  ps1_contains "install.ps1：含 pony.exe" "pony.exe"
  ps1_contains "install.ps1：含 Invoke-PonyPosixTwin -Name 'install'" "Invoke-PonyPosixTwin -Name 'install'"
  ps1_contains "install.ps1：含 -WindowsOnly" "-WindowsOnly"
  ps1_contains "install.ps1：含 if (\$PSScriptRoot) 守卫" 'if ($PSScriptRoot)'

  if printf '%s\n' "$PS1_CODE" | grep -Eiq 'OpenSubKey|SetEnvironmentVariable'; then
    pass "install.ps1：含 PATH 更新（Registry 或 SetEnvironmentVariable）"
  else
    fail "install.ps1：缺少 PATH 更新（Registry/SetEnvironmentVariable）"
  fi

  if printf '%s\n' "$PS1_CODE" | grep -qi 'SmartScreen'; then
    pass "install.ps1：含 SmartScreen 提示"
  else
    fail "install.ps1：缺少 SmartScreen 提示"
  fi

  if printf '%s\n' "$PS1_CODE" | grep -Fqi -- '$env:TEMP'; then
    fail "install.ps1：不得把下载临时文件写 \$env:TEMP（临时件应在安装目录）" \
      "$(printf '%s\n' "$PS1_CODE" | grep -Fi -- '$env:TEMP' | head -n 1)"
  else
    pass "install.ps1：不把下载临时文件写 \$env:TEMP"
  fi
  if printf '%s\n' "$PS1_CODE" | grep -Eiq 'GetTempPath|GetTempFileName'; then
    fail "install.ps1：不得使用系统临时目录 API 作为下载临时路径" \
      "$(printf '%s\n' "$PS1_CODE" | grep -Ei 'GetTempPath|GetTempFileName' | head -n 1)"
  else
    pass "install.ps1：不使用系统临时目录 API 作为下载临时路径"
  fi
fi

# ── D. 契约/脚本静态对抗（install.sh + package.json 接线）───────────────────────
if [ ! -f "$INSTALL_SH" ]; then
  fail "install.sh：存在（实现未落盘）"
else
  pass "install.sh：存在"
  if sh -n "$INSTALL_SH" 2>/dev/null; then
    pass "install.sh：POSIX sh -n 语法检查通过"
  else
    fail "install.sh：sh -n 失败" "$(sh -n "$INSTALL_SH" 2>&1)"
  fi
  SH_CODE="$(grep -v -E '^[[:space:]]*#' "$INSTALL_SH")"
  if printf '%s\n' "$SH_CODE" | grep -Eq '(^|[;&|()[:space:]])eval([[:space:]]|$)'; then
    fail "install.sh：不得使用 eval" \
      "$(printf '%s\n' "$SH_CODE" | grep -En '(^|[;&|()[:space:]])eval([[:space:]]|$)' | head -n 1)"
  else
    pass "install.sh：不使用 eval"
  fi
  if printf '%s\n' "$SH_CODE" | grep -Eq '(^|[;&|()[:space:]])read([[:space:]]|$)'; then
    fail "install.sh：不得读 stdin（静态查无 read 命令用于交互）" \
      "$(printf '%s\n' "$SH_CODE" | grep -En '(^|[;&|()[:space:]])read([[:space:]]|$)' | head -n 1)"
  else
    pass "install.sh：不读 stdin（无 read 命令）"
  fi
  if grep -qF -- 'https://github.com/lanhui100/pony-agent/releases/latest/download/pony-cli-latest.json' "$INSTALL_SH"; then
    pass "install.sh：默认 URL 为契约 https GitHub 地址"
  else
    fail "install.sh：缺默认 https URL（github.com/lanhui100/pony-agent releases/latest/download）"
  fi
fi

if grep -Fq '"install-script:selftest"' "$PACKAGE_JSON"; then
  pass "package.json：已登记 install-script:selftest 脚本"
else
  fail "package.json：缺少 install-script:selftest 脚本登记"
fi
VERIFY_LINE="$(grep -F '"verify":' "$PACKAGE_JSON" | head -n 1)"
case "$VERIFY_LINE" in
  *install-script:selftest*) pass "package.json：verify 含 install-script:selftest" ;;
  *) fail "package.json：verify 未包含 install-script:selftest" ;;
esac

# ── 收口摘要 ──────────────────────────────────────────────────────────────────
printf -- '---\n'
printf '%s\n' '[L2-AT DEGRADED: 无新增运行时注入面(无新增常驻HTTP服务/线程/锁（CI 夹具含一次性本地 python http.server）)；对抗面=恶意清单/路径/哈希/脚本静态]'
printf 'install-script-adversarial.spec: PASSED=%d FAILED=%d\n' "$PASS_COUNT" "$FAIL_COUNT"
if [ "$FAIL_COUNT" -ne 0 ]; then
  printf 'install-script-adversarial.spec: FAILED\n'
  exit 1
fi
printf 'install-script-adversarial.spec: PASS\n'
exit 0
