import test from "node:test";
import assert from "node:assert/strict";
import { retryAsync } from "./retry.mjs";

test("succeeds on final allowed attempt", async () => {
  let calls = 0;
  const result = await retryAsync(async (attempt) => {
    calls += 1;
    if (attempt < 3) {
      throw new Error(`fail-${attempt}`);
    }
    return "ok-3";
  }, 3);
  assert.equal(result, "ok-3");
  assert.equal(calls, 3);
});

test("rethrows last error after exhausting all attempts", async () => {
  let calls = 0;
  await assert.rejects(
    async () => {
      await retryAsync(async (attempt) => {
        calls += 1;
        throw new Error(`boom-${attempt}`);
      }, 2);
    },
    /boom-2/
  );
  assert.equal(calls, 2);
});
