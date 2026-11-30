import { describe, expect, it } from "vitest";
import { mount } from "@vue/test-utils";
import ProviderCatalogModal from "@/components/provider-config/ProviderCatalogModal.vue";

describe("ProviderCatalogModal", () => {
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

  it("shows filtered subset selection count and select-all label accurately", () => {
    const wrapper = mount(ProviderCatalogModal, { props: baseProps });
    expect(wrapper.text()).toContain("已选 1/2");
    expect(wrapper.get('[data-testid="model-catalog-modal-select-all"]').text()).toBe("全选");
  });

  it("shows deselect-all only when every filtered item is selected", () => {
    const wrapper = mount(ProviderCatalogModal, {
      props: {
        ...baseProps,
        selectedCatalogIds: ["claude-3.7", "gpt-4o", "gpt-4.1"],
      },
    });
    expect(wrapper.text()).toContain("已选 2/2");
    expect(wrapper.get('[data-testid="model-catalog-modal-select-all"]').text()).toBe("取消全选");
  });

  it("disables submit button when saving or canAddSelectedCatalogModels is false", async () => {
    const wrapper = mount(ProviderCatalogModal, {
      props: { ...baseProps, saving: true },
    });
    const addBtn = wrapper.get('[data-testid="model-catalog-modal-add"]');
    expect((addBtn.element as HTMLButtonElement).disabled).toBe(true);

    await wrapper.setProps({ saving: false, canAddSelectedCatalogModels: false });
    expect((addBtn.element as HTMLButtonElement).disabled).toBe(true);

    await wrapper.setProps({ saving: false, canAddSelectedCatalogModels: true });
    expect((addBtn.element as HTMLButtonElement).disabled).toBe(false);
  });
});
