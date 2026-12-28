import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, "..");
const versionFile = path.join(repoRoot, ".version.json");
const coreCargoFiles = [
  "crates/pony-agent-core/Cargo.toml",
  "crates/pony-tui/Cargo.toml",
  "crates/pony-cli/Cargo.toml",
  "crates/pony-protocol/Cargo.toml",
  "crates/pony-observability/Cargo.toml",
  "crates/pony-provider/Cargo.toml",
  "crates/pony-storage/Cargo.toml",
  "crates/pony-tools/Cargo.toml",
  "crates/pony-acp/Cargo.toml",
  "crates/pony-workflow/Cargo.toml",
  "crates/pony-http/Cargo.toml",
  "crates/pony-test-support/Cargo.toml",
];

/**
 * 独立版本线登记表：这些 crate 已登记在 coreCargoFiles 中（受清单脱管校验保护），
 * 但**不跟随 core 的发布版本线**，因此不与 .version.json 的 core 三元组比对，
 * 而是与这里声明的硬锚点版本比对。
 *
 * 声明值是硬锚点，不是「跳过检查」：把文件版本改成任何其它值仍会让门禁 exit 非 0。
 *
 * 每条必须给出结构性理由（为什么它不该跟 core 发布线）：
 * - crates/pony-test-support/Cargo.toml
 *     结构性理由：Cargo.toml 第 5 行 `publish = false`，且它只作为各 crate 的
 *     dev-dependency 进入测试构建图（见该文件 9-14 行注释），从不发布到 crates.io，
 *     因此不参与 core 的发布版本线，0.1.0 是它的自有版本线锚点。
 */
const independentVersionLines = new Map([
  ["crates/pony-test-support/Cargo.toml", "0.1.0"],
]);

/**
 * 以 crates/ 目录为准动态发现 core crate，避免硬编码清单过期导致「新增 crate 静默脱管」。
 */
function discoverCoreCargoFiles() {
  const cratesDir = path.join(repoRoot, "crates");
  if (!fs.existsSync(cratesDir)) {
    return [];
  }
  return fs
    .readdirSync(cratesDir, { withFileTypes: true })
    .filter((d) => d.isDirectory() && fs.existsSync(path.join(cratesDir, d.name, "Cargo.toml")))
    .map((d) => `crates/${d.name}/Cargo.toml`)
    .sort();
}
const tauriCargo = path.join(repoRoot, "src-tauri/Cargo.toml");
const packageJson = path.join(repoRoot, "package.json");
const tauriConf = path.join(repoRoot, "src-tauri/tauri.conf.json");

function extractCargoVersion(filePath) {
  if (!fs.existsSync(filePath)) {
    throw new Error(`File not found: ${filePath}`);
  }
  const content = fs.readFileSync(filePath, "utf8");
  const match = content.match(/^version\s*=\s*"(\d+\.\d+\.\d+)"/m);
  if (match) {
    return match[1];
  }
  throw new Error(`Could not extract version from ${filePath}`);
}

let hasError = false;

if (!fs.existsSync(versionFile)) {
  console.error("[check-version-sync] ERROR: .version.json not found.");
  process.exit(1);
}

const state = JSON.parse(fs.readFileSync(versionFile, "utf8"));
const stateCoreVer = `${state.core.major}.${state.core.minor}.${state.core.patch}`;
const stateTauriVer = `${state.tauri.major}.${state.tauri.minor}.${state.tauri.patch}`;

const discoveredCargoFiles = discoverCoreCargoFiles();

// 清单脱管检测：磁盘发现的 crate 集合必须与已知清单完全一致（双向）。
const knownSet = new Set(coreCargoFiles);
const discoveredSet = new Set(discoveredCargoFiles);
const unregistered = discoveredCargoFiles.filter((p) => !knownSet.has(p));
const stale = coreCargoFiles.filter((p) => !discoveredSet.has(p));
if (unregistered.length > 0 || stale.length > 0) {
  console.error(
    "[check-version-sync] ERROR: core crate registry out of sync with crates/ on disk.",
  );
  for (const p of unregistered) {
    console.error(`  - not registered in coreCargoFiles: ${p}`);
  }
  for (const p of stale) {
    console.error(`  - listed in coreCargoFiles but missing on disk: ${p}`);
  }
  hasError = true;
}

// 独立版本线登记表自身脱管防护：登记表里的 crate 必须在 coreCargoFiles 中已登记。
for (const rel of independentVersionLines.keys()) {
  if (!knownSet.has(rel)) {
    console.error(
      `[check-version-sync] ERROR: independentVersionLines entry not registered in coreCargoFiles: ${rel}`,
    );
    hasError = true;
  }
}

const coreLineFiles = [];
const independentLineFiles = [];
for (const rel of discoveredCargoFiles) {
  const fullPath = path.join(repoRoot, rel);
  const cargoVer = extractCargoVersion(fullPath);
  if (independentVersionLines.has(rel)) {
    const declared = independentVersionLines.get(rel);
    independentLineFiles.push(rel);
    if (cargoVer !== declared) {
      console.error(
        `[check-version-sync] Independent version line mismatch: ${rel} (${cargoVer}) != declared (${declared})`,
      );
      hasError = true;
    }
    continue;
  }
  coreLineFiles.push(rel);
  if (cargoVer !== stateCoreVer) {
    console.error(`[check-version-sync] Core mismatch: ${rel} (${cargoVer}) != .version.json (${stateCoreVer})`);
    hasError = true;
  }
}
if (!hasError) {
  console.log(
    `[check-version-sync] Core version ok (${coreLineFiles.length} core release-line crates in sync): ${stateCoreVer}`,
  );
  console.log(
    `[check-version-sync] Independent version lines ok (${independentLineFiles.length} crates pinned): ${independentLineFiles
      .map((rel) => `${rel}=${independentVersionLines.get(rel)}`)
      .join(", ")}`,
  );
}

const tauriCargoVer = extractCargoVersion(tauriCargo);
const pkg = JSON.parse(fs.readFileSync(packageJson, "utf8"));
const conf = JSON.parse(fs.readFileSync(tauriConf, "utf8"));

const tauriVersions = {
  ".version.json": stateTauriVer,
  "src-tauri/Cargo.toml": tauriCargoVer,
  "package.json": pkg.version,
  "src-tauri/tauri.conf.json": conf.version,
};

const uniqueTauri = new Set(Object.values(tauriVersions));
if (uniqueTauri.size !== 1) {
  console.error("[check-version-sync] Tauri version mismatch across files:");
  for (const [k, v] of Object.entries(tauriVersions)) {
    console.error(`  - ${k}: ${v}`);
  }
  hasError = true;
} else {
  console.log(`[check-version-sync] Tauri version ok (4 places in sync): ${stateTauriVer}`);
}

if (hasError) {
  console.error("[check-version-sync] FAILED: Repository version files are out of sync.");
  process.exit(1);
}

console.log("[check-version-sync] PASSED: All version files are synchronized.");
