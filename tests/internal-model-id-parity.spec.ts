import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { describe, expect, it } from "vitest";

const EXPECTED_INTERNAL_MODEL_NAME_REGEX =
  "/^model-(?:[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}|\\d+-[0-9a-f]{6}|[a-z0-9-]+-default)$/i";

function extractInternalModelNameRegexLiteral(source: string): string {
  const match = source.match(
    /const\s+INTERNAL_MODEL_NAME_PATTERN\s*=\s*(\/[^\n;]+\/[a-z]*)/,
  );
  if (!match?.[1]) {
    throw new Error(
      "INTERNAL_MODEL_NAME_PATTERN literal not found in src/components/chat/WorkspaceComposer.vue",
    );
  }
  return match[1].trim();
}

describe("INTERNAL_MODEL_NAME_PATTERN desktop/TUI parity gate", () => {
  it("keeps WorkspaceComposer.vue regex literal in sync with Rust TUI is_internal_model_id", () => {
    const vuePath = resolve(
      process.cwd(),
      "src/components/chat/WorkspaceComposer.vue",
    );
    const vueSource = readFileSync(vuePath, "utf8");
    const literal = extractInternalModelNameRegexLiteral(vueSource);
    expect(literal).toBe(EXPECTED_INTERNAL_MODEL_NAME_REGEX);

    const regex = new RegExp(
      literal.slice(1, literal.lastIndexOf("/")),
      literal.slice(literal.lastIndexOf("/") + 1),
    );

    const positiveCases = [
      "model-b0b9df36-c809-4d5f-a33e-6597ddf39b9a",
      "MODEL-B0B9DF36-C809-4D5F-A33E-6597DDF39B9A",
      "Model-b0b9df36-c809-4d5f-a33e-6597ddf39b9a",
      "model-1700000000-a1b2c3",
      "Model-openai-Default",
    ];
    for (const sample of positiveCases) {
      expect(regex.test(sample), `expected internal ID: ${sample}`).toBe(true);
    }

    const negativeCases = [
      "model-custom-pro",
      "model-1234567890123",
      "model-123-12345",
      "workbuddy/deepseek-v4.1-flash",
      "模型-默认",
    ];
    for (const sample of negativeCases) {
      expect(regex.test(sample), `expected non-internal ID: ${sample}`).toBe(
        false,
      );
    }
  });
});
