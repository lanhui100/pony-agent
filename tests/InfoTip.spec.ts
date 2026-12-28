import { describe, expect, it } from "vitest";
import { mount } from "@vue/test-utils";
import InfoTip from "@/components/InfoTip.vue";

describe("InfoTip.vue", () => {
  it("toggles role=tooltip and aria-describedby on focus and dismisses on Escape without leaking", async () => {
    const wrapper = mount(InfoTip, {
      props: { text: "帮助说明文本" },
      global: { stubs: { Teleport: true } },
    });

    const trigger = wrapper.get("button");
    expect(trigger.attributes("aria-describedby")).toBeUndefined();
    expect(wrapper.find('[role="tooltip"]').exists()).toBe(false);

    await wrapper.get("span").trigger("focusin");
    const tooltip = wrapper.get('[role="tooltip"]');
    expect(tooltip.text()).toContain("帮助说明文本");
    expect(trigger.attributes("aria-describedby")).toBe(tooltip.attributes("id"));

    const escapeEvent = new KeyboardEvent("keydown", { key: "Escape", bubbles: true });
    let stopped = false;
    const origStop = escapeEvent.stopPropagation.bind(escapeEvent);
    escapeEvent.stopPropagation = () => {
      stopped = true;
      origStop();
    };
    window.dispatchEvent(escapeEvent);
    await wrapper.vm.$nextTick();

    expect(stopped).toBe(true);
    expect(wrapper.find('[role="tooltip"]').exists()).toBe(false);
    expect(trigger.attributes("aria-describedby")).toBeUndefined();

    wrapper.unmount();
  });
});
