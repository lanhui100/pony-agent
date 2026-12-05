/**
 * P2-2（B1796122744899）：桌面端插件 UI 槽位安全校验工具。
 */

const FORBIDDEN_SANDBOX_TOKENS = new Set([
  "allow-same-origin",
  "allow-popups-to-escape-sandbox",
]);

function isForbiddenSandboxToken(token: string): boolean {
  return FORBIDDEN_SANDBOX_TOKENS.has(token) || token.startsWith("allow-top-navigation");
}

/**
 * Fail-closed URL 校验：仅放行 loopback HTTP（127.0.0.1 / localhost / [::1]）或标准 HTTPS，
 * 拒绝 javascript:/file:/data:/非回环 HTTP 与含凭据/控制字符的 URL。
 */
export function isSafePluginEntryUrl(raw: string): boolean {
  const trimmed = raw.trim();
  if (!trimmed || /[\u0000-\u001f\u007f]/.test(trimmed)) {
    return false;
  }
  try {
    const parsed = new URL(trimmed);
    if (parsed.username || parsed.password) {
      return false;
    }
    if (parsed.protocol === "https:") {
      return true;
    }
    if (parsed.protocol === "http:") {
      const host = parsed.hostname.toLowerCase();
      return host === "127.0.0.1" || host === "localhost" || host === "[::1]" || host === "::1";
    }
    return false;
  } catch {
    return false;
  }
}

/**
 * 强沙箱策略消毒：剔除 `allow-same-origin`、`allow-top-navigation*` 与 `allow-popups-to-escape-sandbox`，
 * 缺省回退 `"allow-scripts allow-forms"`。
 */
export function sanitizeSandboxPolicy(raw?: string | null): string {
  const tokens = (raw ?? "")
    .split(/\s+/)
    .map((t) => t.trim().toLowerCase())
    .filter((t) => t.length > 0 && !isForbiddenSandboxToken(t));
  return tokens.length > 0 ? Array.from(new Set(tokens)).join(" ") : "allow-scripts allow-forms";
}
