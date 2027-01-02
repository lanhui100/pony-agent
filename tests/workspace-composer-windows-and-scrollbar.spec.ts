import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { mount } from "@vue/test-utils";
import { createPinia, setActivePinia } from "pinia";
import { TooltipProvider } from "reka-ui";
import WorkspaceComposer from "@/components/chat/WorkspaceComposer.vue";
import ScrollBar from "@/components/ui/ScrollBar.vue";
import { useRuntimeStore } from "@/stores/runtime";

describe("Frontend Waves 1-3: Windows multiline paste/IME guard & compact scrollbar", () => {
  beforeEach(() => {
    setActivePinia(createPinia());
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2027-01-02T02:00:00Z"));
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  function mountComposer(handleComposerKeydown = vi.fn()) {
    const wrapper = mount(
      {
        components: { WorkspaceComposer, TooltipProvider },
        setup() {
          return { handleComposerKeydown };
        },
        template: `
          <TooltipProvider>
            <WorkspaceComposer
              :show-reasoning-content="false"
              :can-undo-last-turn="false"
              undo-shortcut-label="Ctrl+Z"
              :handle-composer-keydown="handleComposerKeydown"
              :handle-primary-action="() => {}"
              :handle-undo-last-turn="() => {}"
              :set-composer-shell-ref="() => {}"
            />
          </TooltipProvider>
        `
      },
      { attachTo: document.body }
    );
    return { wrapper, handleComposerKeydown };
  }

  it("B1798852507999: normalizes Windows CRLF paste into a single draft and suppresses synthetic Enter during paste window", async () => {
    const runtimeStore = useRuntimeStore();
    const { wrapper, handleComposerKeydown } = mountComposer();
    const textarea = wrapper.get<HTMLTextAreaElement>('[data-testid="workspace-composer-input"]');

    const pasteEvent = new Event("paste", { bubbles: true, cancelable: true }) as ClipboardEvent;
    Object.defineProperty(pasteEvent, "clipboardData", {
      value: {
        getData: (type: string) => (type === "text/plain" ? "第一行\r\n第二行\r\n第三行" : "")
      }
    });
    textarea.element.dispatchEvent(pasteEvent);

    expect(runtimeStore.draftMessage).toBe("第一行\n第二行\n第三行");

    // 粘贴后紧随而来的合成 Enter 不应触发拆句提交
    await textarea.trigger("keydown", { key: "Enter", shiftKey: false });
    expect(handleComposerKeydown).not.toHaveBeenCalled();

    // 保护窗过后，用户显式按 Enter 才整段提交一次
    vi.advanceTimersByTime(150);
    await textarea.trigger("keydown", { key: "Enter", shiftKey: false });
    expect(handleComposerKeydown).toHaveBeenCalledTimes(1);
    wrapper.unmount();
  });

  it("B1798852507999: suppresses Windows WebView2 post-compositionend Enter with isComposing=false", async () => {
    const { wrapper, handleComposerKeydown } = mountComposer();
    const textarea = wrapper.get<HTMLTextAreaElement>('[data-testid="workspace-composer-input"]');

    await textarea.trigger("compositionstart");
    await textarea.trigger("keydown", { key: "Enter", shiftKey: false });
    expect(handleComposerKeydown).not.toHaveBeenCalled();

    await textarea.trigger("compositionend");
    // 刚结束组合态 20ms 内的确认回车不应误提交
    vi.advanceTimersByTime(20);
    await textarea.trigger("keydown", { key: "Enter", shiftKey: false });
    expect(handleComposerKeydown).not.toHaveBeenCalled();

    // 超过保护窗后正常提交
    vi.advanceTimersByTime(100);
    await textarea.trigger("keydown", { key: "Enter", shiftKey: false });
    expect(handleComposerKeydown).toHaveBeenCalledTimes(1);
    wrapper.unmount();
  });

  it("B1798853414073: applies compact shadcn-vue scrollbar class to composer textarea and ScrollBar compact variant", () => {
    const { wrapper } = mountComposer();
    const textarea = wrapper.get('[data-testid="workspace-composer-input"]');
    expect(textarea.classes()).toContain("scrollbar-compact");
    wrapper.unmount();

    const scrollBar = mount(ScrollBar, {
      props: { orientation: "vertical", compact: true },
      global: {
        stubs: {
          ScrollAreaScrollbar: {
            props: ["class"],
            template: '<div data-testid="sb-root" :class="$props.class"><slot /></div>'
          },
          ScrollAreaThumb: { template: '<div data-testid="sb-thumb" />' }
        }
      }
    });
    expect(scrollBar.get('[data-testid="sb-root"]').classes()).toContain("w-1.5");
  });
});
