import { describe, expect, it, vi } from 'vitest';

import { COPY } from '../copy';
import type { HostResult, ProtocolError, RouteRule } from '../protocol';
import { createRuleController, type RuleTransport } from '../rule-controller';

const rule = (host = 'example.com', action: RouteRule['action'] = 'proxy'): RouteRule => ({
  host,
  action,
});

function ok(result: unknown): HostResult {
  return { ok: true, result };
}

function fail(code: string, message = ''): HostResult {
  return { ok: false, error: { code, message } };
}

interface PendingCall {
  kind: string;
  fields: Record<string, unknown>;
  resolve: (result: HostResult) => void;
}

function fakeTransport() {
  const calls: Array<{ kind: string; fields: Record<string, unknown> }> = [];
  const pending: PendingCall[] = [];
  const transport: RuleTransport = {
    sendRequest: vi.fn((kind, fields = {}) => {
      calls.push({ kind, fields });
      return new Promise<HostResult>((resolve) => {
        pending.push({ kind, fields, resolve });
      });
    }),
  };
  return { transport, calls, pending };
}

describe('规则控制器：加载与同步', () => {
  it('applySnapshot 载入规则与 revision，忽略较旧版本，保留 lookup 刷新', async () => {
    const { transport, calls, pending } = fakeTransport();
    const controller = createRuleController({ transport });

    controller.applySnapshot(
      { routes: [rule('a.com', 'direct'), rule('b.com', 'cf')] },
      3,
    );
    expect(controller.loaded.value).toBe(true);
    expect(controller.revision.value).toBe(3);
    expect(controller.rules.value.map((r) => r.host)).toEqual(['a.com', 'b.com']);

    controller.applySnapshot({ routes: [rule('old.com')] }, 2);
    expect(controller.revision.value).toBe(3);
    expect(controller.rules.value[0]?.host).toBe('a.com');

    controller.applySnapshot({ routes: [rule('new.com')] }, 4);
    expect(controller.rules.value[0]?.host).toBe('new.com');
    expect(calls).toHaveLength(0);

    controller.applySnapshot({ routes: [rule('x.com')] }, 5);
    controller.applySnapshot({ routes: [rule('y.com')] }, 5);
    expect(controller.rules.value[0]?.host).toBe('y.com');
    expect(pending).toHaveLength(0);

    controller.applySnapshot(undefined, 6);
    controller.applySnapshot({}, 6);
    expect(controller.rules.value[0]?.host).toBe('y.com');
  });

  it('lookupHost 发送 host/port，丢弃过期响应，清空查询', async () => {
    const { transport, calls, pending } = fakeTransport();
    const controller = createRuleController({ transport });
    controller.applySnapshot({ routes: [rule()] }, 1);

    const first = controller.lookupHost('a.com', 443);
    expect(controller.lookupLoading.value).toBe(true);
    const second = controller.lookupHost('b.com', 8443);
    expect(calls).toEqual([
      { kind: 'rule_lookup', fields: { host: 'a.com', port: 443 } },
      { kind: 'rule_lookup', fields: { host: 'b.com', port: 8443 } },
    ]);
    pending[0]!.resolve(ok({ rule: 0, action: 'direct', engine_running: true }));
    await first;
    expect(controller.lookup.value).toBeNull();
    pending[1]!.resolve(ok({ rule: 1, action: 'cf', engine_running: false }));
    await second;
    expect(controller.lookup.value).toEqual({ rule: 1, action: 'cf', engine_running: false });
    expect(controller.lookupLoading.value).toBe(false);

    controller.clearLookup();
    expect(controller.lookup.value).toBeNull();
    expect(controller.lookupLoading.value).toBe(false);
    expect(await controller.lookupHost('  ', 443)).toBeNull();
  });

  it('loadRules 刷新规则，失败时记录错误并通知', async () => {
    const notify = vi.fn();
    const { transport, calls, pending } = fakeTransport();
    const controller = createRuleController({ transport, notify });

    const load = controller.loadRules();
    expect(calls[0]).toEqual({ kind: 'get_rules', fields: {} });
    pending[0]!.resolve(ok({ rules: [rule('x.com', 'cf')], revision: 9 }));
    expect(await load).toBe(true);
    expect(controller.rules.value).toEqual([rule('x.com', 'cf')]);
    expect(controller.revision.value).toBe(9);
    expect(controller.loadError.value).toBeNull();

    const failedLoad = controller.loadRules();
    pending[1]!.resolve(fail('failed', '数据库只读'));
    expect(await failedLoad).toBe(false);
    expect(controller.loadError.value).toBe('数据库只读');
    expect(notify).toHaveBeenLastCalledWith('error', '数据库只读');

    const silentLoad = controller.loadRules(true);
    pending[2]!.resolve(fail('failed', '仍然失败'));
    expect(await silentLoad).toBe(false);
    expect(notify).toHaveBeenCalledTimes(1);

    const malformed = controller.loadRules(true);
    pending[3]!.resolve(ok({ rules: [], revision: 'bad' }));
    expect(await malformed).toBe(false);
    expect(controller.loadError.value).toBe(COPY.errors.actionFailed);
  });
});

describe('规则控制器：写操作', () => {
  it('add/update/delete/move/toggle 携带 base_revision，成功后更新并刷新查询', async () => {
    const { transport, calls, pending } = fakeTransport();
    const controller = createRuleController({ transport });
    controller.applySnapshot({ routes: [rule('a.com', 'proxy')] }, 5);
    controller.lookupHost('a.com', 443);
    pending.shift()!.resolve(ok({ rule: 0, action: 'proxy', engine_running: true }));
    await Promise.resolve();
    await Promise.resolve();
    expect(controller.lookup.value).not.toBeNull();

    const add = controller.addRule(rule('b.com', 'cf'), 0);
    expect(calls.at(-1)).toEqual({
      kind: 'rule_add',
      fields: { rule: rule('b.com', 'cf'), position: 0, base_revision: 5 },
    });
    pending.shift()!.resolve(
      ok({
        rules: [rule('b.com', 'cf'), rule('a.com', 'proxy')],
        outcome: { restarted: false, applied_live: true, revision: 6 },
      }),
    );
    expect(await add).toMatchObject({ ok: true });
    expect(controller.revision.value).toBe(6);
    expect(controller.rules.value).toHaveLength(2);
    // 成功后刷新查询。
    expect(calls.at(-1)?.kind).toBe('rule_lookup');
    pending.shift()!.resolve(ok({ rule: 0, action: 'cf', engine_running: true }));

    const update = controller.updateRule(0, rule('b.com', 'direct'));
    expect(calls.at(-1)).toEqual({
      kind: 'rule_update',
      fields: { index: 0, rule: rule('b.com', 'direct'), base_revision: 6 },
    });
    pending.shift()!.resolve(
      ok({
        rules: [rule('b.com', 'direct'), rule('a.com', 'proxy')],
        outcome: { restarted: false, applied_live: true, revision: 7 },
      }),
    );
    await update;
    pending.shift()!.resolve(ok({ rule: 0, action: 'direct', engine_running: true }));

    const toggle = controller.setRuleEnabled(1, false);
    expect(calls.at(-1)?.fields).toEqual({ index: 1, on: false, base_revision: 7 });
    pending.shift()!.resolve(
      ok({
        rules: [rule('b.com', 'direct'), { ...rule('a.com', 'proxy'), enabled: false }],
        outcome: { restarted: false, applied_live: true, revision: 8 },
      }),
    );
    await toggle;
    pending.shift()!.resolve(ok({ rule: 0, action: 'direct', engine_running: true }));

    const move = controller.moveRule(0, 1);
    expect(calls.at(-1)?.fields).toEqual({ from: 0, to: 1, base_revision: 8 });
    pending.shift()!.resolve(
      ok({
        rules: [{ ...rule('a.com', 'proxy'), enabled: false }, rule('b.com', 'direct')],
        outcome: { restarted: false, applied_live: true, revision: 9 },
      }),
    );
    await move;
    pending.shift()!.resolve(ok({ rule: 1, action: 'direct', engine_running: true }));

    const del = controller.deleteRule(1);
    expect(calls.at(-1)?.fields).toEqual({ index: 1, base_revision: 9 });
    pending.shift()!.resolve(
      ok({
        rules: [{ ...rule('a.com', 'proxy'), enabled: false }],
        outcome: { restarted: false, applied_live: true, revision: 10 },
      }),
    );
    expect(await del).toMatchObject({ ok: true });
    expect(controller.revision.value).toBe(10);
  });

  it('未加载规则时拒绝写操作；invalid_config 保留错误并通知', async () => {
    const notify = vi.fn();
    const { transport, calls, pending } = fakeTransport();
    const controller = createRuleController({ transport, notify });

    expect(await controller.addRule(rule())).toEqual({
      ok: false,
      error: COPY.rules.notLoaded,
    });
    expect(calls).toHaveLength(0);

    controller.applySnapshot({ routes: [rule()] }, 1);
    const add = controller.addRule(rule('*.bad.com', 'cf'));
    pending[0]!.resolve(fail('invalid_config', 'CF 优选规则需要具体域名'));
    expect(await add).toEqual({ ok: false, error: 'CF 优选规则需要具体域名' });
    expect(notify).toHaveBeenLastCalledWith('error', 'CF 优选规则需要具体域名');
    expect(controller.rules.value).toEqual([rule()]);
  });

  it('写操作串行：busy 时拒绝第二个请求', async () => {
    const { transport, pending } = fakeTransport();
    const controller = createRuleController({ transport });
    controller.applySnapshot({ routes: [rule()] }, 1);
    const first = controller.addRule(rule('a.com'));
    expect(controller.busy.value).toBe(true);
    expect(await controller.updateRule(0, rule('b.com'))).toEqual({
      ok: false,
      error: COPY.rules.saving,
    });
    pending[0]!.resolve(
      ok({ rules: [rule('a.com')], outcome: { restarted: false, applied_live: true, revision: 2 } }),
    );
    await first;
    expect(controller.busy.value).toBe(false);
  });

  it('conflict / not_found 刷新规则且不自动重放，返回冲突错误', async () => {
    const notify = vi.fn();
    const { transport, calls, pending } = fakeTransport();
    const controller = createRuleController({ transport, notify });
    controller.applySnapshot({ routes: [rule('a.com', 'proxy')] }, 5);

    const add = controller.addRule(rule('b.com'));
    pending.shift()!.resolve(fail('conflict', '配置已被修改'));
    await Promise.resolve();
    // conflict 触发 get_rules。
    expect(calls.at(-1)).toEqual({ kind: 'get_rules', fields: {} });
    pending.shift()!.resolve(ok({ rules: [rule('new.com', 'direct')], revision: 9 }));
    const result = await add;
    expect(result).toEqual({
      ok: false,
      conflict: true,
      error: COPY.rules.conflictRefreshed,
    });
    expect(controller.revision.value).toBe(9);
    expect(controller.rules.value).toEqual([rule('new.com', 'direct')]);
    expect(notify).toHaveBeenLastCalledWith('error', COPY.rules.conflictRefreshed);

    const del = controller.deleteRule(0);
    pending.shift()!.resolve(fail('not_found', '规则不存在'));
    await Promise.resolve();
    pending.shift()!.resolve(ok({ rules: [], revision: 10 }));
    expect(await del).toMatchObject({ ok: false, conflict: true });
  });

  it('reset 丢弃在途响应并清空 lookup 状态', async () => {
    const { transport, pending } = fakeTransport();
    const controller = createRuleController({ transport });
    controller.applySnapshot({ routes: [rule()] }, 1);
    controller.lookupHost('a.com', 443);
    const lookupPending = pending.shift()!;
    const add = controller.addRule(rule('x.com'));
    expect(controller.busy.value).toBe(true);
    controller.reset();
    expect(controller.rules.value).toEqual([]);
    expect(controller.loaded.value).toBe(false);
    expect(controller.busy.value).toBe(false);
    expect(controller.lookup.value).toBeNull();
    add.then(() => {});
    lookupPending.resolve(ok({ rule: 0, action: 'proxy', engine_running: true }));
    // 在途结果被忽略，不改变已清空的状态。
    expect(controller.lookup.value).toBeNull();
    pending.pop()!.resolve(
      ok({ rules: [rule('x.com')], outcome: { restarted: false, applied_live: true, revision: 2 } }),
    );
    await Promise.resolve();
    expect(controller.rules.value).toEqual([]);
  });
});

describe('规则控制器：单条测试', () => {
  it('引擎未运行时拒绝测试；运行时通过 action 请求 test_rule', async () => {
    const notify = vi.fn();
    const { transport, calls, pending } = fakeTransport();
    const controller = createRuleController({ transport, notify });
    controller.applySnapshot({ routes: [rule()] }, 1);

    expect(await controller.testRule(0, false)).toEqual({
      ok: false,
      error: COPY.rules.testNeedsEngine,
    });
    expect(calls).toHaveLength(0);

    const test = controller.testRule(0, true);
    expect(calls[0]).toEqual({
      kind: 'action',
      fields: { payload: { action: 'test_rule', idx: 0 } },
    });
    pending[0]!.resolve(ok({ restarted: false, message: null, revision: 1 }));
    expect(await test).toEqual({ ok: true });
    expect(notify).toHaveBeenLastCalledWith('info', COPY.rules.testRequested);
  });

  it('测试请求失败时按普通错误处理', async () => {
    const { transport, pending } = fakeTransport();
    const controller = createRuleController({ transport });
    controller.applySnapshot({ routes: [rule()] }, 1);
    const test = controller.testRule(0, true);
    const err: ProtocolError = { code: 'failed', message: '引擎拒绝测试' };
    pending[0]!.resolve({ ok: false, error: err });
    expect(await test).toEqual({ ok: false, error: '引擎拒绝测试' });
  });
});
