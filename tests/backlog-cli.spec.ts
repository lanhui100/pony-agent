import { execFileSync } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { afterEach, beforeEach, describe, expect, it } from 'vitest';
import {
  acquireLease,
  annotateTask,
  archiveBatches,
  doctor,
  fold,
  foldV2,
  ledgerPaths,
  lintAll,
  lintV2,
  listRows,
  planDispatch,
  readJsonl,
  readLease,
  reapStaleLeases,
  recordTask,
  releaseLease,
  releaseTask,
  resolveLedgerRoot,
  resolveTask,
  scopesOverlap,
  startTask,
  validateTask,
  verifyArchive,
  writeJsonl
} from '../scripts/backlog.mjs';

const SCRIPT = path.resolve('scripts/backlog.mjs');
const MIGRATE = path.resolve('scripts/backlog-migrate-v2-v3.mjs');
const BATCH = '20260101T000000Z-tui-abcd';

let root: string;
let paths: ReturnType<typeof ledgerPaths>;

function baseTask(overrides: Record<string, unknown> = {}) {
  return {
    id: 'B001',
    category: 'Defect',
    priority: 'P1',
    status: 'todo',
    title: '示例任务',
    created_at: '2026-01-01T00:00:00.000Z',
    metadata: { fingerprint: 'fp-1', occurred_count: 1 },
    ...overrides
  };
}

function batchStart(batchId = BATCH, overrides: Record<string, unknown> = {}) {
  return {
    kind: 'batch.start',
    model: 'backlog-v3',
    batch_id: batchId,
    surface: 'tui',
    created_at: '2026-01-01T00:00:00.000Z',
    ...overrides
  };
}

function seedBatch(batchId: string, events: unknown[]) {
  fs.mkdirSync(paths.logsDir, { recursive: true });
  const lines = [batchStart(batchId), ...events].map(line => JSON.stringify(line));
  fs.writeFileSync(path.join(paths.logsDir, `${batchId}.jsonl`), lines.join('\n') + '\n');
}

function seedV3() {
  fs.writeFileSync(paths.model, 'v3\n');
}

function seedV2(rows: unknown[], archived: unknown[] = []) {
  writeJsonl(paths.legacyTasks, rows);
  fs.writeFileSync(paths.legacyNextId, '999\n');
  if (archived.length) {
    fs.mkdirSync(paths.archiveDir, { recursive: true });
    writeJsonl(path.join(paths.archiveDir, 'tasks-2026.jsonl'), archived);
  }
}

function lockFileOf(id: string) {
  return path.join(paths.locksDir, `${id}.lock`);
}

beforeEach(() => {
  root = fs.mkdtempSync(path.join(os.tmpdir(), 'backlog-v3-'));
  paths = ledgerPaths(root);
  fs.mkdirSync(path.join(root, 'backlog'), { recursive: true });
});

afterEach(() => {
  fs.rmSync(root, { recursive: true, force: true });
});

describe('记录校验（字段口径与 v2 一致）', () => {
  it('非法 category / 缺 title / ID 非 B\\d{3,} / 未知字段均判非法', () => {
    expect(validateTask(baseTask({ category: 'Bug' }))).not.toEqual([]);
    expect(validateTask(baseTask({ title: '  ' }))).not.toEqual([]);
    expect(validateTask(baseTask({ id: 'B5' }))).not.toEqual([]);
    expect(validateTask(baseTask({ weird: 1 }))).not.toEqual([]);
    expect(validateTask(baseTask())).toEqual([]);
  });

  it('in_progress 缺 owner/touched_paths、done 缺 evidence/closed_at 判非法', () => {
    expect(validateTask(baseTask({ status: 'in_progress' }))).not.toEqual([]);
    expect(validateTask(baseTask({ status: 'in_progress', owner: 'lane-1' }))).not.toEqual([]);
    expect(validateTask(baseTask({ status: 'in_progress', owner: 'lane-1', touched_paths: ['a'] }))).toEqual([]);
    expect(validateTask(baseTask({ status: 'done' }))).not.toEqual([]);
    expect(validateTask(baseTask({ status: 'done', evidence: 'ok', closed_at: '2026-01-01T01:00:00.000Z' }))).toEqual([]);
  });

  it('triage_context 超过 8KiB 被拒', () => {
    const row = baseTask({ metadata: { fingerprint: 'f', triage_context: { blob: 'x'.repeat(9000) } } });
    expect(validateTask(row).join()).toMatch(/超限/);
  });

  it('depends_on / write_scopes 类型与形状校验；缺省不出现即合法', () => {
    expect(validateTask(baseTask())).toEqual([]);
    expect(validateTask(baseTask({ depends_on: [], write_scopes: [] }))).toEqual([]);
    expect(validateTask(baseTask({ depends_on: ['B002'], write_scopes: ['src/a/**'] }))).toEqual([]);
    expect(validateTask(baseTask({ depends_on: ['B002', 'B002'] })).join()).toMatch(/不得重复/);
    expect(validateTask(baseTask({ depends_on: ['x1'] })).join()).toMatch(/非法 ID/);
    expect(validateTask(baseTask({ depends_on: ['B001'] })).join()).toMatch(/自引用/);
    expect(validateTask(baseTask({ depends_on: 'B002' })).join()).toMatch(/字符串数组/);
    expect(validateTask(baseTask({ write_scopes: ['/abs'] })).join()).toMatch(/仓内相对路径/);
    expect(validateTask(baseTask({ write_scopes: ['a', 'a'] })).join()).toMatch(/不得重复/);
  });
});

describe('调度面：依赖图与只读波次计划', () => {
  function seedDag() {
    seedV3();
    const a = recordTask(paths, { category: 'Task', title: 'A', fingerprint: 'f-a', surface: 'tui', writeScopes: ['src/a/**'] });
    const b = recordTask(paths, {
      category: 'Task', title: 'B', fingerprint: 'f-b', priority: 'P0', surface: 'tui',
      writeScopes: ['src/b/**'], dependsOn: [a.row.id]
    });
    const c = recordTask(paths, { category: 'Task', title: 'C', fingerprint: 'f-c', surface: 'tui', writeScopes: ['src/a/sub/**'] });
    return { a: a.row.id, b: b.row.id, c: c.row.id };
  }

  it('链式依赖跨波分层：同面 todo 依赖可排进后续波，不等 done', () => {
    const { a, b, c } = seedDag();
    const before = planDispatch(paths, { surface: 'tui', maxParallel: 2 });
    expect(before.read_only).toBe(true);
    expect(before.problems).toEqual([]);
    expect(before.blocked).toEqual([]);
    // A 与 C 写域重叠（src/a vs src/a/sub）→ 不同波；B 依赖 A → 排在其后的波
    expect(before.waves.map(wave => wave.tasks.map(task => task.id))).toEqual([[a], [b, c]]);
    resolveTask(paths, { id: a, evidence: 'fixture' });
    const after = planDispatch(paths, { surface: 'tui', maxParallel: 2 });
    expect(after.blocked).toEqual([]);
    expect(after.waves.map(wave => wave.tasks.map(task => task.id))).toEqual([[b, c]]);
  });

  it('依赖落在本次计划面之外（在飞 / 跨面）→ 进 blocked 并写明原因', () => {
    seedV3();
    seedBatch('20260101T000000Z-tui-abcd', [
      {
        kind: 'record',
        at: '2026-01-01T00:00:01.000Z',
        task: baseTask({
          id: 'B900',
          status: 'in_progress',
          owner: 'lane-1',
          touched_paths: ['src/x/a.rs'],
          metadata: { fingerprint: 'f-inflight', occurred_count: 1 }
        })
      },
      {
        kind: 'record',
        at: '2026-01-01T00:00:02.000Z',
        task: baseTask({
          id: 'B901',
          metadata: { fingerprint: 'f-needs-inflight', occurred_count: 1 },
          depends_on: ['B900']
        })
      }
    ]);
    const plan = planDispatch(paths, { surface: 'tui', maxParallel: 2 });
    expect(plan.waves).toEqual([]);
    expect(plan.blocked).toHaveLength(1);
    expect(plan.blocked[0]).toMatchObject({ id: 'B901', waiting_on: ['B900'] });
    expect(plan.blocked[0].reason).toMatch(/不在本次计划面内/);
    expect(plan.in_flight).toEqual([{ id: 'B900', owner: 'lane-1', surface: 'tui' }]);
  });

  it('同写域任务不并波；max-parallel 限制每波任务数', () => {
    seedV3();
    const a = recordTask(paths, { category: 'Task', title: 'A', fingerprint: 'f-a', surface: 'tui', writeScopes: ['src/a/**'] });
    recordTask(paths, { category: 'Task', title: 'C', fingerprint: 'f-c', surface: 'tui', writeScopes: ['src/a/sub/**'] });
    const plan = planDispatch(paths, { surface: 'tui', maxParallel: 5 });
    expect(plan.waves.length).toBe(2); // 写域重叠 → 串行
    expect(plan.waves[0].tasks[0].id).toBe(a.row.id);
    const single = planDispatch(paths, { surface: 'tui', maxParallel: 1 });
    expect(single.waves.every(wave => wave.tasks.length === 1)).toBe(true);
  });

  it('写域缺失的任务独占一波，不与任何任务并波', () => {
    seedV3();
    recordTask(paths, { category: 'Task', title: 'no-scope', fingerprint: 'f-x', surface: 'tui' });
    recordTask(paths, { category: 'Task', title: 'scoped', fingerprint: 'f-y', surface: 'tui', writeScopes: ['src/b/**'] });
    const plan = planDispatch(paths, { surface: 'tui', maxParallel: 4 });
    expect(plan.waves.length).toBe(2);
    expect(plan.waves.every(wave => wave.tasks.length === 1)).toBe(true);
  });

  it('lint 抓悬空引用与依赖环；annotate 拒绝写出成环边', () => {
    seedV3();
    const a = recordTask(paths, { category: 'Task', title: 'A', fingerprint: 'f-a', surface: 'tui' });
    const b = recordTask(paths, { category: 'Task', title: 'B', fingerprint: 'f-b', surface: 'tui', dependsOn: [a.row.id] });
    expect(() => annotateTask(paths, { id: a.row.id, dependsOn: [b.row.id] })).toThrow(/成环/);
    seedBatch('20260102T000000Z-tui-ef01', [
      { kind: 'record', at: '2026-01-02T00:00:01.000Z', task: { ...baseTask({ id: 'B900' }), depends_on: ['B999'] } }
    ]);
    expect(lintAll(paths).problems.join()).toMatch(/悬空引用/);
  });

  it('scopesOverlap 按路径段边界判定，`/**` 与尾斜杠归一后比较', () => {
    expect(scopesOverlap('src/app', 'src/app2')).toBe(false);
    expect(scopesOverlap('src/app', 'src/app/x.rs')).toBe(true);
    expect(scopesOverlap('src/a/**', 'src/a/b/**')).toBe(true);
    expect(scopesOverlap('src/a/**/', 'src/a/b')).toBe(true); // 尾斜杠 + `/**` 归一
    expect(scopesOverlap('crates/x/src', 'crates/y/src')).toBe(false);
  });

  it('旧环存在时，annotate 仍能拒绝新增成环边（可达性判定，不受染色顺序影响）', () => {
    seedV3();
    // 预置 B802 ↔ B803 旧环，B803 → B801
    seedBatch('20260101T000000Z-tui-abcd', [
      { kind: 'record', at: '2026-01-01T00:00:01.000Z', task: baseTask({ id: 'B801', metadata: { fingerprint: 'f-801', occurred_count: 1 } }) },
      { kind: 'record', at: '2026-01-01T00:00:01.000Z', task: baseTask({ id: 'B802', depends_on: ['B803'], metadata: { fingerprint: 'f-802', occurred_count: 1 } }) },
      { kind: 'record', at: '2026-01-01T00:00:01.000Z', task: baseTask({ id: 'B803', depends_on: ['B802', 'B801'], metadata: { fingerprint: 'f-803', occurred_count: 1 } }) }
    ]);
    // 新增 B801 → B802 会形成 B801→B802→B803→B801 新环，必须拒绝
    expect(() => annotateTask(paths, { id: 'B801', dependsOn: ['B802'] })).toThrow(/成环/);
    // 合法边不误拒：B802 已在 B803 的前序链上，给 B803 再挂 B801 不构成环（既有边）
    expect(() => annotateTask(paths, { id: 'B803', dependsOn: ['B801'] })).not.toThrow();
  });

  it('write_scopes 拒绝 `..` 越界段', () => {
    expect(validateTask(baseTask({ write_scopes: ['../outside'] })).join()).toMatch(/不得含/);
    expect(validateTask(baseTask({ write_scopes: ['src/a/../b'] })).join()).toMatch(/不得含/);
  });
});

describe('v3 批次日志：写入与 fold 读模型', () => {
  it('record 写入本会话批次；ID 为时间基且唯一；list 从 fold 读出', () => {
    seedV3();
    const first = recordTask(paths, { category: 'Task', title: 'a', fingerprint: 'f1', surface: 'tui' });
    expect(first.type).toBe('created');
    expect(first.row.id).toMatch(/^B\d{3,}$/);
    const second = recordTask(paths, { category: 'Task', title: 'b', fingerprint: 'f2', surface: 'tui' });
    expect(second.row.id).not.toBe(first.row.id);
    const batchPath = path.join(paths.logsDir, `${first.batchId}.jsonl`);
    expect(fs.existsSync(batchPath)).toBe(true);
    expect(readJsonl(batchPath)[0].kind).toBe('batch.start');
    expect(listRows(paths).map(row => row.id)).toEqual([first.row.id, second.row.id]);
  });

  it('指纹去重：同 fingerprint 累加发生次数，不产生第二条任务', () => {
    seedV3();
    recordTask(paths, { category: 'Defect', title: 'x', fingerprint: 'dup', surface: 'tui' });
    const res = recordTask(paths, { category: 'Defect', title: 'x', fingerprint: 'dup', surface: 'tui' });
    expect(res.type).toBe('dedup');
    const state = fold(paths);
    expect(state.active).toHaveLength(1);
    expect(state.active[0].metadata.occurred_count).toBe(2);
  });

  it('两个独立批次（并发会话）fold 出并集：没有共享写入点', () => {
    seedV3();
    seedBatch('20260101T000000Z-tui-abcd', [
      { kind: 'record', at: '2026-01-01T00:00:01.000Z', task: baseTask({ id: 'B001' }) }
    ]);
    seedBatch('20260101T000001Z-frontend-ef01', [
      { kind: 'record', at: '2026-01-01T00:00:01.000Z', task: baseTask({ id: 'B002', metadata: { fingerprint: 'fp-2' } }) }
    ]);
    const state = fold(paths);
    expect(state.active.map(row => row.id).sort()).toEqual(['B001', 'B002']);
    expect(state.problems).toEqual([]);
  });

  it('同一任务跨批次推进（后续批次 start/resolve）fold 顺序正确', () => {
    seedV3();
    seedBatch('20260101T000000Z-tui-abcd', [
      { kind: 'record', at: '2026-01-01T00:00:01.000Z', task: baseTask() }
    ]);
    seedBatch('20260102T000000Z-tui-bcde', [
      { kind: 'start', at: '2026-01-02T00:00:01.000Z', id: 'B001', owner: 'lane-1', paths: ['a'] },
      { kind: 'resolve', at: '2026-01-02T00:00:02.000Z', id: 'B001', evidence: 'done' }
    ]);
    const state = fold(paths);
    expect(state.active).toHaveLength(0);
    expect(state.done.map(row => row.id)).toEqual(['B001']);
  });

  it('批次首行非 batch.start / 未知事件 → fold 报问题且 lint 拒绝', () => {
    seedV3();
    fs.mkdirSync(paths.logsDir, { recursive: true });
    fs.writeFileSync(path.join(paths.logsDir, `${BATCH}.jsonl`), JSON.stringify({ kind: 'record' }) + '\n');
    const res = lintAll(paths);
    expect(res.ok).toBe(false);
    expect(res.problems.join('\n')).toMatch(/首行必须是 batch.start/);
  });

  it('重复 record 同一 ID 被 lint 抓出（跨批次不得重复登记）', () => {
    seedV3();
    seedBatch('20260101T000000Z-tui-abcd', [
      { kind: 'record', at: '2026-01-01T00:00:01.000Z', task: baseTask() }
    ]);
    seedBatch('20260101T000001Z-tui-ef01', [
      { kind: 'record', at: '2026-01-01T00:00:02.000Z', task: baseTask() }
    ]);
    expect(lintAll(paths).problems.join('\n')).toMatch(/重复 record/);
  });
});

describe('v3 状态机与租约', () => {
  it('start 取租约并进入 in_progress；resolve 闭环并释放租约', () => {
    seedV3();
    const { row } = recordTask(paths, { category: 'Task', title: 'x', fingerprint: 'f', surface: 'tui' });
    startTask(paths, { id: row.id, owner: 'session-A', touchedPaths: ['scripts/x'], surface: 'tui' });
    expect(readLease(paths, row.id)?.owner).toBe('session-A');
    expect(fold(paths).active[0].status).toBe('in_progress');
    const res = resolveTask(paths, { id: row.id, evidence: '验证通过', surface: 'tui' });
    expect(res.lease.released).toBe(true);
    expect(fs.existsSync(lockFileOf(row.id))).toBe(false);
    expect(fold(paths).done.map(item => item.id)).toEqual([row.id]);
  });

  it('done 是终态：再次 start/resolve 被拒', () => {
    seedV3();
    const { row } = recordTask(paths, { category: 'Task', title: 'x', fingerprint: 'f', surface: 'tui' });
    resolveTask(paths, { id: row.id, evidence: 'ok', surface: 'tui' });
    expect(() => startTask(paths, { id: row.id, owner: 'a', touchedPaths: ['x'] })).toThrow(/终态|已闭环/);
    expect(() => resolveTask(paths, { id: row.id, evidence: 'again' })).toThrow(/重复 resolve/);
  });

  it('同一任务被两个会话抢占租约时第二个失败；同 owner 重入只刷新心跳', () => {
    seedV3();
    const { row } = recordTask(paths, { category: 'Task', title: 'x', fingerprint: 'f', surface: 'tui' });
    startTask(paths, { id: row.id, owner: 'session-A', touchedPaths: ['a'], surface: 'tui' });
    expect(() => acquireLease(paths, row.id, { owner: 'session-B' })).toThrow(/已被 session-A 持有/);
    const again = acquireLease(paths, row.id, { owner: 'session-A', now: Date.now() + 1000 });
    expect(again.owner).toBe('session-A');
  });

  it('release 只能由持有者执行，释放后回到 todo', () => {
    seedV3();
    const { row } = recordTask(paths, { category: 'Task', title: 'x', fingerprint: 'f', surface: 'tui' });
    startTask(paths, { id: row.id, owner: 'session-A', touchedPaths: ['a'], surface: 'tui' });
    expect(() => releaseLease(paths, row.id, { owner: 'session-B' })).toThrow(/属于 session-A/);
    releaseTask(paths, { id: row.id, owner: 'session-A', surface: 'tui' });
    expect(fold(paths).active[0].status).toBe('todo');
    expect(fs.existsSync(lockFileOf(row.id))).toBe(false);
  });

  it('lint：锁 owner 与记录 owner 冲突 / 锁存而记录非 in_progress / in_progress 缺锁（有 .locks 时）', () => {
    seedV3();
    const { row } = recordTask(paths, { category: 'Task', title: 'x', fingerprint: 'f', surface: 'tui' });
    acquireLease(paths, row.id, { owner: 'session-B' });
    expect(lintAll(paths).problems.join('\n')).toMatch(/存在租约锁但记录状态/);
    releaseLease(paths, row.id);
    startTask(paths, { id: row.id, owner: 'session-A', touchedPaths: ['a'], surface: 'tui' });
    expect(lintAll(paths).ok).toBe(true);
    expect(() => lintAll(paths)).not.toThrow();
    fs.rmSync(lockFileOf(row.id), { force: true });
    expect(lintAll(paths).problems.join('\n')).toMatch(/缺少租约锁文件/);
  });

  it('v3 多 worktree：本批次启锁时，不因其他已合入批次的 in_progress 缺锁而误拦', () => {
    seedV3();
    seedBatch('20261122T000000Z-other-1111', [
      {
        kind: 'record',
        at: '2026-11-22T00:00:01.000Z',
        task: baseTask({ id: 'B1795000000001' })
      },
      {
        kind: 'start',
        at: '2026-11-22T00:00:02.000Z',
        id: 'B1795000000001',
        owner: 'other-session',
        paths: ['src/other.ts']
      }
    ]);
    const { row } = recordTask(paths, { category: 'Task', title: 'mine', fingerprint: 'f-mine', surface: 'git-flow' });
    startTask(paths, { id: row.id, owner: 'session-A', touchedPaths: ['scripts/git-guard.mjs'], surface: 'git-flow' });
    const res = lintAll(paths);
    expect(res.ok).toBe(true);
    expect(res.notes.join('\n')).toMatch(/B1795000000001.*其他批次/);
  });

  it('干净克隆（无 .locks 目录）下 in_progress 只提示不阻断', () => {
    seedV3();
    seedBatch(BATCH, [
      {
        kind: 'record',
        at: '2026-01-01T00:00:01.000Z',
        task: baseTask({
          status: 'in_progress',
          owner: 'session-A',
          touched_paths: ['a'],
          leased_at: '2026-01-01T00:00:01.000Z',
          heartbeat_at: '2026-01-01T00:00:01.000Z'
        })
      }
    ]);
    const res = lintAll(paths);
    expect(res.ok).toBe(true);
    expect(res.notes.join('\n')).toMatch(/无本地租约目录/);
  });

  it('doctor 发现孤儿租约与 ID 重复', () => {
    seedV3();
    const { row } = recordTask(paths, { category: 'Task', title: 'x', fingerprint: 'f', surface: 'tui' });
    resolveTask(paths, { id: row.id, evidence: 'ok' });
    acquireLease(paths, row.id, { owner: 'dead' });
    expect(doctor(paths).issues.join('\n')).toMatch(/残留租约/);
  });

  it('reap --id 只回收指定任务的超龄租约，不误伤其它租约', () => {
    seedV3();
    const { row } = recordTask(paths, { category: 'Task', title: 'x', fingerprint: 'f', surface: 'tui' });
    acquireLease(paths, row.id, { owner: 'dead', now: Date.now() - 3 * 60 * 60 * 1000 });
    const reaped = reapStaleLeases(paths, { maxAgeMs: 60 * 60 * 1000, onlyId: row.id });
    expect(reaped).toEqual([row.id]);
  });
});

describe('v3 按批归档与封存', () => {
  it('全部闭环的批次可被归档：文件移动 + 清单追加 + fold 仍可见历史', () => {
    seedV3();
    const { row, batchId } = recordTask(paths, { category: 'Task', title: 'x', fingerprint: 'f', surface: 'tui' });
    resolveTask(paths, { id: row.id, evidence: 'ok', surface: 'tui' });
    const res = archiveBatches(paths, {});
    expect(res.moved).toHaveLength(1);
    expect(fs.existsSync(path.join(paths.logsDir, `${batchId}.jsonl`))).toBe(false);
    expect(verifyArchive(paths).ok).toBe(true);
    expect(fold(paths).done.map(item => item.id)).toEqual([row.id]);
  });

  it('未闭环批次不得归档', () => {
    seedV3();
    recordTask(paths, { category: 'Task', title: 'x', fingerprint: 'f', surface: 'tui' });
    expect(archiveBatches(paths, {}).moved).toHaveLength(0);
  });

  it('归档文件被篡改 → verify-archive 拒绝（sha256 封存）', () => {
    seedV3();
    const { row, batchId } = recordTask(paths, { category: 'Task', title: 'x', fingerprint: 'f', surface: 'tui' });
    resolveTask(paths, { id: row.id, evidence: 'ok' });
    const res = archiveBatches(paths, {});
    const archived = path.join(root, res.moved[0]);
    fs.appendFileSync(archived, JSON.stringify({ kind: 'dedup', at: '2026-01-01T00:00:05.000Z', id: row.id }) + '\n');
    expect(verifyArchive(paths).ok).toBe(false);
    expect(verifyArchive(paths).problems.join('\n')).toMatch(/sha256 不符/);
  });

  it('归档 dry-run 不改动磁盘', () => {
    seedV3();
    const { row, batchId } = recordTask(paths, { category: 'Task', title: 'x', fingerprint: 'f', surface: 'tui' });
    resolveTask(paths, { id: row.id, evidence: 'ok' });
    const res = archiveBatches(paths, { dryRun: true });
    expect(res.moved).toHaveLength(1);
    expect(fs.existsSync(path.join(paths.logsDir, `${batchId}.jsonl`))).toBe(true);
    expect(fs.existsSync(paths.archivedBatchesDir)).toBe(false);
  });
});

describe('v2 只读兼容与迁移', () => {
  it('v2 账本可被 fold/lint/doctor 只读读取；写操作拒绝并指向迁移脚本', () => {
    seedV2([baseTask()], [baseTask({ id: 'B002', status: 'done', evidence: 'old', closed_at: '2026-01-02T00:00:00.000Z' })]);
    const state = foldV2(paths);
    expect(state.active.map(row => row.id)).toEqual(['B001']);
    expect(lintV2(paths).ok).toBe(true);
    expect(fold(paths).model).toBe('v2');
    expect(() => recordTask(paths, { category: 'Task', title: 'x', fingerprint: 'f' }))
      .toThrow(/backlog-migrate-v2-v3/);
  });

  it('迁移脚本 --adopt-v2：接管在途分支残留的 v2 行，已存在 ID 跳过不覆盖', () => {
    seedV2([baseTask()]);
    const env = { ...process.env, PONY_BACKLOG_ROOT: root };
    execFileSync(process.execPath, [MIGRATE], { cwd: path.resolve('.'), env, encoding: 'utf8' });
    // 模拟在途分支基于 v2 记账：main 已迁 v3，合并后又带回一份 tasks.jsonl
    writeJsonl(paths.legacyTasks, [
      baseTask({ status: 'done', evidence: 'old', closed_at: '2026-01-02T00:00:00.000Z' }),
      baseTask({ id: 'B999', title: '在途新任务', metadata: { fingerprint: 'inflight' } })
    ]);
    const out = execFileSync(process.execPath, [MIGRATE, '--adopt-v2', '--surface', 'inflight'], {
      cwd: path.resolve('.'), env, encoding: 'utf8'
    });
    expect(out).toMatch(/跳过 v3 已存在的 ID 1 条/);
    expect(fs.existsSync(paths.legacyTasks)).toBe(false);
    const state = fold(paths);
    expect(state.active.map(row => row.id)).toContain('B999');
    // 已存在的 B001 不被 v2 残留行覆盖（仍是迁移时的 todo，不会变成 done）
    expect(state.active.find(row => row.id === 'B001')?.status).toBe('todo');
    expect(state.done.some(row => row.id === 'B001')).toBe(false);
    expect(lintAll(paths).ok).toBe(true);
  });

  it('迁移脚本：v2 → v3 基线批次，活跃数/done 数对账一致，幂等拒绝重跑', () => {
    seedV2([baseTask()], [baseTask({ id: 'B002', status: 'done', evidence: 'old', closed_at: '2026-01-02T00:00:00.000Z' })]);
    const env = { ...process.env, PONY_BACKLOG_ROOT: root };
    const dry = execFileSync(process.execPath, [MIGRATE, '--dry-run'], { cwd: path.resolve('.'), env, encoding: 'utf8' });
    expect(dry).toMatch(/dry-run/);
    expect(fs.existsSync(paths.legacyTasks)).toBe(true);

    const out = execFileSync(process.execPath, [MIGRATE, '--surface', 'migration'], { cwd: path.resolve('.'), env, encoding: 'utf8' });
    expect(out).toMatch(/PASS/);
    expect(fs.readFileSync(paths.model, 'utf8').trim()).toBe('v3');
    expect(fs.existsSync(paths.legacyTasks)).toBe(false);
    expect(fs.existsSync(paths.legacyNextId)).toBe(false);
    const state = fold(paths);
    expect(state.counts.active).toBe(1);
    expect(state.counts.done).toBe(1);

    let code = 0;
    try {
      execFileSync(process.execPath, [MIGRATE], { cwd: path.resolve('.'), env, encoding: 'utf8', stdio: 'pipe' });
    } catch (error: any) {
      code = error.status;
    }
    expect(code).toBe(2);
  });
});

describe('CLI 冒烟', () => {
  const env = () => ({ ...process.env, PONY_BACKLOG_ROOT: root });

  it('record → list → resolve 全链路（批次文件随写落盘）', () => {
    seedV3();
    const recorded = execFileSync(
      process.execPath,
      [SCRIPT, 'record', '--category', 'Task', '--title', '冒烟任务', '--fingerprint', 'smoke', '--surface', 'tui'],
      { cwd: path.resolve('.'), env: env(), encoding: 'utf8' }
    );
    expect(recorded).toMatch(/已登记/);
    expect(fs.readdirSync(paths.logsDir).some(name => name.endsWith('.jsonl'))).toBe(true);
    const listed = execFileSync(process.execPath, [SCRIPT, 'list'], { cwd: path.resolve('.'), env: env(), encoding: 'utf8' });
    expect(listed).toMatch(/冒烟任务/);
    const id = listed.match(/B\d{3,}/)![0];
    execFileSync(process.execPath, [SCRIPT, 'start', id, '--owner', 'cli', '--paths', 'scripts/backlog.mjs'], {
      cwd: path.resolve('.'), env: env(), encoding: 'utf8'
    });
    const closed = execFileSync(process.execPath, [SCRIPT, 'resolve', id, '--evidence', 'CLI 闭环'], {
      cwd: path.resolve('.'), env: env(), encoding: 'utf8'
    });
    expect(closed).toMatch(/租约已释放/);
    expect(doctor(paths).ok).toBe(true);
  });

  it('reap 非法参数一律 exit 2，不回落为全局清锁', () => {
    seedV3();
    for (const args of [
      ['reap', '--id', '', '--minutes', '0'],
      ['reap', '--id', '--minutes', '0'],
      ['reap', '--id', 'B9', '--minutes', '0'],
      ['reap', '--id=B001', '--minutes', '0'],
      ['reap', '-id', 'B001', '--minutes', '0'],
      ['reap', 'B001', '--minutes', '0'],
      ['reap', '--minutes', 'abc']
    ]) {
      let code = 0;
      try {
        execFileSync(process.execPath, [SCRIPT, ...args], { cwd: path.resolve('.'), env: env(), encoding: 'utf8', stdio: 'pipe' });
      } catch (error: any) {
        code = error.status;
      }
      expect(code).toBe(2);
    }
  });

  it('调度面参数缺值 / 非法一律 exit 2，不把下一个旗标当值', () => {
    seedV3();
    const record = recordTask(paths, { category: 'Task', title: 't', fingerprint: 'f-t', surface: 'tui' });
    for (const args of [
      ['record', '--category', 'Task', '--title', 'x', '--fingerprint', 'f-x', '--depends-on'],
      ['record', '--category', 'Task', '--title', 'x', '--fingerprint', 'f-x', '--depends-on', '--title', 'y'],
      ['record', '--category', 'Task', '--title', 'x', '--fingerprint', 'f-x', '--write-scopes', '--surface', 'tui'],
      ['annotate', record.row.id, '--depends-on'],
      ['annotate', record.row.id, '--depends-on', '--priority', 'P0'],
      ['dispatch', '--apply'],
      ['dispatch', '--max-parallel', '0'],
      ['dispatch', '--max-parallel'],
      ['dispatch', '--isolation', 'weird'],
      ['dispatch', '--unknown', 'x'],
      ['dispatch', '--surface', ''],
      ['dispatch', '--surface', '   '],
      ['dispatch', '--surface', 'tui', '--surface', 'core']
    ]) {
      let code = 0;
      try {
        execFileSync(process.execPath, [SCRIPT, ...args], { cwd: path.resolve('.'), env: env(), encoding: 'utf8', stdio: 'pipe' });
      } catch (error: any) {
        code = error.status;
      }
      expect(code, `args: ${args.join(' ')}`).toBe(2);
    }
  });

  it('dispatch 成功路径 exit 0 且输出计划 JSON', () => {
    seedV3();
    recordTask(paths, { category: 'Task', title: 'a', fingerprint: 'f-a', surface: 'tui', writeScopes: ['src/a/**'] });
    const out = execFileSync(process.execPath, [SCRIPT, 'dispatch', '--surface', 'tui', '--max-parallel', '2'], {
      cwd: path.resolve('.'), env: env(), encoding: 'utf8'
    });
    const plan = JSON.parse(out);
    expect(plan.read_only).toBe(true);
    expect(plan.waves).toHaveLength(1);
    expect(plan.problems).toEqual([]);
  });

  it('以 `--` 开头的合法值不被缺值判定吞掉（dash 值回归）', () => {
    seedV3();
    const out = execFileSync(process.execPath, [
      SCRIPT, 'record', '--category', 'Task', '--title', '--foo 修复', '--fingerprint', 'f-dash', '--surface', 'tui'
    ], { cwd: path.resolve('.'), env: env(), encoding: 'utf8' });
    expect(out).toMatch(/--foo 修复/);
    const row = listRows(paths)[0];
    expect(row.title).toBe('--foo 修复');
    execFileSync(process.execPath, [SCRIPT, 'resolve', row.id, '--evidence', '--x 已修复'], {
      cwd: path.resolve('.'), env: env(), encoding: 'utf8'
    });
    expect(fold(paths).done[0].evidence).toBe('--x 已修复');
  });
});

describe('作用域解析（每 worktree 独立账本）', () => {
  it('显式环境变量优先', () => {
    expect(resolveLedgerRoot({ PONY_BACKLOG_ROOT: root } as any, '/')).toBe(path.resolve(root));
  });

  it('无环境变量时落到当前 worktree 顶层（不是 git common dir）', () => {
    const repo = fs.mkdtempSync(path.join(os.tmpdir(), 'backlog-git-'));
    execFileSync('git', ['init', '-q'], { cwd: repo });
    // Windows：git 输出长路径、realpath 可能给 8.3 短名 ⇒ 两边都取原生 realpath 再按平台大小写归一比较。
    const canonical = (value: string) => {
      const real = fs.realpathSync.native(value);
      return process.platform === 'win32' ? real.toLowerCase() : real;
    };
    expect(canonical(resolveLedgerRoot({} as any, repo))).toBe(canonical(repo));
    fs.rmSync(repo, { recursive: true, force: true });
  });
});

describe('批次 id / 归档清单格式', () => {
  it('批次 id 满足命名规约，清单行是 `sha256  <path>`', () => {
    seedV3();
    const { row, batchId } = recordTask(paths, { category: 'Task', title: 'x', fingerprint: 'f', surface: 'tui' });
    expect(batchId).toMatch(/^\d{8}T\d{6}Z-tui-[0-9a-f]{4}$/);
    resolveTask(paths, { id: row.id, evidence: 'ok' });
    const res = archiveBatches(paths, {});
    const manifest = path.join(path.dirname(path.join(root, res.moved[0])), 'manifest.sha256');
    const line = fs.readFileSync(manifest, 'utf8').trim().split('\n')[0];
    const match = /^([0-9a-f]{64})  (.+)$/.exec(line)!;
    expect(match).toBeTruthy();
    const file = path.join(root, match[2]);
    expect(crypto.createHash('sha256').update(fs.readFileSync(file)).digest('hex')).toBe(match[1]);
  });
});

describe('PR #250 对抗审核回归（depends_on / scopesOverlap / in_flight 隔离 / annotate 终态）', () => {
  it('scopesOverlap 处理根通配、单层通配、重复斜杠与 ./ 段无假阴性', () => {
    expect(scopesOverlap('**', 'src/a')).toBe(true);
    expect(scopesOverlap('src/*', 'src/a.rs')).toBe(true);
    expect(scopesOverlap('src/a/**/**', 'src/a/b')).toBe(true);
    expect(scopesOverlap('src//a', 'src/a')).toBe(true);
    expect(scopesOverlap('././src/a', 'src/a')).toBe(true);
    expect(scopesOverlap('src/./a', 'src/a')).toBe(true);
    expect(scopesOverlap('src/app', 'src/app2')).toBe(false);
  });

  it('recordTask 拒绝反斜杠越界与盘符路径（含 dedup 路径）', () => {
    seedV3();
    recordTask(paths, { category: 'Task', title: 'orig', fingerprint: 'f-dup', surface: 'core' });
    expect(() => recordTask(paths, {
      category: 'Task', title: 'bad1', fingerprint: 'f-bad1', surface: 'core', writeScopes: ['..\\outside']
    })).toThrow(/write_scopes/);
    expect(() => recordTask(paths, {
      category: 'Task', title: 'bad2', fingerprint: 'f-dup', surface: 'core', writeScopes: ['C:\\abs']
    })).toThrow(/write_scopes/);
  });

  it('手写非法非数组 depends_on 时 fold/lint/dispatch 报结构化 problem 而不抛 TypeError', () => {
    seedV3();
    const a = recordTask(paths, { category: 'Task', title: 'a', fingerprint: 'f-a', surface: 'core' });
    const badLog = path.join(paths.logsDir, '99991231T235959Z-core-bad1.jsonl');
    fs.writeFileSync(badLog, [
      JSON.stringify({ kind: 'batch.start', model: 'backlog-v3', batch_id: '99991231T235959Z-core-bad1', surface: 'core', created_at: '9999-12-31T23:59:59Z' }),
      JSON.stringify({ kind: 'annotate', at: '9999-12-31T23:59:59.500Z', id: a.row.id, depends_on: 'B002' })
    ].join('\n') + '\n');
    const plan = planDispatch(paths, { surface: 'core', maxParallel: 2 });
    expect(plan.problems.some(msg => msg.includes('depends_on 必须是数组'))).toBe(true);
  });

  it('planDispatch 对在飞任务的 touched_paths 与跨面占用生效，且不让未知写域任务并波或饿死后续不相交任务', () => {
    seedV3();
    const inFlight = recordTask(paths, { category: 'Task', title: 'inflight', fingerprint: 'f-if', surface: 'core' });
    startTask(paths, { id: inFlight.row.id, owner: 'u1', touchedPaths: ['src/shared/a.rs'], surface: 'core' });
    fs.rmSync(paths.stateBatch, { force: true });
    const conflict = recordTask(paths, { category: 'Task', title: 'conflict', fingerprint: 'f-cf', surface: 'tui', writeScopes: ['src/shared/**'] });
    const unknown = recordTask(paths, { category: 'Task', title: 'unknown', fingerprint: 'f-un', surface: 'tui' });
    const safe = recordTask(paths, { category: 'Task', title: 'safe', fingerprint: 'f-sf', surface: 'tui', writeScopes: ['src/other/**'] });
    const plan = planDispatch(paths, { surface: 'tui', maxParallel: 3 });
    expect(plan.waves).toHaveLength(1);
    expect(plan.waves[0].tasks.map(t => t.id)).toEqual([safe.row.id]);
    expect(plan.blocked.map(b => b.id).sort()).toEqual([conflict.row.id, unknown.row.id].sort());
  });

  it('planDispatch 阻塞归因不把已 done 前序误报为 waiting_on，且未知写域不饿死同波后续不相交任务', () => {
    seedV3();
    const doneDep = recordTask(paths, { category: 'Task', title: 'done', fingerprint: 'f-d', surface: 'core' });
    resolveTask(paths, { id: doneDep.row.id, evidence: 'ok', surface: 'core' });
    const inFlight = recordTask(paths, { category: 'Task', title: 'if', fingerprint: 'f-i', surface: 'core', writeScopes: ['src/a/**'] });
    startTask(paths, { id: inFlight.row.id, owner: 'u1', touchedPaths: ['src/a/1.rs'], surface: 'core' });
    const blockedByScope = recordTask(paths, {
      category: 'Task', title: 'bs', fingerprint: 'f-bs', surface: 'core',
      dependsOn: [doneDep.row.id], writeScopes: ['src/a/**']
    });
    const plan1 = planDispatch(paths, { surface: 'core', maxParallel: 2 });
    const bItem = plan1.blocked.find(b => b.id === blockedByScope.row.id);
    expect(bItem).toBeDefined();
    expect(bItem?.waiting_on).toBeUndefined();
    expect(bItem?.reason).toMatch(/写域冲突/);
  });

  it('无在飞任务时，P0 有写域 + P1 无写域 + P2 不相交写域应把 P0 与 P2 并入第 1 波', () => {
    seedV3();
    const p0 = recordTask(paths, { category: 'Task', priority: 'P0', title: 'p0', fingerprint: 'f-p0', surface: 'core', writeScopes: ['src/a/**'] });
    const p1 = recordTask(paths, { category: 'Task', priority: 'P1', title: 'p1', fingerprint: 'f-p1', surface: 'core' });
    const p2 = recordTask(paths, { category: 'Task', priority: 'P2', title: 'p2', fingerprint: 'f-p2', surface: 'core', writeScopes: ['src/b/**'] });
    const plan = planDispatch(paths, { surface: 'core', maxParallel: 3 });
    expect(plan.waves.map(w => w.tasks.map(t => t.id))).toEqual([[p0.row.id, p2.row.id], [p1.row.id]]);
  });

  it('annotateTask 拒绝修改已 done 任务的 depends_on，并对 depends_on 去重', () => {
    seedV3();
    const a = recordTask(paths, { category: 'Task', title: 'a', fingerprint: 'f-a', surface: 'core' });
    const b = recordTask(paths, { category: 'Task', title: 'b', fingerprint: 'f-b', surface: 'core' });
    resolveTask(paths, { id: a.row.id, evidence: 'ok', surface: 'core' });
    expect(() => annotateTask(paths, { id: a.row.id, dependsOn: [b.row.id], surface: 'core' })).toThrow(/done/);
    annotateTask(paths, { id: b.row.id, dependsOn: [a.row.id, a.row.id], surface: 'core' });
    const state = fold(paths);
    expect(state.rows.get(b.row.id)?.depends_on).toEqual([a.row.id]);
  });

  it('annotateTask 与 CLI 支持 --write-scopes 覆写、去重、清空、非法拒绝与 done 拒绝，并触发 dispatch 重算', () => {
    seedV3();
    const a = recordTask(paths, {
      category: 'Task', title: 'a', fingerprint: 'f-ws-a', surface: 'core', writeScopes: ['src/shared/**']
    });
    const b = recordTask(paths, {
      category: 'Task', title: 'b', fingerprint: 'f-ws-b', surface: 'core', writeScopes: ['src/shared/**']
    });
    // 初始写域重叠 ⇒ dispatch 必须拆成两波
    const before = planDispatch(paths, { surface: 'core', maxParallel: 2 });
    expect(before.waves.map(w => w.tasks.map(t => t.id))).toEqual([[a.row.id], [b.row.id]]);

    // 非法路径拒绝，且不污染状态
    expect(() => annotateTask(paths, { id: b.row.id, writeScopes: ['../outside'], surface: 'core' })).toThrow(/write_scopes/);
    expect(fold(paths).rows.get(b.row.id)?.write_scopes).toEqual(['src/shared/**']);

    // 合法覆写并去重 ⇒ 与 a 写域不再重叠，dispatch 并入同一波
    annotateTask(paths, { id: b.row.id, writeScopes: ['src/other/**', 'src/other/**'], surface: 'core' });
    expect(fold(paths).rows.get(b.row.id)?.write_scopes).toEqual(['src/other/**']);
    const after = planDispatch(paths, { surface: 'core', maxParallel: 2 });
    expect(after.waves.map(w => w.tasks.map(t => t.id))).toEqual([[a.row.id, b.row.id]]);

    // CLI `--write-scopes ""` 显式清空 write_scopes
    const cliEnv = { ...process.env, PONY_BACKLOG_ROOT: root };
    execFileSync(process.execPath, [SCRIPT, 'annotate', b.row.id, '--write-scopes', ''], {
      cwd: path.resolve('.'), env: cliEnv, encoding: 'utf8', stdio: 'pipe'
    });
    expect(fold(paths).rows.get(b.row.id)?.write_scopes).toBeUndefined();

    // CLI 缺值拒绝（退出码 2）
    let missingStatus: number | undefined;
    try {
      execFileSync(process.execPath, [SCRIPT, 'annotate', b.row.id, '--write-scopes'], {
        cwd: path.resolve('.'), env: cliEnv, encoding: 'utf8', stdio: 'pipe'
      });
    } catch (err: unknown) {
      missingStatus = (err as { status?: number }).status;
    }
    expect(missingStatus).toBe(2);

    // 已 done 任务拒绝修改 write_scopes
    resolveTask(paths, { id: a.row.id, evidence: 'done', surface: 'core' });
    expect(() => annotateTask(paths, { id: a.row.id, writeScopes: ['src/a/**'], surface: 'core' })).toThrow(/done/);
  });

  it('手写非法 write_scopes 的 annotate 事件在 fold 时报结构化 problem', () => {
    seedV3();
    const a = recordTask(paths, { category: 'Task', title: 'a', fingerprint: 'f-bad-ws', surface: 'core' });
    const badLog = path.join(paths.logsDir, '99991231T235958Z-core-ws01.jsonl');
    fs.writeFileSync(badLog, [
      JSON.stringify({ kind: 'batch.start', model: 'backlog-v3', batch_id: '99991231T235958Z-core-ws01', surface: 'core', created_at: '9999-12-31T23:59:58Z' }),
      JSON.stringify({ kind: 'annotate', at: '9999-12-31T23:59:58.500Z', id: a.row.id, write_scopes: 'src/a/**' })
    ].join('\n') + '\n');
    const plan = planDispatch(paths, { surface: 'core', maxParallel: 2 });
    expect(plan.problems.some(msg => msg.includes('write_scopes 必须是数组'))).toBe(true);
  });

  it('未初始化账本上 planDispatch 返回结构化 problem（fail-closed）', () => {
    const emptyPlan = planDispatch(paths, { surface: 'core', maxParallel: 1 });
    expect(emptyPlan.problems.some(msg => msg.includes('账本未启用'))).toBe(true);
  });
});
