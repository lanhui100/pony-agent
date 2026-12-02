/**
 * P2-C: Plugin Bundle, Sidecar, Trust Verification, and Desktop UI Slot contracts.
 * Mirrors `crates/pony-tools/src/plugin_host/bundle.rs` (`#[serde(rename_all = "camelCase")]`).
 */

export type PluginUiPlacement = "sidebar_panel" | "inspector_tab" | "modal_drawer";

export interface PluginSidecarSpec {
  command: string;
  args: string[];
  healthUrl?: string;
  port?: number;
  autoStart: boolean;
}

export interface PluginUiSlotSpec {
  slotId: string;
  title: string;
  entryUrl: string;
  placement: PluginUiPlacement;
  sandboxPolicy: string;
}

export interface InstalledPluginRecord {
  name: string;
  version: string;
  enabled: boolean;
  installedAtMs: number;
  canonicalRoot: string;
  manifestSha256: string;
  bundleExtSha256?: string;
  executableRelPath?: string;
  executableArgs: string[];
  executableSha256?: string;
  sidecar?: PluginSidecarSpec;
  sidecarSha256?: string;
  uiSlots: PluginUiSlotSpec[];
}

export interface PluginTrustVerification {
  name: string;
  trusted: boolean;
  reason?: string;
  canonicalRoot: string;
  manifestSha256: string;
}

export interface ResolvedPluginUiSlot {
  pluginName: string;
  pluginVersion: string;
  slotId: string;
  title: string;
  entryUrl: string;
  placement: PluginUiPlacement;
  sandboxPolicy: string;
  manifestSha256: string;
}
