/**
 * 后台任务输出与元信息展示辅助函数（与 TUI `job_detail.rs` 同口径）。
 */

const ANSI_OSC_RE = /\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)/g;
const ANSI_CSI_RE = /\x1b\[[0-?]*[ -/]*[@-~]/g;
const ANSI_ESC_RE = /\x1b[@-Z\\-_]/g;
// 去除除换行之外的其余不可见 C0/DEL 控制字符（制表符会先展开为 4 空格）
const CONTROL_CHAR_RE = /[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]/g;

/**
 * 清洗单段终端文本：剥离 ANSI 转义序列、将 `\t` 展开为 4 空格、移除不可见控制符。
 */
function stripAnsiAndControls(segment: string): string {
  return segment
    .replace(ANSI_OSC_RE, "")
    .replace(ANSI_CSI_RE, "")
    .replace(ANSI_ESC_RE, "")
    .replace(/\t/g, "    ")
    .replace(CONTROL_CHAR_RE, "");
}

/**
 * 清洗后台任务原始输出：
 * 1. 统一 `\r\n` 为 `\n`；
 * 2. 同一行内含裸 `\r`（进度条/spinner 覆写）时保留最后一段非空覆写结果；
 * 3. 剥离 ANSI 控制序列、展开 `\t`、去除不可见控制字符。
 */
export function sanitizeJobOutput(raw: string): string {
  if (!raw) return "";
  const normalized = raw.replace(/\r\n/g, "\n");
  const lines = normalized.split("\n");
  const cleaned = lines.map((line) => {
    if (!line.includes("\r")) {
      return stripAnsiAndControls(line);
    }
    const parts = line.split("\r");
    let effective = "";
    for (let i = parts.length - 1; i >= 0; i -= 1) {
      if (parts[i].length > 0) {
        effective = parts[i];
        break;
      }
    }
    return stripAnsiAndControls(effective);
  });
  return cleaned.join("\n");
}

/**
 * 统计清洗后输出的有效行数（忽略末尾单个换行带来的空串）。
 */
export function countOutputLines(cleaned: string): number {
  if (!cleaned) return 0;
  const trimmedEnd = cleaned.endsWith("\n") ? cleaned.slice(0, -1) : cleaned;
  if (!trimmedEnd) return 0;
  return trimmedEnd.split("\n").length;
}

/**
 * 将后端 wire 状态统一为中文展示文案（与 TUI `status_zh` 一致）。
 */
export function formatJobStatusZh(status?: string | null): string {
  const s = (status ?? "").trim().toLowerCase();
  if (s === "running") return "运行中";
  if (s === "completed" || s === "complete" || s === "done" || s === "exited") {
    return "已完成";
  }
  if (s === "killed" || s === "canceled" || s === "cancelled" || s === "stopped") {
    return "已终止";
  }
  return "失败";
}

/**
 * 格式化运行中时长（秒口径）。
 */
export function formatJobElapsed(startedAtSec?: number | null, nowSec?: number): string {
  if (!startedAtSec || startedAtSec <= 0) return "";
  const now = nowSec ?? Math.floor(Date.now() / 1000);
  const secs = Math.max(0, now - startedAtSec);
  if (secs === 0) return "";
  if (secs < 60) return `${secs}s`;
  const mins = Math.floor(secs / 60);
  if (mins < 60) return `${mins}m${secs % 60}s`;
  return `${Math.floor(mins / 60)}h${mins % 60}m`;
}
