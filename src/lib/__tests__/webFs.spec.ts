import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  __resetWebFsForTests,
  getWebDirectoryPickerState,
  listWebDirectory,
  requestWebDirectoryPick,
  resolveWebDirectoryPick,
  subscribeWebDirectoryPicker
} from "../webFs";
import { __resetWebTransportForTests, configureWebTransport, exchangeLaunchToken } from "../webTransport";

describe("webFs", () => {
  beforeEach(() => {
    __resetWebFsForTests();
    __resetWebTransportForTests();
    configureWebTransport({ baseUrl: "" });
  });

  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("listWebDirectory builds query string with path, show_hidden, and dirs_only", async () => {
    const fetchMock = vi.fn().mockImplementation(async (url: string) => {
      if (url === "/v1/auth/exchange") {
        return new Response(
          JSON.stringify({ mode: "memory_token", sessionToken: "sess_fs_1", expires_in_secs: 3600 }),
          { status: 200, headers: { "Content-Type": "application/json" } }
        );
      }
      return new Response(
        JSON.stringify({
          current_path: "/tmp/demo",
          parent_path: "/tmp",
          home_path: "/home/dev",
          entries: [{ name: "sub", path: "/tmp/demo/sub", is_dir: true, is_symlink: false }],
          truncated: false
        }),
        { status: 200, headers: { "Content-Type": "application/json" } }
      );
    });
    vi.stubGlobal("fetch", fetchMock);

    await exchangeLaunchToken("launch_tok_12345");
    const res = await listWebDirectory("/tmp/demo", { showHidden: true, dirsOnly: true });

    expect(res.current_path).toBe("/tmp/demo");
    expect(res.entries).toHaveLength(1);
    const [calledUrl, init] = fetchMock.mock.calls[1] as [string, RequestInit];
    expect(calledUrl).toBe("/v1/fs/list?path=%2Ftmp%2Fdemo&show_hidden=true&dirs_only=true");
    expect((init.headers as Record<string, string>).Authorization).toBe("Bearer sess_fs_1");
  });

  it("picker controller resolves chosen path, normalizes empty string to null, and cancels superseded calls", async () => {
    const states: Array<{ open: boolean; title: string }> = [];
    const unsub = subscribeWebDirectoryPicker((s) => {
      states.push({ open: s.open, title: s.title });
    });

    const p1 = requestWebDirectoryPick({ title: "Pick A" });
    expect(getWebDirectoryPickerState().open).toBe(true);

    // Re-entrant call cancels p1 with null
    const p2 = requestWebDirectoryPick({ title: "Pick B", defaultPath: "/workspace" });
    expect(await p1).toBeNull();
    expect(getWebDirectoryPickerState().title).toBe("Pick B");

    resolveWebDirectoryPick("  /workspace/app  ");
    expect(await p2).toBe("/workspace/app");
    expect(getWebDirectoryPickerState().open).toBe(false);

    // Whitespace-only resolves to null
    const p3 = requestWebDirectoryPick();
    resolveWebDirectoryPick("   ");
    expect(await p3).toBeNull();

    expect(states.length).toBeGreaterThanOrEqual(4);
    unsub();
  });
});
