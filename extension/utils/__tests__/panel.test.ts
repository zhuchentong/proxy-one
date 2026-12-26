import { describe, expect, it } from 'vitest';

import { COPY } from '../copy';
import {
  applyActionResult,
  applyHostMessage,
  applyResultError,
  applyStartServiceResult,
  activeBanner,
  bannerText,
  beginConnecting,
  beginEndpointSwitch,
  clearToast,
  connectionLost,
  engineActionForState,
  hasCapability,
  isSupportedPlatform,
  initialPanelState,
  isTestingAll,
  isTunEnabled,
  logLevelText,
  MAX_LOGS,
  missingCoreCapabilities,
  shouldProcessDuringEndpointSwitch,
  showToast,
  sysproxyActionForState,
  testAllFinishedToast,
  tunActionForState,
  upstreamEnabledAction,
  upstreamLatencyText,
  upstreamStatusText,
} from '../panel';
import type {
  Action,
  Config,
  HealthStatus,
  HostMessage,
  LogEntry,
  Phase,
  RuntimeView,
  Snapshot,
  StateResponse,
  UpstreamState,
} from '../protocol';

function makeLog(index: number): LogEntry {
  return {
    time: `12:00:${String(index % 60).padStart(2, '0')}`,
    level: 'Info',
    msg: `log ${index}`,
  };
}

function makeState(
  options: {
    phase?: Phase;
    sysproxyOn?: boolean;
    tun?: boolean | 'absent';
    upstreams?: UpstreamState[];
  } = {},
): StateResponse {
  const { phase = 'Stopped', sysproxyOn = false, tun = 'absent', upstreams = [] } = options;
  const config: Config =
    tun === 'absent' ? {} : { tun: { enabled: tun } };
  const snapshot: Snapshot = {
    phase,
    listen: '127.0.0.1:8888',
    error: null,
    upstreams,
    active: null,
    logs: [],
    pool: {},
    rules: [],
  };
  const runtimeView: RuntimeView = {
    proto_version: 2,
    daemon_version: '0.4.0',
    daemon_instance: 1,
    config_revision: 1,
    log_epoch: 1,
    snapshot,
    sysproxy_on: sysproxyOn,
    sysproxy_active: sysproxyOn,
    tun_cap: true,
    tun_cap_disk: true,
    autostart: false,
    update: { state: 'idle', pending_tag: null, downloaded: 0, total: 0 },
  };
  return {
    runtime_view: runtimeView,
    config,
    cfg_path: '/tmp/config.db',
    warnings: ['legacy warning'],
    config_revision: 1,
    log_epoch: 1,
    notices: [{ id: 1, text: 'notice' }],
  };
}

function stateMessage(state: StateResponse): HostMessage {
  return { kind: 'state', state };
}

function makeUpstream(overrides: Partial<UpstreamState> = {}): UpstreamState {
  return {
    name: 'clash',
    status: 'Up' as HealthStatus,
    detected: null,
    latency_ms: 120,
    last_check: null,
    fail_streak: 0,
    ok_streak: 0,
    conns: 0,
    bytes_up: 0,
    bytes_down: 0,
    rate_up: 0,
    rate_down: 0,
    peak_up: 0,
    peak_down: 0,
    peak_at: null,
    checks_total: 0,
    checks_failed: 0,
    testing: false,
    ...overrides,
  };
}

const ALL_CAPABILITIES = ['state', 'logs', 'action', 'start_service', 'custom_endpoint'];

describe('事件归约', () => {
  it('logs_snapshot 整体替换并只保留最近 200 条', () => {
    let state = initialPanelState();
    state = applyHostMessage(state, { kind: 'status', state: 'connected' });
    state = applyHostMessage(state, {
      kind: 'logs_snapshot',
      epoch: 3,
      entries: Array.from({ length: 250 }, (_, index) => makeLog(index)),
    });

    expect(state.logs).toHaveLength(MAX_LOGS);
    expect(state.logs[0]?.msg).toBe('log 50');
    expect(state.logs[MAX_LOGS - 1]?.msg).toBe('log 249');
    expect(state.logsEpoch).toBe(3);

    state = applyHostMessage(state, {
      kind: 'logs_snapshot',
      epoch: 4,
      entries: [makeLog(7)],
    });
    expect(state.logs).toHaveLength(1);
    expect(state.logs[0]?.msg).toBe('log 7');
    expect(state.logsEpoch).toBe(4);
  });

  it('log_delta 只在 epoch 与当前列表一致时追加，并限制总条数', () => {
    let state = initialPanelState();
    state = applyHostMessage(state, { kind: 'logs_snapshot', epoch: 3, entries: [makeLog(0)] });
    state = applyHostMessage(state, {
      kind: 'event',
      event: { type: 'log_delta', epoch: 2, seq: 1, entries: [makeLog(1)] },
    });
    expect(state.logs.map((entry) => entry.msg)).toEqual(['log 0']);

    state = applyHostMessage(state, {
      kind: 'event',
      event: { type: 'log_delta', epoch: 3, seq: 2, entries: [makeLog(1), makeLog(2)] },
    });
    expect(state.logs.map((entry) => entry.msg)).toEqual(['log 0', 'log 1', 'log 2']);

    state = applyHostMessage(state, {
      kind: 'event',
      event: {
        type: 'log_delta',
        epoch: 3,
        seq: 3,
        entries: Array.from({ length: 250 }, (_, index) => makeLog(index)),
      },
    });
    expect(state.logs).toHaveLength(MAX_LOGS);
    expect(state.logs[MAX_LOGS - 1]?.msg).toBe('log 249');
  });

  it('重连时清空旧状态，并用新的 status / state / logs_snapshot 整体替换', () => {
    let state = initialPanelState();
    state = applyHostMessage(state, {
      kind: 'hello',
      wire_version: 1,
      host_version: '0.4.0',
      capabilities: ALL_CAPABILITIES,
    });
    state = applyHostMessage(state, { kind: 'status', state: 'connected' });
    state = applyHostMessage(state, stateMessage(makeState({ phase: 'Running' })));
    state = applyHostMessage(state, { kind: 'logs_snapshot', epoch: 1, entries: [makeLog(1)] });

    state = applyHostMessage(state, { kind: 'status', state: 'disconnected', reason: 'daemon_not_running' });
    expect(state.connection).toBe('disconnected');
    expect(state.state).toBeUndefined();
    expect(state.logs).toEqual([]);
    expect(state.logsEpoch).toBeNull();

    state = applyHostMessage(state, { kind: 'status', state: 'connected' });
    expect(state.connection).toBe('connected');
    expect(state.state).toBeUndefined();
    expect(state.logs).toEqual([]);

    const nextState = makeState({ phase: 'Stopped' });
    state = applyHostMessage(state, stateMessage(nextState));
    state = applyHostMessage(state, { kind: 'logs_snapshot', epoch: 9, entries: [makeLog(9)] });
    expect(state.state?.runtime_view.daemon_instance).toBe(1);
    expect(state.logsEpoch).toBe(9);
    expect(state.logs.map((entry) => entry.msg)).toEqual(['log 9']);
  });

  it('state_event 只替换 runtime_view；ConfigChanged 刷新 config / revision / warnings', () => {
    let state = initialPanelState();
    state = applyHostMessage(state, stateMessage(makeState({ tun: false })));
    const newView = makeState({ phase: 'Running' }).runtime_view;
    state = applyHostMessage(state, {
      kind: 'event',
      event: { type: 'state_event', view: newView, extra_field: 'ignored' },
    });
    expect(state.state?.runtime_view).toEqual(newView);
    expect(state.state?.config_revision).toBe(1);
    expect(isTunEnabled(state.state?.config)).toBe(false);

    state = applyHostMessage(state, {
      kind: 'event',
      event: {
        type: 'config_changed',
        revision: 7,
        config: { tun: { enabled: true }, unknown_config_field: 1 },
        cfg_path: '/tmp/config.db',
        warnings: ['warn'],
        extra: true,
      },
    });
    expect(state.state?.config_revision).toBe(7);
    expect(state.state?.warnings).toEqual(['warn']);
    expect(isTunEnabled(state.state?.config)).toBe(true);
  });

  it('「测试全部」结束时推送的状态带来汇总提示；普通状态变化不弹', () => {
    let state = initialPanelState();
    state = applyHostMessage(
      state,
      stateMessage(makeState({ phase: 'Running', upstreams: [makeUpstream({ testing: true })] })),
    );
    expect(state.toast).toBeUndefined();

    // 还在测：不弹
    state = applyHostMessage(state, {
      kind: 'event',
      event: {
        type: 'state_event',
        view: makeState({ phase: 'Running', upstreams: [makeUpstream({ testing: true })] })
          .runtime_view,
      },
    });
    expect(state.toast).toBeUndefined();

    // 结束且有失败：warn 汇总
    state = applyHostMessage(state, {
      kind: 'event',
      event: {
        type: 'state_event',
        view: makeState({
          phase: 'Running',
          upstreams: [
            makeUpstream({ name: 'a' }),
            makeUpstream({ name: 'b', latency_ms: null, last_check_failed: true }),
          ],
        }).runtime_view,
      },
    });
    expect(state.toast).toMatchObject({ tone: 'warn', message: '测试完成：1 个可用，1 个失败' });

    // 之后的普通状态变化不再弹
    const seq = state.toast?.seq;
    state = applyHostMessage(state, {
      kind: 'event',
      event: {
        type: 'state_event',
        view: makeState({ phase: 'Running', upstreams: [makeUpstream()] }).runtime_view,
      },
    });
    expect(state.toast?.seq).toBe(seq);
  });

  it('Toast 递增序号，可清除；UpdateProgress 只处理 ready', () => {
    let state = initialPanelState();
    state = applyHostMessage(state, {
      kind: 'event',
      event: { type: 'toast', tone: 'warn', message: '第一条' },
    });
    expect(state.toast).toMatchObject({ tone: 'warn', message: '第一条', seq: 1 });
    state = applyHostMessage(state, {
      kind: 'event',
      event: { type: 'toast', tone: 'ok', message: '第二条' },
    });
    expect(state.toast?.seq).toBe(2);
    state = clearToast(state);
    expect(state.toast).toBeUndefined();

    state = applyHostMessage(state, {
      kind: 'event',
      event: {
        type: 'update_progress',
        update: { state: 'ready', pending_tag: 'v0.5.0', downloaded: 1, total: 1 },
      },
    });
    expect(state.updateReady).toBe(true);
    state = applyHostMessage(state, {
      kind: 'event',
      event: {
        type: 'update_progress',
        update: { state: 'downloading', pending_tag: null, downloaded: 1, total: 2 },
      },
    });
    expect(state.updateReady).toBe(false);
  });

  it('忽略未知事件类型、daemon_notice 与未知字段', () => {
    const base = initialPanelState();
    const state = applyHostMessage(base, {
      kind: 'event',
      event: { type: 'future_event', anything: 123 },
    });
    expect(state).toBe(base);

    const notice = applyHostMessage(base, {
      kind: 'event',
      event: { type: 'daemon_notice', kind: 'config_reloaded', message: '已重载' },
    });
    expect(notice).toBe(base);

    const withUnknown = applyHostMessage(
      initialPanelState(),
      stateMessage({
        ...makeState(),
        unknown_state_field: 'ignored',
      } as StateResponse),
    );
    expect(withUnknown.state?.runtime_view.daemon_version).toBe('0.4.0');
  });
});

describe('开关动作决策', () => {
  it('引擎在 Running / Starting 发 engine_stop，其余发 engine_start', () => {
    const cases: Array<[Phase, Action['action']]> = [
      ['Running', 'engine_stop'],
      ['Starting', 'engine_stop'],
      ['Stopped', 'engine_start'],
      ['BindFailed', 'engine_start'],
      ['Stopping', 'engine_start'],
    ];
    for (const [phase, expected] of cases) {
      expect(engineActionForState(makeState({ phase }))).toEqual({ action: expected });
    }
  });

  it('系统代理按 runtime_view.sysproxy_on 取反', () => {
    expect(sysproxyActionForState(makeState({ sysproxyOn: false }))).toEqual({
      action: 'set_sysproxy',
      on: true,
    });
    expect(sysproxyActionForState(makeState({ sysproxyOn: true }))).toEqual({
      action: 'set_sysproxy',
      on: false,
    });
  });

  it('TUN 开关按 config.tun.enabled 取反，tun 段省略时视为关闭', () => {
    expect(tunActionForState(makeState({ tun: 'absent' }))).toEqual({
      action: 'set_tun',
      on: true,
    });
    expect(isTunEnabled(undefined)).toBe(false);
    expect(tunActionForState(makeState({ tun: false }))).toEqual({ action: 'set_tun', on: true });
    expect(tunActionForState(makeState({ tun: true }))).toEqual({ action: 'set_tun', on: false });
  });
});

describe('连接状态归类与横幅', () => {
  it('能力缺失时给出不支持横幅，但只缺 start_service 只是隐藏对应功能', () => {
    let state = applyHostMessage(initialPanelState(), {
      kind: 'hello',
      wire_version: 1,
      host_version: '0.4.0',
      capabilities: ['state', 'logs', 'start_service'],
    });
    expect(activeBanner(state)).toBe('capability_missing');
    expect(missingCoreCapabilities(['state', 'logs', 'start_service'])).toBe(true);

    state = applyHostMessage(initialPanelState(), {
      kind: 'hello',
      wire_version: 1,
      host_version: '0.4.0',
      capabilities: ALL_CAPABILITIES,
    });
    expect(activeBanner(state)).toBeNull();
    expect(hasCapability(state.hello, 'action')).toBe(true);
    expect(bannerText('capability_missing')).toBe(COPY.banners.capabilityMissing);

    state = applyHostMessage(initialPanelState(), {
      kind: 'hello',
      wire_version: 1,
      host_version: '0.4.0',
      capabilities: ['state', 'logs', 'action'],
    });
    expect(activeBanner(state)).toBeNull();
    expect(hasCapability(state.hello, 'start_service')).toBe(false);
  });

  it('status version_mismatch 触发版本横幅', () => {
    let state = initialPanelState();
    state = applyHostMessage(state, {
      kind: 'hello',
      wire_version: 1,
      host_version: '0.4.0',
      capabilities: ALL_CAPABILITIES,
    });
    state = applyHostMessage(state, {
      kind: 'status',
      state: 'disconnected',
      reason: 'version_mismatch',
    });
    expect(activeBanner(state)).toBe('version_mismatch');
    expect(bannerText(activeBanner(state)!)).toBe(COPY.banners.versionMismatch);
  });

  it('请求结果 unknown_request / forbidden 走对应横幅，成功动作可清除 forbidden', () => {
    let state = initialPanelState();
    state = applyHostMessage(state, {
      kind: 'hello',
      wire_version: 1,
      host_version: '0.4.0',
      capabilities: ALL_CAPABILITIES,
    });
    state = applyResultError(state, { code: 'unknown_request', message: '' });
    expect(activeBanner(state)).toBe('capability_missing');
    expect(state.toast).toBeUndefined();

    state = applyResultError(state, { code: 'forbidden', message: '这项操作需要在桌面端进行' });
    expect(activeBanner(state)).toBe('forbidden');
    expect(bannerText('forbidden')).toBe(COPY.banners.forbidden);

    state = applyActionResult(state, { restarted: false, message: null, revision: 1 });
    expect(activeBanner(state)).toBeNull();
  });

  it('只缺能力的旧 Host 在动作成功后仍保留能力横幅', () => {
    let state = applyHostMessage(initialPanelState(), {
      kind: 'hello',
      wire_version: 1,
      host_version: '0.4.0',
      capabilities: ['state', 'logs'],
    });
    state = applyResultError(state, { code: 'forbidden', message: '' });
    expect(activeBanner(state)).toBe('forbidden');
    state = applyActionResult(state, { restarted: false, message: null, revision: 1 });
    expect(activeBanner(state)).toBe('capability_missing');
  });
});

describe('失败结果与成功提示的展示', () => {
  it('普通错误放入 error Toast，空消息使用兜底文案', () => {
    let state = initialPanelState();
    state = applyResultError(state, { code: 'failed', message: '操作失败：权限不足' });
    expect(state.toast).toMatchObject({ tone: 'error', message: '操作失败：权限不足' });
    expect(state.banner).toBeNull();

    state = applyResultError(state, { code: 'failed', message: '' });
    expect(state.toast?.message).toBe(COPY.errors.actionFailed);

    state = applyResultError(state, { code: 'daemon_not_running', message: '' });
    expect(state.toast?.message).toBe(COPY.errors.daemonNotRunning);
  });

  it('动作成功带 message 时显示 info Toast；start_service 结果有兜底', () => {
    let state = initialPanelState();
    state = applyActionResult(state, { restarted: false, message: '全部上游测试完成', revision: 2 });
    expect(state.toast).toMatchObject({ tone: 'info', message: '全部上游测试完成' });

    state = applyStartServiceResult(state, { message: '已启动 proxyone.service' });
    expect(state.toast).toMatchObject({ tone: 'ok', message: '已启动 proxyone.service' });

    state = applyStartServiceResult(state, {});
    expect(state.toast?.message).toBe(COPY.errors.startServiceRequested);
  });
});

describe('上游与日志展示辅助', () => {
  it('健康状态、失败次数、testing 等待与延迟格式化', () => {
    expect(upstreamStatusText(makeUpstream())).toBe('正常');
    expect(upstreamStatusText(makeUpstream({ status: 'Down', fail_streak: 3 }))).toBe('连续 3 次失败');
    expect(upstreamStatusText(makeUpstream({ status: 'Unknown', fail_streak: 0 }))).toBe('未知');
    expect(upstreamStatusText(makeUpstream({ testing: true, status: 'Down', fail_streak: 2 }))).toBe(
      '测试中…',
    );
    expect(upstreamLatencyText(makeUpstream())).toBe('120 ms');
    expect(upstreamLatencyText(makeUpstream({ latency_ms: null }))).toBe('—');
    expect(upstreamLatencyText(makeUpstream({ testing: true }))).toBe('—');
    expect(logLevelText('Info')).toBe('INFO');
    expect(logLevelText('Warn')).toBe('WARN');
    expect(logLevelText('Error')).toBe('ERR');
  });

  it('已停用与最近一次探测失败都有明确文案，不再显示过期的延迟', () => {
    expect(upstreamStatusText(makeUpstream({ disabled: true }))).toBe('已停用');
    expect(upstreamLatencyText(makeUpstream({ disabled: true }))).toBe('');
    expect(upstreamStatusText(makeUpstream({ last_check_failed: true }))).toBe('探测失败');
    expect(upstreamLatencyText(makeUpstream({ last_check_failed: true }))).toBe('—');
    // 旧后台没有这两个字段：行为与以前一致
    expect(upstreamStatusText(makeUpstream({ last_check_failed: undefined }))).toBe('正常');
  });

  it('「测试全部」进行中禁用按钮，结束时按启用上游的最近结果给汇总', () => {
    const idle = makeState({ phase: 'Running', upstreams: [makeUpstream()] });
    const running = makeState({
      phase: 'Running',
      upstreams: [makeUpstream({ testing: true })],
    });
    expect(isTestingAll(idle)).toBe(false);
    expect(isTestingAll(running)).toBe(true);
    expect(isTestingAll(undefined)).toBe(false);
    expect(
      isTestingAll({
        ...idle,
        runtime_view: { ...idle.runtime_view, snapshot: { ...idle.runtime_view.snapshot, testing_all: true } },
      }),
    ).toBe(true);

    expect(testAllFinishedToast(idle, idle)).toBeNull();
    expect(testAllFinishedToast(running, running)).toBeNull();

    const ok = makeState({ phase: 'Running', upstreams: [makeUpstream({ name: 'a' }), makeUpstream({ name: 'b' })] });
    expect(testAllFinishedToast(running, ok)).toEqual({ tone: 'ok', message: '测试完成：2 个可用' });

    const mixed = makeState({
      phase: 'Running',
      upstreams: [
        makeUpstream({ name: 'a' }),
        makeUpstream({ name: 'b', latency_ms: null, last_check_failed: true }),
        makeUpstream({ name: 'off', disabled: true, last_check_failed: true }),
      ],
    });
    expect(testAllFinishedToast(running, mixed)).toEqual({
      tone: 'warn',
      message: '测试完成：1 个可用，1 个失败',
    });
  });

  it('上游启停动作按已保存配置取反；配置里没写按启用算', () => {
    const on = makeState({ phase: 'Running' });
    expect(upstreamEnabledAction(on, 0)).toEqual({ action: 'set_upstream_enabled', index: 0, on: false });
    const off = {
      ...on,
      config: { upstreams: [{ name: 'a', enabled: false }] },
    };
    expect(upstreamEnabledAction(off, 0)).toEqual({ action: 'set_upstream_enabled', index: 0, on: true });
    const legacy = { ...on, config: { upstreams: [{ name: 'a' }] } };
    expect(upstreamEnabledAction(legacy, 0)).toEqual({ action: 'set_upstream_enabled', index: 0, on: false });
  });
});

describe('连接生命周期', () => {
  it('开始重试、连接断开与不支持平台清理旧数据', () => {
    let state = initialPanelState();
    state = applyHostMessage(state, {
      kind: 'hello',
      wire_version: 1,
      host_version: '0.4.0',
      capabilities: ALL_CAPABILITIES,
    });
    state = applyHostMessage(state, stateMessage(makeState()));
    state = beginConnecting(state);
    expect(state.connection).toBe('connecting');
    expect(state.hello).toBeUndefined();
    expect(state.state).toBeUndefined();

    state = connectionLost(state, 'not_installed');
    expect(state.connection).toBe('not_installed');
    expect(state.logs).toEqual([]);
    expect(state.banner).toBeNull();

    state = connectionLost(state, 'disconnected');
    expect(state.connection).toBe('disconnected');
  });
});

describe('自定义控制通道地址切换', () => {
  it('beginEndpointSwitch 保留 hello 与能力，清空旧状态、日志与提示', () => {
    let state = initialPanelState();
    state = applyHostMessage(state, {
      kind: 'hello',
      wire_version: 1,
      host_version: '0.4.0',
      capabilities: ALL_CAPABILITIES,
    });
    state = applyHostMessage(state, stateMessage(makeState()));
    state = { ...state, logs: [makeLog(1), makeLog(2)], logsEpoch: 1, banner: 'forbidden' };
    state = showToast(state, 'info', '换地址前');
    state = beginEndpointSwitch(state);
    expect(state.hello?.capabilities).toEqual(ALL_CAPABILITIES);
    expect(state.connection).toBe('connecting');
    expect(state.state).toBeUndefined();
    expect(state.logs).toEqual([]);
    expect(state.logsEpoch).toBeNull();
    expect(state.disconnectReason).toBeUndefined();
    expect(state.toast).toBeUndefined();
    expect(state.updateReady).toBe(false);
    expect(state.banner).toBeNull();
  });

  it('beginEndpointSwitch 保留能力缺失横幅，且 showToast 可写入提示', () => {
    let state = initialPanelState();
    state = applyHostMessage(state, {
      kind: 'hello',
      wire_version: 1,
      host_version: '0.4.0',
      capabilities: ['state', 'logs'],
    });
    expect(activeBanner(state)).toBe('capability_missing');
    state = beginEndpointSwitch(state);
    expect(state.banner).toBe('capability_missing');
    expect(activeBanner(state)).toBe('capability_missing');
    state = showToast(state, 'ok', '已保存自定义控制通道地址');
    expect(state.toast).toMatchObject({ tone: 'ok', message: '已保存自定义控制通道地址' });
    expect(state.toast?.seq).toBeGreaterThan(0);
  });

  it('shouldProcessDuringEndpointSwitch 仅在对应阶段放行消息', () => {
    expect(shouldProcessDuringEndpointSwitch('requesting', 'status')).toBe(false);
    expect(shouldProcessDuringEndpointSwitch('requesting', 'state')).toBe(false);
    expect(shouldProcessDuringEndpointSwitch('requesting', 'hello')).toBe(false);

    expect(shouldProcessDuringEndpointSwitch('awaiting_status', 'status')).toBe(true);
    expect(shouldProcessDuringEndpointSwitch('awaiting_status', 'state')).toBe(false);
    expect(shouldProcessDuringEndpointSwitch('awaiting_status', 'logs_snapshot')).toBe(false);
    expect(shouldProcessDuringEndpointSwitch('awaiting_status', 'event')).toBe(false);

    expect(shouldProcessDuringEndpointSwitch('idle', 'status')).toBe(true);
    expect(shouldProcessDuringEndpointSwitch('idle', 'state')).toBe(true);
    expect(shouldProcessDuringEndpointSwitch('idle', 'event')).toBe(true);
  });

  it('hello 支持 custom_endpoint 能力', () => {
    let state = initialPanelState();
    state = applyHostMessage(state, {
      kind: 'hello',
      wire_version: 1,
      host_version: '0.4.0',
      capabilities: ALL_CAPABILITIES,
    });
    expect(hasCapability(state.hello, 'custom_endpoint')).toBe(true);
    const oldState = applyHostMessage(initialPanelState(), {
      kind: 'hello',
      wire_version: 1,
      host_version: '0.3.0',
      capabilities: ['state', 'logs', 'action', 'start_service'],
    });
    expect(hasCapability(oldState.hello, 'custom_endpoint')).toBe(false);
  });
});

describe('平台支持判定', () => {
  it('Linux 与 Windows 受支持，其余平台显示不支持', () => {
    expect(isSupportedPlatform('linux')).toBe(true);
    expect(isSupportedPlatform('win')).toBe(true);
    expect(isSupportedPlatform('mac')).toBe(false);
    expect(isSupportedPlatform('android')).toBe(false);
  });
});
