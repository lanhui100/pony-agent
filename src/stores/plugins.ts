import { defineStore } from "pinia";
import { safeInvoke } from "@/lib/tauri";
import type { ResolvedPluginUiSlot } from "@/types/plugin";

interface PluginUiSlotsState {
  slots: ResolvedPluginUiSlot[];
  loading: boolean;
  errorMessage: string | null;
}

let refreshSeq = 0;

export const usePluginStore = defineStore("plugins", {
  state: (): PluginUiSlotsState => ({
    slots: [],
    loading: false,
    errorMessage: null,
  }),
  actions: {
    async refreshSlots(): Promise<void> {
      const seq = ++refreshSeq;
      this.loading = true;
      this.errorMessage = null;
      try {
        const result = await safeInvoke<ResolvedPluginUiSlot[]>("list_plugin_ui_slots");
        if (seq !== refreshSeq) {
          return;
        }
        this.slots = Array.isArray(result) ? result : [];
      } catch (err) {
        if (seq !== refreshSeq) {
          return;
        }
        this.errorMessage = err instanceof Error ? err.message : String(err);
      } finally {
        if (seq === refreshSeq) {
          this.loading = false;
        }
      }
    },
  },
});
