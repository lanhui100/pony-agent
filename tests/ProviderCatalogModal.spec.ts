import { afterEach, describe, expect, it, vi } from "vitest";
import { DOMWrapper, enableAutoUnmount, mount } from "@vue/test-utils";
import ProviderCatalogModal from "@/components/provider-config/ProviderCatalogModal.vue";

describe("ProviderCatalogModal", () => {
  enableAutoUnmount(afterEach);

  const baseProps = {
    open: true,
    providerName: "Test Provider",
    catalogIds: ["gpt-4o", "gpt-4.1", "claude-3.7"],
    filteredCatalogIds: ["gpt-4o", "gpt-4.1"],
    selectedCatalogIds: ["claude-3.7", "gpt-4o"],
    catalogSearch: "gpt",
    catalogLoading: false,
    catalogError: null,
    canAddSelectedCatalogModels: true,
    saving: false,
    iconActionClass: "icon-btn",
  };

  function mountModal(props: Record<string, unknown> = baseProps) {
    return mount(ProviderCatalogModal, {
      props: props as any,
      attachTo: document.body,
    });
  }

  it("shows filtered subset selection count and select-all label accurately", () => {
    mountModal();
    const body = new DOMWrapper(document.body);
    expect(body.text()).toContain("已选 1/2");
    expect(body.get('[data-testid="model-catalog-modal-select-all"]').text()).toBe("全选");
  });

  it("shows deselect-all only when every filtered item is selected", () => {
    mountModal({
      ...baseProps,
      selectedCatalogIds: ["claude-3.7", "gpt-4o", "gpt-4.1"],
    });
    const body = new DOMWrapper(document.body);
    expect(body.text()).toContain("已选 2/2");
    expect(body.get('[data-testid="model-catalog-modal-select-all"]').text()).toBe("取消全选");
  });

  it("disables submit button when saving or canAddSelectedCatalogModels is false", async () => {
    const wrapper = mountModal({ ...baseProps, saving: true });
    const body = new DOMWrapper(document.body);
    const addBtn = body.get('[data-testid="model-catalog-modal-add"]');
    expect((addBtn.element as HTMLButtonElement).disabled).toBe(true);

    await wrapper.setProps({ saving: false, canAddSelectedCatalogModels: false });
    expect((addBtn.element as HTMLButtonElement).disabled).toBe(true);

    await wrapper.setProps({ saving: false, canAddSelectedCatalogModels: true });
    expect((addBtn.element as HTMLButtonElement).disabled).toBe(false);
  });

  it("emits update:open(false) on Escape when open and cleans up listener when closed or unmounted", async () => {
    const onUpdateOpen = vi.fn();
    const wrapper = mountModal({ ...baseProps, open: true, "onUpdate:open": onUpdateOpen });

    window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" }));
    expect(onUpdateOpen).toHaveBeenCalledTimes(1);
    expect(onUpdateOpen).toHaveBeenLastCalledWith(false);

    await wrapper.setProps({ open: false });
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" }));
    expect(onUpdateOpen).toHaveBeenCalledTimes(1);

    await wrapper.setProps({ open: true });
    wrapper.unmount();
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" }));
    expect(onUpdateOpen).toHaveBeenCalledTimes(1);
  });
});
