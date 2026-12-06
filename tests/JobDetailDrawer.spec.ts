import { describe, expect, it } from "vitest";
import {
  countOutputLines,
  formatJobElapsed,
  formatJobStatusZh,
  sanitizeJobOutput,
} from "@/lib/jobOutputSanitizer";

describe("jobOutputSanitizer", () => {
  it("strips ANSI CSI/OSC sequences, collapses CR progress bars, and expands tabs", () => {
    const raw =
      "\x1b[32mPASS\x1b[0m\tunit\r\nDownloading 10%\rDownloading 50%\rDownloading 100%\n\x1b]0;title\x07clean\n";
    expect(sanitizeJobOutput(raw)).toBe("PASS    unit\nDownloading 100%\nclean\n");
  });

  it("counts lines accurately without inflating trailing newline", () => {
    expect(countOutputLines("")).toBe(0);
    expect(countOutputLines("a\n")).toBe(1);
    expect(countOutputLines("a\nb\nc\n")).toBe(3);
    expect(countOutputLines("a\nb")).toBe(2);
  });

  it("formats wire job statuses to Chinese labels consistently", () => {
    expect(formatJobStatusZh("running")).toBe("运行中");
    expect(formatJobStatusZh("completed")).toBe("已完成");
    expect(formatJobStatusZh("killed")).toBe("已终止");
    expect(formatJobStatusZh("failed")).toBe("失败");
    expect(formatJobStatusZh("unknown")).toBe("失败");
  });

  it("formats elapsed seconds into compact duration strings", () => {
    expect(formatJobElapsed(100, 100)).toBe("");
    expect(formatJobElapsed(100, 145)).toBe("45s");
    expect(formatJobElapsed(100, 225)).toBe("2m5s");
    expect(formatJobElapsed(100, 3760)).toBe("1h1m");
  });
});
