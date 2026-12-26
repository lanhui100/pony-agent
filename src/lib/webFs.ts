// Web 模式远程目录浏览与目录选择器控制器（纯 src/lib，不依赖 @/stores 或 @tauri-apps/*）。

import { webFetchJson } from "@/lib/webTransport";

export interface WebFsEntry {
  name: string;
  path: string;
  is_dir: boolean;
  is_symlink: boolean;
}

export interface WebFsListResponse {
  current_path: string;
  parent_path: string | null;
  home_path: string;
  entries: WebFsEntry[];
  truncated: boolean;
}

export interface ListWebDirectoryOptions {
  showHidden?: boolean;
  dirsOnly?: boolean;
}

export async function listWebDirectory(
  path?: string,
  options?: ListWebDirectoryOptions
): Promise<WebFsListResponse> {
  const params = new URLSearchParams();
  const trimmed = path?.trim();
  if (trimmed) {
    params.set("path", trimmed);
  }
  if (options?.showHidden !== undefined) {
    params.set("show_hidden", String(options.showHidden));
  }
  if (options?.dirsOnly !== undefined) {
    params.set("dirs_only", String(options.dirsOnly));
  }
  const qs = params.toString();
  const url = qs ? `/v1/fs/list?${qs}` : "/v1/fs/list";
  return webFetchJson<WebFsListResponse>(url, { method: "GET" });
}

export interface WebDirectoryPickerOptions {
  title?: string;
  defaultPath?: string;
}

export interface WebDirectoryPickerRequest {
  open: boolean;
  title: string;
  defaultPath?: string;
}

type PickerListener = (req: WebDirectoryPickerRequest) => void;

const DEFAULT_TITLE = "选择工作区目录";
const pickerListeners = new Set<PickerListener>();
let activeResolve: ((path: string | null) => void) | null = null;
let currentRequest: WebDirectoryPickerRequest = {
  open: false,
  title: DEFAULT_TITLE
};

function emitPickerState(): void {
  const snapshot: WebDirectoryPickerRequest = { ...currentRequest };
  for (const listener of pickerListeners) {
    try {
      listener(snapshot);
    } catch {
      // 单个监听者异常不得阻断其余订阅者
    }
  }
}

export function getWebDirectoryPickerState(): WebDirectoryPickerRequest {
  return { ...currentRequest };
}

export function subscribeWebDirectoryPicker(listener: PickerListener): () => void {
  pickerListeners.add(listener);
  return () => {
    pickerListeners.delete(listener);
  };
}

export function requestWebDirectoryPick(
  options?: WebDirectoryPickerOptions
): Promise<string | null> {
  if (activeResolve) {
    const prev = activeResolve;
    activeResolve = null;
    prev(null);
  }

  return new Promise<string | null>((resolve) => {
    activeResolve = resolve;
    currentRequest = {
      open: true,
      title: options?.title?.trim() || DEFAULT_TITLE,
      defaultPath: options?.defaultPath?.trim() || undefined
    };
    emitPickerState();
  });
}

export function resolveWebDirectoryPick(path: string | null): void {
  const resolve = activeResolve;
  activeResolve = null;
  currentRequest = {
    open: false,
    title: DEFAULT_TITLE,
    defaultPath: undefined
  };
  emitPickerState();
  if (resolve) {
    const normalized = typeof path === "string" ? path.trim() : "";
    resolve(normalized ? normalized : null);
  }
}

/** 仅用于测试重置内部单例状态。 */
export function __resetWebFsForTests(): void {
  if (activeResolve) {
    const prev = activeResolve;
    activeResolve = null;
    prev(null);
  }
  currentRequest = { open: false, title: DEFAULT_TITLE };
  pickerListeners.clear();
}
