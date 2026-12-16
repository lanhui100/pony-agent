import tailwindcss from "@tailwindcss/vite";
import vue from "@vitejs/plugin-vue";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { defineConfig } from "vitest/config";

// PA-096：改用 import.meta.url 推导目录，兼容 vite `--configLoader native`
// （进程内加载，沙箱环境无需 spawn 子进程）与默认 bundle 两种 loader。
const configDirname = path.dirname(fileURLToPath(import.meta.url));

export default defineConfig({
  plugins: [vue(), tailwindcss()],
  resolve: {
    alias: {
      "@": path.resolve(configDirname, "./src")
    }
  },
  test: {
    environment: "jsdom",
    include: [
      "tests/**/*.spec.ts",
      "tests/**/*.test.ts",
      "src/**/__tests__/**/*.spec.ts"
    ],
    exclude: ["tests/e2e/**"],
    outputFile: {
      json: "test-results/vitest/results.json"
    },
    coverage: {
      provider: "v8",
      reporter: ["text", "json-summary"],
      reportsDirectory: "coverage/vitest",
      include: [
        "src/App.vue",
        "src/components/HomeWorkspace.vue",
        // 2026-12-16（ADR 2026-12-16-ci-pipeline-time-economics-and-windows-split）：
        // 将原 test:ui-guard subset include 的两个核心 composable 并回全量口径，
        // 使 CI 可直接基于 coverage-summary.json 校验 UI 护栏，消除二次全量 Vitest 启动。
        "src/components/home-workspace/useWorkspaceTurnEvents.ts",
        "src/components/home-workspace/useWorkspaceCommandsAndShortcuts.ts",
        "src/components/HomeSessionSidebar.vue",
        // W56-T⑤：运行时 store 是本产品最大的状态机（会话隔离/流事件/授权透传都在这里），
        // 必须纳入覆盖率门禁，否则它的回归只能靠"用例自觉"。
        "src/stores/runtime.ts",
        // B1795831357716（2026-11-28）：runtime.ts 拆成 12 个子模块后只剩 78 行装配壳，
        // 真正的状态机搬到了 src/stores/runtime/**（实测 7176 行）。上面那条 `runtime.ts`
        // 单文件 include 因此变成「只统计壳、放过主体」——覆盖率门禁在拆解当天就失效了。
        // 这里按目录纳管主体；__tests__ 与 fixtures 是测试自身，统计它们等于用被测代码给
        // 被测代码打分（自我抬分），故排除。
        "src/stores/runtime/**/*.ts"
      ],
      exclude: [
        "src/stores/runtime/__tests__/**",
        "src/stores/runtime/fixtures/**",
        "src/stores/runtime/types.ts"
      ],
      // W56-T⑤ / B1795831357716 / 2026-12-16 重锚：并入 2 个 composable 后 193-spec 全量实测
      // lines 87.03% / functions 87.57% / statements 86.49% / branches 78.99%，向下取整重锚。
      thresholds: {
        lines: 87,
        functions: 87,
        statements: 86,
        branches: 78
      }
    }
  }
});
