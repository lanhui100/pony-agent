import { beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { flushPromises, mount } from "@vue/test-utils";
import PluginUiSlotPanel from "@/components/plugins/PluginUiSlotPanel.vue";
import { isSafePluginEntryUrl, sanitizeSandboxPolicy } from "@/lib/plugins/slot-security";
import type { ResolvedPluginUiSlot } from "@/types/plugin";

const safeInvokeMock = vi.fn();

vi.mock("@/lib/tauri", () => ({
  safeInvoke: (...args: unknown[]) => safeInvokeMock(...args),
}));

function sampleSlot(overrides: Partial<ResolvedPluginUiSlot> = {}): ResolvedPluginUiSlot {
  return {
    pluginName: "demo-plugin",
    pluginVersion: "1.0.0",
    slotId: "dashboard",
    title: "Demo 面板",
    entryUrl: "http://127.0.0.1:43120/ui",
    placement: "sidebar_panel",
    sandboxPolicy: "allow-scripts allow-forms allow-same-origin",
    manifestSha256: "abcdef1234567890abcdef1234567890",
    ...overrides,
  };
}

describe("P2-2 plugin UI slot security & rendering", () => {
  beforeEach(() => {
    setActivePinia(createPinia());
    safeInvokeMock.mockReset();
  });

  it("validates loopback HTTP and HTTPS entry URLs fail-closed", () => {
    expect(isSafePluginEntryUrl("http://127.0.0.1:43120/ui")).toBe(true);
    expect(isSafePluginEntryUrl("http://localhost:8080/panel")).toBe(true);
    expect(isSafePluginEntryUrl("http://[::1]:9000/")).toBe(true);
    expect(isSafePluginEntryUrl("https://plugin.example.com/app")).toBe(true);

    expect(isSafePluginEntryUrl("http://example.com/evil")).toBe(false);
    expect(isSafePluginEntryUrl("javascript:alert(1)")).toBe(false);
    expect(isSafePluginEntryUrl("file:///etc/passwd")).toBe(false);
    expect(isSafePluginEntryUrl("data:text/html,<h1>x</h1>")).toBe(false);
    expect(isSafePluginEntryUrl("https://user:pass@example.com/")).toBe(false);
    expect(isSafePluginEntryUrl("http://127.0.0.1:8080/\nfoo")).toBe(false);
  });

  it("strips dangerous iframe sandbox tokens", () => {
    expect(
      sanitizeSandboxPolicy(
        "allow-scripts allow-same-origin allow-top-navigation allow-top-navigation-custom allow-popups-to-escape-sandbox"
      )
    ).toBe("allow-scripts");
    expect(sanitizeSandboxPolicy("allow-same-origin")).toBe("allow-scripts allow-forms");
    expect(sanitizeSandboxPolicy(undefined)).toBe("allow-scripts allow-forms");
    // Fail-closed allowlist: reject unknown/non-allowlisted tokens, normalize case/whitespace & deduplicate
    expect(
      sanitizeSandboxPolicy("  ALLOW-SCRIPTS  allow-modals allow-pointer-lock allow-popups allow-downloads allow-scripts ")
    ).toBe("allow-scripts allow-popups allow-downloads");
    expect(sanitizeSandboxPolicy("allow-modals allow-pointer-lock")).toBe("allow-scripts allow-forms");
  });

  it("renders sandboxed iframe with sanitized policy and blocks unsafe URLs", () => {
    const wrapper = mount(PluginUiSlotPanel, {
      props: {
        slots: [sampleSlot()],
      },
    });
    const iframe = wrapper.get('[data-testid="plugin-slot-iframe"]');
    expect(iframe.attributes("src")).toBe("http://127.0.0.1:43120/ui");
    expect(iframe.attributes("sandbox")).toBe("allow-scripts allow-forms");
    expect(wrapper.get('[data-testid="plugin-slot-fingerprint"]').text()).toContain("abcdef123456");
    wrapper.unmount();

    const blocked = mount(PluginUiSlotPanel, {
      props: {
        slots: [sampleSlot({ entryUrl: "javascript:alert(1)" })],
      },
    });
    expect(blocked.find('[data-testid="plugin-slot-iframe"]').exists()).toBe(false);
    expect(blocked.find('[data-testid="plugin-slot-blocked-url"]').exists()).toBe(true);
    blocked.unmount();
  });

  it("loads slots through usePluginStore when slots prop is omitted", async () => {
    safeInvokeMock.mockResolvedValueOnce([sampleSlot({ title: "Store 面板" })]);
    const wrapper = mount(PluginUiSlotPanel);
    await flushPromises();
    expect(safeInvokeMock).toHaveBeenCalledWith("list_plugin_ui_slots");
    expect(wrapper.get('[data-testid="plugin-slot-iframe"]').attributes("src")).toBe(
      "http://127.0.0.1:43120/ui"
    );
    wrapper.unmount();
  });
});
