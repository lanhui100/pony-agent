export type WorkspaceMode = "coding" | "work";
export type HarnessMode = "standard" | "minimal";

export type AppSettings = {
  workspaceMode: WorkspaceMode;
  /** Harness 模式：standard（完整工具面与提示词，默认）| minimal（极简 4 核心工具 + 精简提示词） */
  harnessMode?: HarnessMode;
  /**
   * Wave43 D7：全局轨迹上报开关（配置页「诊断与遥测」，落盘键 `agentTraceReporting`）。
   * 契约：缺省 `false`（默认关闭）；为 `false` 时 core 侧零 span 分配、零网络出口。
   */
  agentTraceReporting: boolean;
  /** Wave-4 C1：OTel 端点与鉴权配置（支持 settings 持久化 > 进程 env > 默认内置端点） */
  otelEndpoint?: string;
  otelToken?: string;
  otelServiceName?: string;
  otelSamplingRatio?: number;
  /** Wave-5 K3：会话成本预算上限 (USD)。<= 0 或未设置时视为无预算限制。 */
  costBudgetUsd?: number | null;
  /** Wave-7 G2：用量治理策略配置（与 Rust serde camelCase 严格一致） */
  usageGovernancePolicy?: {
    window?: "session" | "day";
    softRatio?: number | null;
    hardLimitUsd?: number | null;
    enforcement?: boolean;
  };
  /**
   * B125：子代理并发上限（落盘键 `subagentMaxConcurrent`，与 Rust serde camelCase 严格一致）。
   * 后端把生效值 clamp 到 1..=8 并回显；`null`/缺省 = 使用默认值（4）。
   */
  subagentMaxConcurrent?: number | null;
  /**
   * Linux `bwrap` 沙箱是否允许共享宿主网络命名空间（落盘键 `sandboxAllowNetwork`）。
   * 缺省 `null`/未设置等价于 `true`（仅隔离文件系统/PID/IPC）；设为 `false` 时附加 `--unshare-net` 断网。
   */
  sandboxAllowNetwork?: boolean | null;
  /**
   * 后端性能飞行记录仪开关（落盘键 `flightRecorderEnabled`）。
   * 缺省 `null`/未设置等价于 `true`（默认开启，异常自动落盘）。
   */
  flightRecorderEnabled?: boolean | null;
  /**
   * 桌面端对话时间线是否显示思考过程（落盘键 `showReasoningContent`）。
   * 缺省 `null`/未设置等价于 `false`（默认隐藏思考过程块）。
   */
  showReasoningContent?: boolean | null;
};
