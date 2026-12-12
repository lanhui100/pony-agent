/**
 * 后台任务输出与元信息展示辅助函数（与 TUI `job_output_sanitizer.rs` 同口径）。
 */

// OSC / DCS / SOS / PM / APC: ESC (] | P | X | ^ | _) ... (BEL | ST | EOF)
const ANSI_STRING_SEQ_RE = /\x1b[\]PX^_][\s\S]*?(?:\x1b\\|\x07|$)/g;
// CSI: ESC [ ... final_byte
const ANSI_CSI_RE = /\x1b\[[0-?]*[ -/]*[@-~]/g;
// nF ESC 序列（如 ESC ( B）
const ANSI_NF_ESC_RE = /\x1b[\x20-\x2f]+[\x30-\x7e]/g;
// 其余 2 字节 ESC 序列
const ANSI_ESC_RE = /\x1b[@-Z\\-_]/g;
// 8-bit C1 CSI (U+009B) 与 C1 字符串序列 (U+0090/0098/009D/009E/009F ... ST/BEL)
const C1_CSI_RE = /\u009b[0-?]*[ -/]*[@-~]/g;
const C1_STRING_SEQ_RE = /[\u0090\u0098\u009d\u009e\u009f][\s\S]*?(?:\u009c|\x07|$)/g;
// 去除除换行之外的其余不可见 C0/DEL/C1 控制字符，以及 Unicode Bidi 方向覆盖/隔离字符
const CONTROL_AND_BIDI_RE =
  /[\x00-\x08\x0b\x0c\x0e-\x1f\x7f-\x9f\u061c\u200e\u200f\u202a-\u202e\u2066-\u2069]/g;

/**
 * 清洗单段终端文本：剥离 ANSI/DCS/nF/8-bit C1/Bidi 序列、将 `\t` 展开为 4 空格、移除不可见控制符。
 */
function stripAnsiAndControls(segment: string): string {
  return segment
    .replace(ANSI_STRING_SEQ_RE, "")
    .replace(ANSI_CSI_RE, "")
    .replace(ANSI_NF_ESC_RE, "")
    .replace(ANSI_ESC_RE, "")
    .replace(C1_STRING_SEQ_RE, "")
    .replace(C1_CSI_RE, "")
    .replace(/\t/g, "    ")
    .replace(CONTROL_AND_BIDI_RE, "");
}

/**
 * 清洗后台任务原始输出：
 * 1. 统一 `\r\n` 为 `\n`；
 * 2. 同一行内含裸 `\r`（进度条/spinner 覆写）时，先逐段清洗再取最后一段非空结果（避免 `\r\x1b[K` 清空前置文本）；
 * 3. 剥离 ANSI/C1/Bidi 控制序列、展开 `\t`、去除不可见控制字符。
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
    for (let i = parts.length - 1; i >= 0; i -= 1) {
      const candidate = stripAnsiAndControls(parts[i]);
      if (candidate.length > 0) {
        return candidate;
      }
    }
    return "";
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

// ---------------------------------------------------------------------------
// 白名单安全 SGR 色彩解析（零 v-html，仅输出静态 Tailwind 类名）
// ---------------------------------------------------------------------------

export interface AnsiSegment {
  text: string;
  classes: string;
}

interface SgrState {
  fg: string;
  bg: string;
  bold: boolean;
  dim: boolean;
  italic: boolean;
  underline: boolean;
}

const FG_CLASS_MAP: Record<number, string> = {
  30: "text-zinc-500",
  31: "text-rose-400",
  32: "text-emerald-400",
  33: "text-amber-300",
  34: "text-sky-400",
  35: "text-fuchsia-400",
  36: "text-cyan-300",
  37: "text-zinc-200",
  90: "text-zinc-400",
  91: "text-rose-300",
  92: "text-emerald-300",
  93: "text-amber-200",
  94: "text-sky-300",
  95: "text-fuchsia-300",
  96: "text-cyan-200",
  97: "text-white",
};

const BG_CLASS_MAP: Record<number, string> = {
  40: "bg-zinc-800",
  41: "bg-rose-900/60",
  42: "bg-emerald-900/60",
  43: "bg-amber-900/60",
  44: "bg-sky-900/60",
  45: "bg-fuchsia-900/60",
  46: "bg-cyan-900/60",
  47: "bg-zinc-700/80",
  100: "bg-zinc-700/70",
  101: "bg-rose-800/60",
  102: "bg-emerald-800/60",
  103: "bg-amber-800/60",
  104: "bg-sky-800/60",
  105: "bg-fuchsia-800/60",
  106: "bg-cyan-800/60",
  107: "bg-zinc-600/80",
};

const MAX_SGR_PARAM_LEN = 64;
const CSI_ANY_RE = /\x1b\[([0-?]*)([ -/]*)([@-~])/g;
const PURE_SGR_PARAMS_RE = /^[0-9;]*$/;

function resetSgrState(state: SgrState) {
  state.fg = "";
  state.bg = "";
  state.bold = false;
  state.dim = false;
  state.italic = false;
  state.underline = false;
}

function buildSgrClasses(state: SgrState): string {
  const parts: string[] = [];
  if (state.fg) parts.push(state.fg);
  if (state.bg) parts.push(state.bg);
  if (state.bold) parts.push("font-semibold");
  if (state.dim) parts.push("opacity-65");
  if (state.italic) parts.push("italic");
  if (state.underline) parts.push("underline");
  return parts.join(" ");
}

function applySgrParams(rawParams: string, state: SgrState) {
  if (rawParams.length > MAX_SGR_PARAM_LEN) return;
  if (!rawParams) {
    resetSgrState(state);
    return;
  }
  const codes = rawParams.split(";").map((part) => (part === "" ? 0 : Number.parseInt(part, 10)));
  for (let i = 0; i < codes.length; i += 1) {
    const code = codes[i];
    if (Number.isNaN(code)) continue;
    if (code === 0) {
      resetSgrState(state);
    } else if (code === 1) {
      state.bold = true;
    } else if (code === 2) {
      state.dim = true;
    } else if (code === 3) {
      state.italic = true;
    } else if (code === 4) {
      state.underline = true;
    } else if (code === 22) {
      state.bold = false;
      state.dim = false;
    } else if (code === 23) {
      state.italic = false;
    } else if (code === 24) {
      state.underline = false;
    } else if (code === 39) {
      state.fg = "";
    } else if (code === 49) {
      state.bg = "";
    } else if (code === 38 || code === 48) {
      const mode = codes[i + 1];
      if (mode === 5) i += 2;
      else if (mode === 2) i += 4;
    } else if (FG_CLASS_MAP[code]) {
      state.fg = FG_CLASS_MAP[code];
    } else if (BG_CLASS_MAP[code]) {
      state.bg = BG_CLASS_MAP[code];
    }
  }
}

function stripNonCsiControls(segment: string): string {
  // 剥离字符串序列（OSC/DCS/SOS/PM/APC）、nF、非 CSI 的 2 字节 ESC、8-bit C1 与不可见/Bidi 控制字符
  return segment
    .replace(ANSI_STRING_SEQ_RE, "")
    .replace(ANSI_NF_ESC_RE, "")
    .replace(/\x1b[@-Z\\-_]/g, "")
    .replace(C1_STRING_SEQ_RE, "")
    .replace(C1_CSI_RE, "")
    .replace(/\t/g, "    ")
    .replace(
      /[\x00-\x08\x0b\x0c\x0e-\x1a\x1c-\x1f\x7f-\x9f\u061c\u200e\u200f\u202a-\u202e\u2066-\u2069]/g,
      ""
    );
}

function appendStyledText(out: AnsiSegment[], text: string, state: SgrState) {
  if (!text) return;
  const classes = buildSgrClasses(state);
  const prev = out[out.length - 1];
  if (prev && prev.classes === classes) {
    prev.text += text;
  } else {
    out.push({ text, classes });
  }
}

function parseStyledSegment(segment: string, state: SgrState): AnsiSegment[] {
  const safe = stripNonCsiControls(segment);
  const out: AnsiSegment[] = [];
  let lastIndex = 0;
  CSI_ANY_RE.lastIndex = 0;
  let match: RegExpExecArray | null;
  while ((match = CSI_ANY_RE.exec(safe)) !== null) {
    if (match.index > lastIndex) {
      const text = safe.slice(lastIndex, match.index).replace(/\x1b/g, "");
      appendStyledText(out, text, state);
    }
    const params = match[1] ?? "";
    const intermediates = match[2] ?? "";
    const finalByte = match[3] ?? "";
    if (intermediates === "" && finalByte === "m" && PURE_SGR_PARAMS_RE.test(params)) {
      applySgrParams(params, state);
    }
    lastIndex = CSI_ANY_RE.lastIndex;
  }
  if (lastIndex < safe.length) {
    const tail = safe.slice(lastIndex).replace(/\x1b/g, "");
    appendStyledText(out, tail, state);
  }
  return out;
}

/**
 * 将原始后台任务输出解析为按行组织的白名单 SGR 样式片段（行数与文本与 `sanitizeJobOutput` 一致）。
 */
export function parseJobOutputAnsiLines(raw: string): AnsiSegment[][] {
  if (!raw) return [];
  const normalized = raw.replace(/\r\n/g, "\n");
  const rawLines = normalized.split("\n");
  if (normalized.endsWith("\n") && rawLines[rawLines.length - 1] === "") {
    rawLines.pop();
  }
  const state: SgrState = {
    fg: "",
    bg: "",
    bold: false,
    dim: false,
    italic: false,
    underline: false,
  };
  return rawLines.map((line) => {
    if (!line.includes("\r")) {
      return parseStyledSegment(line, state);
    }
    let chosen: AnsiSegment[] = [];
    for (const part of line.split("\r")) {
      const segs = parseStyledSegment(part, state);
      if (segs.some((s) => s.text.length > 0)) {
        chosen = segs;
      }
    }
    return chosen;
  });
}
