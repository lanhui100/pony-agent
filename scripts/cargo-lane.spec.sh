#!/usr/bin/env bash
# cargo-lane.spec.sh —— `scripts/cargo-lane.sh` 的负样本/正样本自检。
# 期望：全部断言通过 → exit 0；任一失败 → 非零。不实际构建（只用 --dry-run）。
set -uo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
LANE="$REPO_ROOT/scripts/cargo-lane.sh"
FAIL=0

# 期望并发值从**唯一真源**派生，不在用例里写死数字——否则「标定后调值」要连带改一堆断言，
# 而且写死的数字本身就成了第三份真源。
BUDGET_JOBS="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1],encoding="utf-8"))["max_jobs_per_lane"])' \
  "$REPO_ROOT/.dev-team/build-budget.json" 2>/dev/null || echo 4)"
# 环境覆盖用例必须取一个与默认值不同的值，否则断言恒真。
if [ "$BUDGET_JOBS" = "2" ]; then ALT_JOBS=3; else ALT_JOBS=2; fi

assert_contains() {
  local label="$1" haystack="$2" needle="$3"
  if printf '%s' "$haystack" | grep -qF -- "$needle"; then
    printf 'PASS %s\n' "$label"
  else
    printf 'FAIL %s（期望包含 %q，实际：%s）\n' "$label" "$needle" "$haystack"
    FAIL=1
  fi
}

assert_not_contains() {
  local label="$1" haystack="$2" needle="$3"
  if printf '%s' "$haystack" | grep -qF -- "$needle"; then
    printf 'FAIL %s（不应包含 %q，实际：%s）\n' "$label" "$needle" "$haystack"
    FAIL=1
  else
    printf 'PASS %s\n' "$label"
  fi
}

# ── user-systemd 可用性（与 cargo-lane.sh 的 probe_user_systemd 同口径）──────────
# 2026-12-04：旧用例直接判 `systemctl --user show-environment`，在 XDG_RUNTIME_DIR 未设的
# agent/CI shell 里恒失败 ⇒ P23/P25 长期 SKIP ⇒ cgroup 护栏的静默降级**没有任何断言覆盖**。
# 这里补齐 XDG_RUNTIME_DIR 后再判，与主脚本保持一致，避免两处口径漂移。
if [ -z "${XDG_RUNTIME_DIR:-}" ] && [ -d "/run/user/$(id -u)" ] && [ -O "/run/user/$(id -u)" ]; then
  export XDG_RUNTIME_DIR="/run/user/$(id -u)"
fi
USER_SYSTEMD_OK=0
if [ "$(uname -s 2>/dev/null)" = "Linux" ] \
   && command -v systemd-run >/dev/null 2>&1 \
   && command -v systemctl >/dev/null 2>&1 \
   && systemctl --user show-environment >/dev/null 2>&1; then
  USER_SYSTEMD_OK=1
fi

# P1：lane 默认预算 = 预算值（max_jobs_per_lane）+ 全局锁 + 低 nice + 透传 cargo 参数。
out=$(bash "$LANE" --dry-run test -p pony-agent-core --lib 2>&1)
assert_contains "P1 默认并发上限" "$out" "CARGO_BUILD_JOBS=$BUDGET_JOBS"
assert_contains "P1 全局构建锁" "$out" "flock /tmp/pony-agent-build.lock"
assert_contains "P1 lane nice 降权" "$out" "nice -n 5"
assert_contains "P1 透传 cargo 子命令" "$out" "cargo test -p pony-agent-core --lib"

# P2：--heavy 走重活 nice 档，且仍是同一把锁。
out=$(bash "$LANE" --heavy --dry-run build --release --bin pony 2>&1)
assert_contains "P2 重活 nice 档" "$out" "nice -n 10"
assert_contains "P2 重活仍加锁" "$out" "flock /tmp/pony-agent-build.lock"
assert_contains "P2 重活透传" "$out" "cargo build --release --bin pony"

# P3：环境覆盖生效（排障通道），且不破坏锁语义。
out=$(PONY_BUILD_JOBS="$ALT_JOBS" bash "$LANE" --dry-run test 2>&1)
assert_contains "P3 环境覆盖并发" "$out" "CARGO_BUILD_JOBS=$ALT_JOBS"
assert_not_contains "P3 覆盖后不残留默认值" "$out" "CARGO_BUILD_JOBS=$BUDGET_JOBS"

# P4：缺少预算配置时 fail-closed（拒绝无界构建）。
tmp_repo="$(mktemp -d)"
mkdir -p "$tmp_repo/scripts"
cp "$LANE" "$tmp_repo/scripts/cargo-lane.sh"
out=$(bash "$tmp_repo/scripts/cargo-lane.sh" --dry-run test 2>&1); code=$?
rm -rf "$tmp_repo"
if [ "$code" -eq 2 ] && printf '%s' "$out" | grep -qF "fail-closed"; then
  printf 'PASS P4 缺配置 fail-closed（exit 2）\n'
else
  printf 'FAIL P4 缺配置未 fail-closed（exit %s，输出：%s）\n' "$code" "$out"
  FAIL=1
fi

# P5：契约声明（build-budget.json）自身合法（CI runner 无本地 skill 时退回字段校验，不假红）。
BUDGET_LINT="$HOME/.agents/skills/dev-team/scripts/dev-build-budget-lint.py"
if [ -f "$BUDGET_LINT" ]; then
  if python3 "$BUDGET_LINT" "$REPO_ROOT/.dev-team/build-budget.json" >/dev/null 2>&1; then
    printf 'PASS P5 build-budget.json 形状合法\n'
  else
    printf 'FAIL P5 build-budget.json 未通过 dev-build-budget-lint.py\n'
    FAIL=1
  fi
elif python3 - "$REPO_ROOT/.dev-team/build-budget.json" <<'PY'
import json, sys
c = json.load(open(sys.argv[1], encoding="utf-8"))
assert isinstance(c["max_jobs_per_lane"], int) and c["max_jobs_per_lane"] >= 1
assert isinstance(c["serialize_lock_path"], str) and c["serialize_lock_path"].strip()
assert isinstance(c["heavy_nice"], int)
assert isinstance(c["load_ceiling_factor"], (int, float)) and c["load_ceiling_factor"] > 0
PY
then
  printf 'PASS P5 build-budget.json 必填字段校验通过（无本地 dev-team skill，使用内置校验）\n'
else
  printf 'FAIL P5 build-budget.json 必填字段校验失败\n'
  FAIL=1
fi

# P6：并发值单源——.cargo/config.toml 的 jobs 必须等于预算 max_jobs_per_lane（漂移即红）。
conf_jobs="$(awk -F'=' '/^jobs[[:space:]]*=/ {gsub(/[[:space:]]/,"",$2); print $2}' "$REPO_ROOT/.cargo/config.toml")"
budget_jobs="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1],encoding="utf-8"))["max_jobs_per_lane"])' "$REPO_ROOT/.dev-team/build-budget.json" 2>/dev/null)"
if [ -n "$conf_jobs" ] && [ "$conf_jobs" = "$budget_jobs" ]; then
  printf 'PASS P6 并发值单源一致（jobs=%s）\n' "$conf_jobs"
else
  printf 'FAIL P6 并发值漂移：.cargo/config.toml jobs=%s vs build-budget max_jobs_per_lane=%s\n' "${conf_jobs:-<缺>}" "${budget_jobs:-<缺>}"
  FAIL=1
fi

# P7：负载熔断在 dry-run 下必须给出判定（不再只是配置里声明）。
out=$(PONY_BUILD_LOAD_FACTOR=0 bash "$LANE" --dry-run test 2>&1)
assert_contains "P7 负载熔断可见" "$out" "load 熔断"
assert_contains "P7 熔断上限按 核数×系数 计算" "$out" "上限 0"
assert_contains "P7 dry-run 不等待但仍透传命令" "$out" "CARGO_BUILD_JOBS=$BUDGET_JOBS"

# P8：--allow-busy 明确跳过判定（排障通道）。
out=$(PONY_BUILD_LOAD_FACTOR=0 bash "$LANE" --allow-busy --dry-run test 2>&1)
assert_contains "P8 allow-busy 跳过熔断" "$out" "跳过"

# P9：超上限 + --no-wait 必须 fail-fast（exit 3，不得启动 cargo）。
PONY_BUILD_LOAD_FACTOR=0 bash "$LANE" --no-wait test --this-should-not-run >/dev/null 2>&1; code=$?
if [ "$code" -eq 3 ]; then
  printf 'PASS P9 超上限 --no-wait fail-fast（exit 3）\n'
else
  printf 'FAIL P9 超上限 --no-wait 未拦截（exit %s）\n' "$code"
  FAIL=1
fi

# P10：加速通道缺失即跳过——不得因为没装 sccache/mold 改变命令形状。
# 本用例显式关掉 sccache（PONY_BUILD_SCCACHE=0）、mold（PONY_BUILD_FAST_LINK=0）与默认测试线程限流来**模拟**基线命令形状：
# 本机装了 sccache 时不加这个开关，用例会因为「注入生效」而失败——那不是回归，是环境变了。
out=$(PONY_BUILD_SCCACHE=0 PONY_BUILD_FAST_LINK=0 PONY_TEST_THREADS=0 PONY_TEST_ISOLATE_DATA_DIR=0 bash "$LANE" --dry-run test 2>&1)
assert_contains "P10 无加速工具时命令形状不变" "$out" "env CARGO_BUILD_JOBS=$BUDGET_JOBS cargo test"

# P11：sccache 与增量编译硬互斥——强制开启时必须同时压 CARGO_INCREMENTAL=0，
# 否则 rustc 侧 sccache 直接 exit 101（实测），日常构建当场红。
# 同时要求绝对路径 injection（裸名在子进程 PATH 里可能解析不到，静默退化成没缓存）。
if [ -x "${HOME}/.local/bin/sccache" ] || command -v sccache >/dev/null 2>&1; then
  out=$(PONY_BUILD_SCCACHE=1 bash "$LANE" --dry-run test 2>&1)
  assert_contains "P11 sccache 注入绝对路径 wrapper" "$out" "RUSTC_WRAPPER=/"
  assert_contains "P11 sccache 强制关增量" "$out" "CARGO_INCREMENTAL=0"
  assert_contains "P11 加速通道可见" "$out" "加速通道：sccache"

  # P12：默认 auto + 非 release + 未显式关增量 ⇒ **不得**注入（日常增量构建优先），且要给出提示。
  out=$(bash "$LANE" --dry-run test 2>&1)
  assert_not_contains "P12 auto 模式不劫持日常增量构建" "$out" "RUSTC_WRAPPER="
  assert_contains "P12 auto 模式给出启用提示" "$out" "PONY_BUILD_SCCACHE=1"

  # P13：auto 模式在 --release（增量天然关闭）时必须自动注入。
  out=$(bash "$LANE" --dry-run build --release --bin pony 2>&1)
  assert_contains "P13 release 自动启用 sccache" "$out" "RUSTC_WRAPPER=/"
else
  printf 'SKIP P11-P13 未安装 sccache\n'
fi

# P14：无 flock 平台降级为 mkdir 锁（dry-run 必须如实展示，不假装有 flock）
out=$(PONY_BUILD_LOCK_IMPL=mkdir bash "$LANE" --dry-run test -p pony-agent-core 2>&1)
assert_contains "P14 mkdir 锁可见" "$out" "mkdir-lock /tmp/pony-agent-build.lock.d"
assert_not_contains "P14 不假装 flock" "$out" "flock /tmp/pony-agent-build.lock"

# P15：显式 flock 且有 flock 时仍是原来的锁（回归保护）
out=$(PONY_BUILD_LOCK_IMPL=flock bash "$LANE" --dry-run test 2>&1)
assert_contains "P15 显式 flock 生效" "$out" "flock /tmp/pony-agent-build.lock"

# P16：非法锁实现必须 fail-closed（不静默回落到 auto）
out=$(PONY_BUILD_LOCK_IMPL=bogus bash "$LANE" --dry-run test 2>&1); code=$?
if [ "$code" -eq 2 ] && printf '%s' "$out" | grep -qF "只接受 auto|flock|mkdir"; then
  printf 'PASS P16 非法锁实现 fail-closed（exit 2）\n'
else
  printf 'FAIL P16 非法锁实现未 fail-closed（exit %s，输出：%s）\n' "$code" "$out"
  FAIL=1
fi

# P17：test 主子命令注入 timeout 且置于 flock 内部（等锁耗时不计入测试预算），默认 600s
out=$(PONY_BUILD_LOCK_IMPL=flock PONY_BUILD_CGROUP=0 PONY_BUILD_IONICE=0 bash "$LANE" --dry-run test -p pony-agent-core --lib 2>&1)
assert_contains "P17 test 超时置于 flock 内部且默认 600s" "$out" "flock /tmp/pony-agent-build.lock timeout --signal=TERM --kill-after=15s 600s nice -n 5"

# P18：非 test 主子命令（即使含 `test` 过滤词参数）不得误注入超时
out=$(bash "$LANE" --dry-run build --bin pony -- test 2>&1)
assert_not_contains "P18 非 test 子命令不误注超时" "$out" "timeout"

# P19：PONY_TEST_TIMEOUT=0 允许关闭超时
out=$(PONY_TEST_TIMEOUT=0 bash "$LANE" --dry-run test 2>&1)
assert_not_contains "P19 PONY_TEST_TIMEOUT=0 允许关闭超时" "$out" "timeout"

# P20：PONY_TEST_TIMEOUT 支持显式覆盖
out=$(PONY_TEST_TIMEOUT=90s bash "$LANE" --dry-run test -p pony-agent-core 2>&1)
assert_contains "P20 支持自定义 PONY_TEST_TIMEOUT" "$out" "timeout --signal=TERM --kill-after=15s 90s"

# P21：test 子命令默认注入 RUST_TEST_THREADS=4；非 test 子命令不注入
out=$(bash "$LANE" --dry-run test -p pony-agent-core --lib 2>&1)
assert_contains "P21 test 默认注入 RUST_TEST_THREADS=4" "$out" "RUST_TEST_THREADS=4"
out=$(bash "$LANE" --dry-run build --bin pony -- test 2>&1)
assert_not_contains "P21 build 不注入 RUST_TEST_THREADS" "$out" "RUST_TEST_THREADS="

# P22：PONY_TEST_THREADS 覆盖与关闭生效
out=$(PONY_TEST_THREADS=2 bash "$LANE" --dry-run test 2>&1)
assert_contains "P22 PONY_TEST_THREADS=2 生效" "$out" "RUST_TEST_THREADS=2"
out=$(PONY_TEST_THREADS=0 bash "$LANE" --dry-run test 2>&1)
assert_not_contains "P22 PONY_TEST_THREADS=0 允许关闭" "$out" "RUST_TEST_THREADS="

# P23：Linux 且 user-systemd 可用时默认注入 cgroup v2 资源边界
if [ "$USER_SYSTEMD_OK" = "1" ]; then
  expected_mem_high="8G"
  expected_mem_max="10G"
  if [ -r /proc/meminfo ]; then
    mem_avail_kb=$(awk '/^MemAvailable:/ {print $2; exit}' /proc/meminfo 2>/dev/null || true)
    case "$mem_avail_kb" in
      ''|*[!0-9]*) ;;
      *)
        if [ "$mem_avail_kb" -lt 15728640 ]; then
          cap_max_gb=$(awk -v kb="$mem_avail_kb" 'BEGIN { g = int((kb * 0.65) / 1048576); if (g < 4) g = 4; if (g > 10) g = 10; print g }')
          cap_high_gb=$(awk -v kb="$mem_avail_kb" -v m="$cap_max_gb" 'BEGIN { g = int((kb * 0.50) / 1048576); if (g < 3) g = 3; if (g >= m) g = m - 1; print g }')
          expected_mem_max="${cap_max_gb}G"
          expected_mem_high="${cap_high_gb}G"
        fi
        ;;
    esac
  fi
  out=$(bash "$LANE" --dry-run test -p pony-agent-core --lib 2>&1)
  assert_contains "P23 默认启用 systemd-run scope" "$out" "systemd-run --user --scope --quiet --unit=pony-cargo-lane-"
  assert_contains "P23 默认 CPUQuota=600%" "$out" "CPUQuota=600%"
  assert_contains "P23 默认 MemoryHigh=${expected_mem_high}" "$out" "MemoryHigh=${expected_mem_high}"
  assert_contains "P23 默认 MemoryMax=${expected_mem_max}" "$out" "MemoryMax=${expected_mem_max}"
else
  printf 'SKIP P23 当前环境无 user-systemd\n'
fi

# P24：PONY_BUILD_CGROUP=0 可关闭；非法值 fail-closed
out=$(PONY_BUILD_CGROUP=0 bash "$LANE" --dry-run test 2>&1)
assert_not_contains "P24 PONY_BUILD_CGROUP=0 关闭 scope" "$out" "systemd-run"
out=$(PONY_BUILD_CGROUP=bogus bash "$LANE" --dry-run test 2>&1); code=$?
if [ "$code" -eq 2 ] && printf '%s' "$out" | grep -qF "只接受 auto|on|1|off|0"; then
  printf 'PASS P24 非法 cgroup 开关 fail-closed（exit 2）\n'
else
  printf 'FAIL P24 非法 cgroup 开关未 fail-closed（exit %s，输出：%s）\n' "$code" "$out"
  FAIL=1
fi

# P25：自定义 CPUQuota / MemoryMax 覆盖生效
if [ "$USER_SYSTEMD_OK" = "1" ]; then
  out=$(PONY_BUILD_CPU_QUOTA=400% PONY_BUILD_MEM_MAX=12G bash "$LANE" --dry-run test 2>&1)
  assert_contains "P25 CPUQuota 覆盖生效" "$out" "CPUQuota=400%"
  assert_contains "P25 MemoryMax 覆盖生效" "$out" "MemoryMax=12G"
else
  printf 'SKIP P25 当前环境无 user-systemd\n'
fi

# P26：ionice 可用时默认注入 ionice -c 3，PONY_BUILD_IONICE=0 可关闭
if command -v ionice >/dev/null 2>&1 && ionice -c 3 true >/dev/null 2>&1; then
  out=$(bash "$LANE" --dry-run test 2>&1)
  assert_contains "P26 默认注入 ionice -c 3" "$out" "ionice -c 3"
  out=$(PONY_BUILD_IONICE=0 bash "$LANE" --dry-run test 2>&1)
  assert_not_contains "P26 PONY_BUILD_IONICE=0 允许关闭" "$out" "ionice -c 3"
else
  printf 'SKIP P26 当前环境无 ionice\n'
fi

# P27：端到端真跑轻量命令（cgroup + ionice + flock + nice + cargo --version）
out=$(bash "$LANE" --version 2>&1); code=$?
if [ "$code" -eq 0 ] && printf '%s' "$out" | grep -qF "cargo "; then
  printf 'PASS P27 端到端真跑 --version 通过\n'
else
  printf 'FAIL P27 端到端真跑 --version 失败（exit %s，输出：%s）\n' "$code" "$out"
  FAIL=1
fi

# P28：mold -run 通道（存在 mold 时可用，PONY_BUILD_FAST_LINK=0 可关闭）
if [ -x "${HOME}/.local/bin/mold" ] || command -v mold >/dev/null 2>&1; then
  out=$(PONY_BUILD_FAST_LINK=1 bash "$LANE" --dry-run test -p pony-agent-core --lib 2>&1)
  assert_contains "P28 PONY_BUILD_FAST_LINK=1 注入 mold -run" "$out" "mold -run cargo"
  out=$(PONY_BUILD_FAST_LINK=0 bash "$LANE" --dry-run test -p pony-agent-core --lib 2>&1)
  assert_not_contains "P28 PONY_BUILD_FAST_LINK=0 关闭 mold -run" "$out" "mold -run"
else
  printf 'SKIP P28 未安装 mold\n'
fi

# P29：nextest 子命令识别为 test 并注入超时与线程限流护栏
out=$(bash "$LANE" --dry-run nextest run --profile quick -p pony-agent-core --lib 2>&1)
assert_contains "P29 nextest 注入 timeout 护栏" "$out" "timeout --signal=TERM --kill-after=15s 600s"
assert_contains "P29 nextest 注入 RUST_TEST_THREADS=4" "$out" "RUST_TEST_THREADS=4"

# P30：test/nextest 默认注入隔离 PONY_AGENT_DATA_DIR；非 test 不注入；外部覆盖不改写；=0 允许关闭；非法值 fail-closed
out=$(env -u PONY_AGENT_DATA_DIR bash "$LANE" --dry-run test -p pony-agent-core --lib 2>&1)
assert_contains "P30 test 默认注入隔离 PONY_AGENT_DATA_DIR" "$out" "PONY_AGENT_DATA_DIR="
out=$(env -u PONY_AGENT_DATA_DIR bash "$LANE" --dry-run build --bin pony -- test 2>&1)
assert_not_contains "P30 build 不误注 PONY_AGENT_DATA_DIR" "$out" "PONY_AGENT_DATA_DIR="
out=$(PONY_AGENT_DATA_DIR=/tmp/custom-pony-data bash "$LANE" --dry-run test 2>&1)
assert_contains "P30 尊重外部 PONY_AGENT_DATA_DIR（护栏标识 external）" "$out" "data-dir(external)"
assert_not_contains "P30 外部已设时不覆盖为自动临时目录" "$out" "pony-test-data-dry-run"
out=$(env -u PONY_AGENT_DATA_DIR PONY_TEST_ISOLATE_DATA_DIR=0 bash "$LANE" --dry-run test 2>&1)
assert_not_contains "P30 PONY_TEST_ISOLATE_DATA_DIR=0 允许关闭" "$out" "PONY_AGENT_DATA_DIR="
out=$(PONY_TEST_ISOLATE_DATA_DIR=bogus bash "$LANE" --dry-run test 2>&1); code=$?
if [ "$code" -eq 2 ] && printf '%s' "$out" | grep -qF "只接受 auto|on|1|off|0"; then
  printf 'PASS P30 非法 PONY_TEST_ISOLATE_DATA_DIR fail-closed（exit 2）\n'
else
  printf 'FAIL P30 非法 PONY_TEST_ISOLATE_DATA_DIR 未 fail-closed（exit %s，输出：%s）\n' "$code" "$out"
  FAIL=1
fi

# P31（2026-12-04 静默降级回归）：XDG_RUNTIME_DIR 未设时必须**自己补齐**再探测，
# 不得因此降级。旧实现直接判 `systemctl --user show-environment`，在 agent/CI/非登录
# shell 里恒失败 ⇒ 构建全程无任何内存/CPU 上限，且只留一行易被忽略的
# `cgroup(降级: 无 user-systemd)`。本机实测该形态下 lane 仍应输出 cgroup 护栏。
if [ "$USER_SYSTEMD_OK" = "1" ]; then
  out=$(env -u XDG_RUNTIME_DIR bash "$LANE" --dry-run test -p pony-agent-core --lib 2>&1)
  assert_contains "P31 XDG_RUNTIME_DIR 缺失时仍启用 cgroup（不静默降级）" "$out" "systemd-run --user --scope"
  assert_not_contains "P31 XDG_RUNTIME_DIR 缺失时不得降级" "$out" "cgroup(降级: 无 user-systemd)"
else
  printf 'SKIP P31 当前环境无 user-systemd\n'
fi

# P32（B1795741234131 / B1795772887933）：CARGO_HOME/bin 必须排在 /usr/local/bin 与 /usr/bin 之前、
# 归一尾斜杠、空 PATH 安全、不抢前置 shim，且端到端覆盖冲突 RUSTC/RUSTDOC 防止 E0514
# 某些容器将 /tmp 挂载为 noexec，优先在可执行目录建假 shim（仍用 mktemp -d 并收口清理）
P32_TMP_BASE="${TMPDIR:-/tmp}"
if [ -n "${HOME:-}" ]; then
  mkdir -p "$HOME/.tmp" 2>/dev/null && P32_TMP_BASE="$HOME/.tmp"
fi
FAKE_CARGO_HOME="$(mktemp -d "$P32_TMP_BASE/cargo-lane-p32.XXXXXX")"
mkdir -p "$FAKE_CARGO_HOME/bin"
cat > "$FAKE_CARGO_HOME/bin/cargo" <<'SHIM'
#!/usr/bin/env bash
printf 'SHIM_PATH=%s\nSHIM_RUSTC=%s\nSHIM_RUSTDOC=%s\n' "$PATH" "${RUSTC:-}" "${RUSTDOC:-}"
SHIM
cat > "$FAKE_CARGO_HOME/bin/rustc" <<'SHIM'
#!/usr/bin/env bash
echo "fake-rustc"
SHIM
cat > "$FAKE_CARGO_HOME/bin/rustdoc" <<'SHIM'
#!/usr/bin/env bash
echo "fake-rustdoc"
SHIM
chmod +x "$FAKE_CARGO_HOME/bin/cargo" "$FAKE_CARGO_HOME/bin/rustc" "$FAKE_CARGO_HOME/bin/rustdoc"

p32_a=$(bash -c '
  set -uo pipefail
  eval "$(sed -n "/^prioritize_cargo_bin_path()/,/^}/p" "$1")"
  prioritize_cargo_bin_path "$2" "/usr/local/bin/:/usr/bin:/bin"
' _ "$LANE" "$FAKE_CARGO_HOME/bin")
if [ "$p32_a" = "$FAKE_CARGO_HOME/bin:/usr/local/bin/:/usr/bin:/bin" ]; then
  printf 'PASS P32a 缺失 cargo/bin 且含尾斜杠 /usr/local/bin/ 时精确前置（无斜杠破坏）\n'
else
  printf 'FAIL P32a 期望 %s，实际 %s\n' "$FAKE_CARGO_HOME/bin:/usr/local/bin/:/usr/bin:/bin" "$p32_a"
  FAIL=1
fi

p32_b=$(bash -c '
  set -uo pipefail
  eval "$(sed -n "/^prioritize_cargo_bin_path()/,/^}/p" "$1")"
  prioritize_cargo_bin_path "$2" "/custom/shim:/usr/bin:/usr/local/bin:$2/:$2:/bin"
' _ "$LANE" "$FAKE_CARGO_HOME/bin")
if [ "$p32_b" = "/custom/shim:$FAKE_CARGO_HOME/bin:/usr/bin:/usr/local/bin:/bin" ]; then
  printf 'PASS P32b cargo/bin 位于系统目录后且重复/带尾斜杠时去重提前并保留前置 shim\n'
else
  printf 'FAIL P32b 期望 %s，实际 %s\n' "/custom/shim:$FAKE_CARGO_HOME/bin:/usr/bin:/usr/local/bin:/bin" "$p32_b"
  FAIL=1
fi

p32_c=$(bash -c '
  set -uo pipefail
  eval "$(sed -n "/^prioritize_cargo_bin_path()/,/^}/p" "$1")"
  prioritize_cargo_bin_path "$2" ""
' _ "$LANE" "$FAKE_CARGO_HOME/bin")
if [ "$p32_c" = "$FAKE_CARGO_HOME/bin" ]; then
  printf 'PASS P32c set -u 下空 PATH 安全返回 cargo/bin\n'
else
  printf 'FAIL P32c 期望 %s，实际 %s\n' "$FAKE_CARGO_HOME/bin" "$p32_c"
  FAIL=1
fi

# P32d：端到端真跑 cargo-lane.sh，验证 CARGO_HOME 与冲突 RUSTC/RUSTDOC 纠偏
out=$(CARGO_HOME="$FAKE_CARGO_HOME" RUSTC="/usr/local/bin/rustc" RUSTDOC="/usr/local/bin/rustdoc"   PONY_BUILD_SCCACHE=0 PONY_BUILD_FAST_LINK=0 PONY_BUILD_CGROUP=0 PONY_BUILD_IONICE=0   PATH="/usr/local/bin:/usr/bin:/bin" bash "$LANE" --allow-busy --version 2>&1)
assert_contains "P32d 端到端打印 RUSTC 工具链对齐日志" "$out" "工具链对齐：覆盖外部 RUSTC=/usr/local/bin/rustc"
assert_contains "P32d 端到端子进程收到钉住的 RUSTC" "$out" "SHIM_RUSTC=$FAKE_CARGO_HOME/bin/rustc"
assert_contains "P32d 端到端子进程收到钉住的 RUSTDOC" "$out" "SHIM_RUSTDOC=$FAKE_CARGO_HOME/bin/rustdoc"
assert_contains "P32d 端到端 PATH 中 CARGO_HOME/bin 位于 /usr/local/bin 之前" "$out" "SHIM_PATH=$FAKE_CARGO_HOME/bin:/usr/local/bin:"
rm -rf "$FAKE_CARGO_HOME"

# P33（B1795741244965）：自动注入 PONY_AGENT_DATA_DIR 时显式打印提示；关闭/非test/外部目录/父环境污染均不误打
out=$(env -u PONY_AGENT_DATA_DIR bash "$LANE" --dry-run test -p pony-agent-core --lib 2>&1)
assert_contains "P33 自动隔离数据目录时显式提示 PONY_TEST_ISOLATE_DATA_DIR=0" "$out" "验证默认路径隔离请设 PONY_TEST_ISOLATE_DATA_DIR=0"
out=$(env -u PONY_AGENT_DATA_DIR PONY_TEST_ISOLATE_DATA_DIR=0 DATA_DIR_ISOLATED_HINT=1 bash "$LANE" --dry-run test -p pony-agent-core --lib 2>&1)
assert_not_contains "P33 关闭隔离且父环境污染 DATA_DIR_ISOLATED_HINT=1 时不打印提示" "$out" "验证默认路径隔离请设 PONY_TEST_ISOLATE_DATA_DIR=0"
out=$(env -u PONY_AGENT_DATA_DIR DATA_DIR_ISOLATED_HINT=1 bash "$LANE" --dry-run build --bin pony 2>&1)
assert_not_contains "P33 非 test 子命令且父环境污染时不打印提示" "$out" "验证默认路径隔离请设 PONY_TEST_ISOLATE_DATA_DIR=0"
out=$(PONY_AGENT_DATA_DIR=/tmp/custom-pony-data DATA_DIR_ISOLATED_HINT=1 bash "$LANE" --dry-run test -p pony-agent-core --lib 2>&1)
assert_not_contains "P33 外部已设 PONY_AGENT_DATA_DIR 时不打印注入提示" "$out" "验证默认路径隔离请设 PONY_TEST_ISOLATE_DATA_DIR=0"

# P34（PR #217 收口）：test 默认剥离继承的 git 身份环境变量；PONY_TEST_KEEP_GIT_IDENTITY=1 或非 test 子命令不剥离也不误打提示
out=$(GIT_AUTHOR_NAME=teammate:alice GIT_AUTHOR_EMAIL=alice@test.local PONY_TEST_KEEP_GIT_IDENTITY=0 bash "$LANE" --dry-run test -p pony-agent-core --lib 2>&1)
assert_contains "P34 test 默认清除 git 身份时记录护栏标记" "$out" "git-identity(scrubbed)"
assert_contains "P34 test 默认通过 env -u 取消 GIT_AUTHOR_NAME" "$out" "-u GIT_AUTHOR_NAME"
assert_contains "P34 test 默认通过 env -u 取消 GIT_AUTHOR_EMAIL" "$out" "-u GIT_AUTHOR_EMAIL"
assert_contains "P34 test 默认清除 git 身份时打印恢复提示" "$out" "PONY_TEST_KEEP_GIT_IDENTITY=1"

out=$(GIT_AUTHOR_NAME="" PONY_TEST_KEEP_GIT_IDENTITY=0 bash "$LANE" --dry-run test -p pony-agent-core --lib 2>&1)
assert_contains "P34 test 默认清除空串 GIT_AUTHOR_NAME" "$out" "-u GIT_AUTHOR_NAME"

out=$(GIT_AUTHOR_NAME=teammate:alice GIT_AUTHOR_EMAIL=alice@test.local PONY_TEST_KEEP_GIT_IDENTITY=1 GIT_IDENTITY_HINT=1 bash "$LANE" --dry-run test -p pony-agent-core --lib 2>&1)
assert_not_contains "P34 关闭剥离时不记录 git-identity(scrubbed)" "$out" "git-identity(scrubbed)"
assert_not_contains "P34 关闭剥离时不传 -u GIT_AUTHOR_NAME" "$out" "-u GIT_AUTHOR_NAME"
assert_not_contains "P34 关闭剥离且父环境污染 GIT_IDENTITY_HINT=1 时不误打提示" "$out" "PONY_TEST_KEEP_GIT_IDENTITY=1"

out=$(GIT_AUTHOR_NAME=teammate:alice GIT_IDENTITY_HINT=1 bash "$LANE" --dry-run check -p pony-agent-core 2>&1)
assert_not_contains "P34 非 test 子命令时不记录 git-identity(scrubbed)" "$out" "git-identity(scrubbed)"
assert_not_contains "P34 非 test 子命令时不传 -u GIT_AUTHOR_NAME" "$out" "-u GIT_AUTHOR_NAME"
assert_not_contains "P34 非 test 子命令且父环境污染 GIT_IDENTITY_HINT=1 时不误打提示" "$out" "PONY_TEST_KEEP_GIT_IDENTITY=1"

# P35（Phase 3 非阻塞双锁与高负载立即跳过）：--non-blocking / PONY_BUILD_LANE_NONBLOCKING=1
if command -v flock >/dev/null 2>&1; then
  out=$(PONY_BUILD_LOCK_IMPL=flock bash "$LANE" --non-blocking --dry-run check -p pony-agent-core --lib 2>&1)
  assert_contains "P35a flock --non-blocking dry-run 注入 flock -n -E 75" "$out" "flock -n -E 75 /tmp/pony-agent-build.lock"
  out=$(PONY_BUILD_LOCK_IMPL=flock PONY_BUILD_LANE_NONBLOCKING=1 bash "$LANE" --dry-run check -p pony-agent-core --lib 2>&1)
  assert_contains "P35b flock PONY_BUILD_LANE_NONBLOCKING=1 等价 --non-blocking" "$out" "flock -n -E 75 /tmp/pony-agent-build.lock"
else
  printf 'SKIP P35a/b flock 分支（当前环境无 flock）\n'
fi

out=$(PONY_BUILD_LOCK_IMPL=mkdir bash "$LANE" --non-blocking --dry-run check -p pony-agent-core --lib 2>&1)
assert_contains "P35a mkdir --non-blocking dry-run 展示 mkdir-lock --non-blocking" "$out" "mkdir-lock --non-blocking /tmp/pony-agent-build.lock.d"

out=$(PONY_BUILD_LOCK_IMPL=mkdir PONY_BUILD_LANE_NONBLOCKING=1 bash "$LANE" --dry-run check -p pony-agent-core --lib 2>&1)
assert_contains "P35b mkdir PONY_BUILD_LANE_NONBLOCKING=1 等价 --non-blocking" "$out" "mkdir-lock --non-blocking /tmp/pony-agent-build.lock.d"

out=$(PONY_BUILD_LANE_NONBLOCKING=bogus bash "$LANE" --dry-run check 2>&1); code=$?
if [ "$code" -eq 2 ] && printf '%s' "$out" | grep -qF "PONY_BUILD_LANE_NONBLOCKING"; then
  printf 'PASS P35b 非法 PONY_BUILD_LANE_NONBLOCKING fail-closed（exit 2）\n'
else
  printf 'FAIL P35b 非法 PONY_BUILD_LANE_NONBLOCKING 未 fail-closed（exit %s，输出：%s）\n' "$code" "$out"
  FAIL=1
fi

# P35c：高负载 + --non-blocking 立即 exit 75，不等待 300s 也不启动 cargo
PONY_BUILD_LOAD_FACTOR=-1 bash "$LANE" --non-blocking check --this-should-not-run >/dev/null 2>&1; code=$?
if [ "$code" -eq 75 ]; then
  printf 'PASS P35c 高负载 --non-blocking 立即 exit 75\n'
else
  printf 'FAIL P35c 高负载 --non-blocking 期望 exit 75，实际 %s\n' "$code"
  FAIL=1
fi

# P35d：flock 真实锁竞争下 --non-blocking 立即 exit 75（通过 ready 文件同步避免固定 sleep 竞态）
P35_TMP="$(mktemp -d "${TMPDIR:-/tmp}/cargo-lane-p35.XXXXXX")"
P35_LOCK="$P35_TMP/test.lock"
P35_READY="$P35_TMP/ready"
if command -v flock >/dev/null 2>&1; then
  (
    exec 9>"$P35_LOCK"
    flock -x 9
    : > "$P35_READY"
    exec sleep 5
  ) &
  holder_pid=$!
  for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
    [ -f "$P35_READY" ] && break
    sleep 0.05
  done
  PONY_BUILD_LOCK="$P35_LOCK" PONY_BUILD_LOCK_IMPL=flock PONY_BUILD_CGROUP=0 PONY_BUILD_IONICE=0 \
    bash "$LANE" --allow-busy --non-blocking --version >/dev/null 2>&1; code=$?
  kill "$holder_pid" 2>/dev/null || true
  wait "$holder_pid" 2>/dev/null || true
  if [ "$code" -eq 75 ]; then
    printf 'PASS P35d flock 锁被占时 --non-blocking 立即 exit 75\n'
  else
    printf 'FAIL P35d flock 锁被占时期望 exit 75，实际 %s\n' "$code"
    FAIL=1
  fi
else
  printf 'SKIP P35d 当前环境无 flock\n'
fi

# P35e：mkdir 锁被存活 PID 占用时 --non-blocking 立即 exit 75，且不破坏持有者锁目录
P35_MKLOCK="$P35_TMP/mk.lock"
mkdir -p "$P35_MKLOCK.d"
printf '%s\n' "$$" > "$P35_MKLOCK.d/pid"
PONY_BUILD_LOCK="$P35_MKLOCK" PONY_BUILD_LOCK_IMPL=mkdir PONY_BUILD_CGROUP=0 PONY_BUILD_IONICE=0 \
  bash "$LANE" --allow-busy --non-blocking --version >/dev/null 2>&1; code=$?
if [ "$code" -eq 75 ] && [ -d "$P35_MKLOCK.d" ] && [ "$(cat "$P35_MKLOCK.d/pid" 2>/dev/null)" = "$$" ]; then
  printf 'PASS P35e mkdir 锁被存活 PID 占用时 --non-blocking 立即 exit 75 且不破坏持有者锁\n'
else
  printf 'FAIL P35e mkdir 锁竞争失败（exit %s，dir_exists=%s）\n' "$code" "$( [ -d "$P35_MKLOCK.d" ] && echo yes || echo no )"
  FAIL=1
fi

# P35f：mkdir 锁为确定性已退出 PID 陈旧锁时 --non-blocking 原子回收并成功执行
(true) &
dead_pid=$!
wait "$dead_pid"
printf '%s\n' "$dead_pid" > "$P35_MKLOCK.d/pid"
out=$(PONY_BUILD_LOCK="$P35_MKLOCK" PONY_BUILD_LOCK_IMPL=mkdir PONY_BUILD_CGROUP=0 PONY_BUILD_IONICE=0 \
  bash "$LANE" --allow-busy --non-blocking --version 2>&1); code=$?
if [ "$code" -eq 0 ] && printf '%s' "$out" | grep -qF "cargo " && [ ! -d "$P35_MKLOCK.d" ]; then
  printf 'PASS P35f mkdir 陈旧死亡 PID 锁在 --non-blocking 下原子回收并成功执行\n'
else
  printf 'FAIL P35f mkdir 陈旧锁回收失败（exit %s，输出：%s）\n' "$code" "$out"
  FAIL=1
fi
rm -rf "$P35_TMP"

if [ "$FAIL" -ne 0 ]; then
  echo "cargo-lane.spec: FAILED"
  exit 1
fi
echo "cargo-lane.spec: PASS"
