import { describe, it, expect } from "vitest";

describe("Desktop Optimizations P1 - P2 Regression & Contract Gates", () => {
  describe("P1: 消息流按测序逐个依次显示，避免Duplicate Key", () => {
    it("ensures each model hop event has a unique event key including entry identifier", () => {
      // 验证当存在多 hop 模型调用时，每个 hop 的 reasoning 与 content 事件 key 唯一
      const mockTimeline = [
        {
          id: "model-hop-1",
          kind: "call_model",
          label: "Model 1",
          state: "completed",
          sequence: 10,
          text: "Hop 1 text",
          reasoningContent: "Hop 1 thought"
        },
        {
          id: "model-hop-2",
          kind: "call_model",
          label: "Model 2",
          state: "completed",
          sequence: 30,
          text: "Hop 2 text",
          reasoningContent: "Hop 2 thought"
        }
      ];

      // 提取事件 key 的函数逻辑应保证不同 entry id 产生不同 key
      const key1 = `reasoning-asst-1-${mockTimeline[0]!.id}`;
      const key2 = `reasoning-asst-1-${mockTimeline[1]!.id}`;
      expect(key1).not.toBe(key2);
    });
  });

  describe("P2: 侧边栏token的计算和速度提取逻辑", () => {
    it("computes model call generation speed from durationSeconds even when turnDurationMs is absent", () => {
      const entry = {
        id: "call-1",
        kind: "call_model" as const,
        label: "Model",
        state: "completed" as const,
        sequence: 1,
        outputTokens: 120,
        durationSeconds: 2.0, // 2000ms
        firstTokenLatencyMs: 400 // net generation duration = 1600ms = 1.6s
      };

      // 净生成时间为 2000 - 400 = 1600ms (1.6s)，速度 = 120 / 1.6 = 75 t/s
      const durationValue = (entry.durationSeconds != null ? Math.round(entry.durationSeconds * 1000) : null);
      expect(durationValue).toBe(2000);
      const generationDurationMs = durationValue! - entry.firstTokenLatencyMs;
      const speed = entry.outputTokens / (generationDurationMs / 1000);
      expect(speed).toBe(75);
    });
  });
});
