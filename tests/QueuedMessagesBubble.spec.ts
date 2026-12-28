import { describe, expect, it } from "vitest";
import { mount } from "@vue/test-utils";
import QueuedMessagesBubble from "@/components/chat/QueuedMessagesBubble.vue";
import type { QueuedMessageItem } from "@/types/runtime";

describe("QueuedMessagesBubble.vue", () => {
  const dummyMessages: QueuedMessageItem[] = [
    {
      id: "msg-1",
      sessionId: "s1",
      content: "First queued message",
      mode: "queue",
      createdAt: 1000,
    },
    {
      id: "msg-2",
      sessionId: "s1",
      content: "Second queued message",
      mode: "queue",
      createdAt: 2000,
    },
    {
      id: "msg-3",
      sessionId: "s1",
      content: "Third queued message",
      mode: "queue",
      createdAt: 3000,
    },
  ];

  it("renders stacked queued messages when length > 2", () => {
    const wrapper = mount(QueuedMessagesBubble, {
      props: {
        messages: dummyMessages,
      },
    });

    expect(wrapper.find("[data-testid='queued-messages-container']").exists()).toBe(true);
    expect(wrapper.findAll(".queue-bubble").length).toBe(3);

    // 检查第 1 条排队文本
    expect(wrapper.text()).toContain("First queued message");
  });

  it("emits steer event when ArrowUp button clicked", async () => {
    const wrapper = mount(QueuedMessagesBubble, {
      props: {
        messages: dummyMessages,
      },
    });

    const steerBtn = wrapper.find("[data-testid='queue-steer-btn-0']");
    expect(steerBtn.exists()).toBe(true);

    await steerBtn.trigger("click");
    expect(wrapper.emitted("steer")).toBeTruthy();
    expect(wrapper.emitted("steer")![0]).toEqual(["msg-1"]);
  });

  it("emits remove event when trash button clicked on expanded message", async () => {
    const wrapper = mount(QueuedMessagesBubble, {
      props: {
        messages: dummyMessages,
      },
    });

    const container = wrapper.find("[data-testid='queued-messages-container']");
    await container.trigger("mouseenter");

    const removeBtn = wrapper.find("[data-testid='queue-remove-btn-1']");
    expect(removeBtn.exists()).toBe(true);

    await removeBtn.trigger("click");
    expect(wrapper.emitted("remove")).toBeTruthy();
    expect(wrapper.emitted("remove")![0]).toEqual(["msg-2"]);
  });

  it("supports keyboard focusin/focusout expansion and pinned +N expand/collapse with action buttons", async () => {
    const wrapper = mount(QueuedMessagesBubble, {
      props: {
        messages: dummyMessages,
      },
    });

    const container = wrapper.get("[data-testid='queued-messages-container']");
    const stackBtn = wrapper.get("[data-testid='queue-stack-count']");
    expect(stackBtn.attributes("aria-expanded")).toBe("false");

    // 点击 +N 展开并固定（即使未 hover 也应展示后续项的操作按钮）
    await stackBtn.trigger("click");
    expect(wrapper.find("[data-expanded='true']").exists()).toBe(true);
    expect(wrapper.find("[data-testid='queue-remove-btn-1']").exists()).toBe(true);

    // 点击收起按钮可折叠
    const collapseBtn = wrapper.get("[data-testid='queue-stack-collapse']");
    await collapseBtn.trigger("click");
    expect(wrapper.find("[data-expanded='true']").exists()).toBe(false);

    // focusin 展开，焦点仍在容器内时不折叠，移出容器后折叠
    await container.trigger("focusin");
    expect(wrapper.find("[data-expanded='true']").exists()).toBe(true);

    const innerBtn = wrapper.get("[data-testid='queue-steer-btn-0']").element;
    await container.trigger("focusout", { relatedTarget: innerBtn });
    expect(wrapper.find("[data-expanded='true']").exists()).toBe(true);

    await container.trigger("focusout", { relatedTarget: document.body });
    expect(wrapper.find("[data-expanded='true']").exists()).toBe(false);
  });
});
