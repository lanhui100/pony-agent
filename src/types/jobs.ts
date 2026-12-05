export type BackgroundJobStatus = "running" | "completed" | "failed" | "killed" | string;

export interface BackgroundJobItem {
  job_id: string;
  command: string;
  status: BackgroundJobStatus;
  pid: number;
  started_at: number;
  kind: string;
  description?: string | null;
}

export interface JobOutputResponse {
  job_id: string;
  status: BackgroundJobStatus;
  output: string;
  cursor: number;
  exit_code?: number | null;
  stdout_truncated?: boolean | null;
  stderr_truncated?: boolean | null;
}

export interface JobKillResponse {
  job_id: string;
  killed: boolean;
}
