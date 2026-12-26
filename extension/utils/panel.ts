import { COPY } from './copy';
import {
  actionOutcomeMessage,
  isRecord,
  type Action,
  type Config,
  type ConfigChangedEvent,
  type EventMessage,
  type HelloMessage,
  type HostMessage,
  type LogDeltaEvent,
  type LogEntry,
  type Phase,
  type ProtocolError,
  type ServerEvent,
  type StateEvent,
  type StateResponse,
  type ToastEvent,
  type ToastTone,
  type UpdateProgressEvent,
  type UpstreamState,
} from './protocol';

export const MAX_LOGS = 200;
export const CORE_CAPABILITIES = ['state', 'logs', 'action'] as const;

export type ConnectionState =
  | 'unsupported'
  | 'not_installed'
  | 'connecting'
  | 'disconnected'
  | 'connected';

export type BannerKind = 'version_mismatch' | 'capability_missing' | 'forbidden';

export interface ToastState {
  tone: ToastTone;
  message: string;
  seq: number;
}

export interface PanelState {
  connection: ConnectionState;
  disconnectReason?: string;
  hello?: HelloMessage;
  state?: StateResponse;
  logs: LogEntry[];
  logsEpoch: number | null;
  toast?: ToastState;
  updateReady: boolean;
  banner: BannerKind | null;
}

export function initialPanelState(connection: ConnectionState = 'connecting'): PanelState {
  return {
    connection,
    logs: [],
    logsEpoch: null,
    updateReady: false,
    banner: null,
  };
}

export function clampLogs(entries: LogEntry[]): LogEntry[] {
  return entries.length <= MAX_LOGS ? entries : entries.slice(-MAX_LOGS);
}

export function hasCapability(hello: HelloMessage | undefined, capability: string): boolean {
  return hello?.capabilities.includes(capability) ?? false;
}

export function missingCoreCapabilities(capabilities: string[]): boolean {
  return !CORE_CAPABILITIES.every((capability) => capabilities.includes(capability));
}

export function showToast(state: PanelState, tone: ToastTone, message: string): PanelState {
  return {
    ...state,
    toast: { tone, message, seq: (state.toast?.seq ?? 0) + 1 },
  };
}

const pushToast = showToast;

/** 切换控制通道地址：清空旧 daemon 的状态/日志，但保留 Host 的 hello 与能力。 */
export function beginEndpointSwitch(state: PanelState): PanelState {
  return {
    ...state,
    connection: 'connecting',
    disconnectReason: undefined,
    state: undefined,
    logs: [],
    logsEpoch: null,
    updateReady: false,
    banner: capabilityBannerNeeded(state) ? 'capability_missing' : null,
    toast: undefined,
  };
}

export type EndpointSwitchPhase = 'idle' | 'requesting' | 'awaiting_status';

/**
 * 切换地址期间的消息过滤策略：
 * - 请求结果返回前忽略所有推送消息（旧地址的帧可能仍在路上）；
 * - 成功结果返回后只接受首个 `status`（新地址连接成功/失败），再恢复处理 state/logs/event。
 */
export function shouldProcessDuringEndpointSwitch(
  phase: EndpointSwitchPhase,
  kind: string,
): boolean {
  if (phase === 'requesting') return false;
  if (phase === 'awaiting_status') return kind === 'status';
  return true;
}

export function clearToast(state: PanelState): PanelState {
  if (!state.toast) return state;
  const next = { ...state };
  delete next.toast;
  return next;
}

export function beginConnecting(state: PanelState): PanelState {
  return {
    ...state,
    connection: 'connecting',
    disconnectReason: undefined,
    hello: undefined,
    state: undefined,
    logs: [],
    logsEpoch: null,
    updateReady: false,
    banner: null,
    toast: undefined,
  };
}

/** 桌面端支持插件的操作系统（`runtime.getPlatformInfo().os` 取值）。 */
export function isSupportedPlatform(os: string): boolean {
  return os === 'linux' || os === 'win';
}

export function unsupportedState(state: PanelState): PanelState {
  return {
    ...state,
    connection: 'unsupported',
    disconnectReason: undefined,
    hello: undefined,
    state: undefined,
    logs: [],
    logsEpoch: null,
    updateReady: false,
    banner: null,
    toast: undefined,
  };
}

/** 与 Host 的 Native Messaging 连接断开（找不到 Host 或 Host 退出）。 */
export function connectionLost(
  state: PanelState,
  kind: 'not_installed' | 'disconnected',
): PanelState {
  return {
    ...state,
    connection: kind,
    disconnectReason: undefined,
    hello: undefined,
    state: undefined,
    logs: [],
    logsEpoch: null,
    updateReady: false,
    banner: null,
    toast: undefined,
  };
}

function capabilityBannerNeeded(state: PanelState): boolean {
  return state.hello ? missingCoreCapabilities(state.hello.capabilities) : false;
}

/** Host 仍然活着，但它报告 daemon 当前连不上。 */
function hostStatusDisconnected(state: PanelState, reason?: string): PanelState {
  const banner = capabilityBannerNeeded(state) ? 'capability_missing' : null;
  return {
    ...state,
    connection: 'disconnected',
    disconnectReason: reason,
    state: undefined,
    logs: [],
    logsEpoch: null,
    updateReady: false,
    banner,
  };
}

function applyEvent(state: PanelState, event: ServerEvent): PanelState {
  switch (event.type) {
    case 'state_event': {
      const view = (event as StateEvent).view;
      if (!state.state || !isRecord(view)) return state;
      return withTestAllToast(
        state.state,
        { ...state, state: { ...state.state, runtime_view: view } },
      );
    }
    case 'log_delta': {
      const delta = event as LogDeltaEvent;
      if (state.logsEpoch === null || delta.epoch !== state.logsEpoch) return state;
      const entries = Array.isArray(delta.entries) ? delta.entries : [];
      return { ...state, logs: clampLogs([...state.logs, ...entries]) };
    }
    case 'config_changed': {
      const changed = event as ConfigChangedEvent;
      if (!state.state || !isRecord(changed.config)) return state;
      return {
        ...state,
        state: {
          ...state.state,
          config: changed.config,
          config_revision: changed.revision,
          warnings: Array.isArray(changed.warnings) ? changed.warnings : [],
        },
      };
    }
    case 'toast': {
      const toast = event as ToastEvent;
      return pushToast(state, toast.tone, toast.message);
    }
    case 'update_progress': {
      const progress = event as UpdateProgressEvent;
      const updateState = isRecord(progress.update) ? progress.update.state : undefined;
      return { ...state, updateReady: updateState === 'ready' };
    }
    default:
      // daemon_notice 与未来新增的事件类型：v1 忽略，不影响其它状态。
      return state;
  }
}

export function applyHostMessage(state: PanelState, message: HostMessage | EventMessage | { kind: string }): PanelState {
  switch (message.kind) {
    case 'hello': {
      const hello = message as HelloMessage;
      let banner = state.banner;
      if (missingCoreCapabilities(hello.capabilities)) {
        banner = 'capability_missing';
      } else if (banner === 'capability_missing') {
        banner = null;
      }
      return { ...state, hello, banner };
    }
    case 'status': {
      const status = message as Extract<HostMessage, { kind: 'status' }>;
      if (status.state === 'disconnected') {
        return hostStatusDisconnected(state, status.reason);
      }
      return {
        ...state,
        connection: 'connected',
        disconnectReason: undefined,
        state: undefined,
        logs: [],
        logsEpoch: null,
        updateReady: false,
        banner: state.banner === 'forbidden' ? null : state.banner,
      };
    }
    case 'state': {
      const stateMessage = message as Extract<HostMessage, { kind: 'state' }>;
      return withTestAllToast(state.state, { ...state, state: stateMessage.state });
    }
    case 'logs_snapshot': {
      const snapshot = message as Extract<HostMessage, { kind: 'logs_snapshot' }>;
      return { ...state, logs: clampLogs(snapshot.entries), logsEpoch: snapshot.epoch };
    }
    case 'event':
      return applyEvent(state, (message as EventMessage).event);
    default:
      return state;
  }
}

export function activeBanner(state: PanelState): BannerKind | null {
  if (state.disconnectReason === 'version_mismatch') return 'version_mismatch';
  return state.banner;
}

export function bannerText(kind: BannerKind): string {
  switch (kind) {
    case 'version_mismatch':
      return COPY.banners.versionMismatch;
    case 'capability_missing':
      return COPY.banners.capabilityMissing;
    case 'forbidden':
      return COPY.banners.forbidden;
  }
}

export function errorText(error: ProtocolError): string {
  const message = error.message?.trim();
  if (message) return message;
  switch (error.code) {
    case 'daemon_not_running':
      return COPY.errors.daemonNotRunning;
    case 'unknown_request':
      return COPY.banners.capabilityMissing;
    case 'forbidden':
      return COPY.banners.forbidden;
    default:
      return COPY.errors.actionFailed;
  }
}

/** 浏览器请求失败：unknown_request / forbidden 走横幅，其余显示短暂 Toast。 */
export function applyResultError(state: PanelState, error: ProtocolError): PanelState {
  if (error.code === 'unknown_request') {
    return { ...state, banner: 'capability_missing' };
  }
  if (error.code === 'forbidden') {
    return { ...state, banner: 'forbidden' };
  }
  return pushToast(state, 'error', errorText(error));
}

/** 动作成功：若有 message 显示 Toast；非能力类的 forbidden 横幅可清除。 */
export function applyActionResult(state: PanelState, result: unknown): PanelState {
  let next = state;
  if (next.banner === 'forbidden') {
    next = { ...next, banner: capabilityBannerNeeded(next) ? 'capability_missing' : null };
  }
  const message = actionOutcomeMessage(result);
  if (message) {
    next = pushToast(next, 'info', message);
  }
  return next;
}

export function applyStartServiceResult(state: PanelState, result: unknown): PanelState {
  const message = actionOutcomeMessage(result) ?? COPY.errors.startServiceRequested;
  return pushToast(state, 'ok', message);
}

export function isEngineActive(phase: Phase): boolean {
  return phase === 'Running' || phase === 'Starting';
}

/** 开关语义与托盘一致：Running / Starting 发 engine_stop，否则 engine_start。 */
export function engineActionForState(state: StateResponse): Action {
  return isEngineActive(state.runtime_view.snapshot.phase)
    ? { action: 'engine_stop' }
    : { action: 'engine_start' };
}

export function sysproxyActionForState(state: StateResponse): Action {
  return { action: 'set_sysproxy', on: !state.runtime_view.sysproxy_on };
}

export function isTunEnabled(config: Config | undefined): boolean {
  return config?.tun?.enabled === true;
}

export function tunActionForState(state: StateResponse): Action {
  return { action: 'set_tun', on: !isTunEnabled(state.config) };
}

export function upstreamStatusText(upstream: UpstreamState): string {
  if (upstream.disabled) return COPY.panel.disabled;
  if (upstream.testing) return COPY.panel.testing;
  if (upstream.status === 'Down' && upstream.fail_streak > 0) {
    return COPY.panel.failStreak(upstream.fail_streak);
  }
  // 最近一次探测失败（还没累计到 DOWN）：直说，不显示过期的延迟
  if (upstream.last_check_failed) return COPY.panel.probeFailed;
  return COPY.panel.health[upstream.status] ?? COPY.panel.health.Unknown ?? '';
}

export function upstreamLatencyText(upstream: UpstreamState): string {
  if (upstream.disabled) return '';
  if (upstream.testing || upstream.latency_ms === null || upstream.last_check_failed) {
    return COPY.panel.latencyUnknown;
  }
  return COPY.panel.latency(upstream.latency_ms);
}

/** 手动「测试全部」是否整体进行中：引擎的标记，或任一上游还在测。 */
export function isTestingAll(state: StateResponse | undefined): boolean {
  const snapshot = state?.runtime_view?.snapshot;
  if (!snapshot) return false;
  return snapshot.testing_all === true || snapshot.upstreams.some((upstream) => upstream.testing);
}

/**
 * 「测试全部」从进行中变为结束：给出汇总提示；其余情况返回 null。
 * 按各启用上游「最近一次探测是否失败」统计，旧后台没有该字段时按成功计。
 */
export function testAllFinishedToast(
  previous: StateResponse | undefined,
  next: StateResponse,
): { tone: ToastTone; message: string } | null {
  if (!isTestingAll(previous) || isTestingAll(next)) return null;
  const enabled = next.runtime_view.snapshot.upstreams.filter((upstream) => !upstream.disabled);
  const failed = enabled.filter((upstream) => upstream.last_check_failed === true).length;
  return {
    tone: failed === 0 ? 'ok' : 'warn',
    message: COPY.panel.testDone(enabled.length - failed, failed),
  };
}

/** 应用一份新状态；如果这一下正好是「测试全部」结束，顺带给出汇总提示。 */
function withTestAllToast(previous: StateResponse | undefined, next: PanelState): PanelState {
  const done = next.state ? testAllFinishedToast(previous, next.state) : null;
  return done ? pushToast(next, done.tone, done.message) : next;
}

/** 第 `index` 个上游是否启用：配置里没写按启用算（与桌面端缺省一致）。 */
export function isUpstreamEnabled(state: StateResponse, index: number): boolean {
  const upstream = state.config?.upstreams?.[index];
  return !isRecord(upstream) || upstream.enabled !== false;
}

export function upstreamEnabledAction(state: StateResponse, index: number): Action {
  return { action: 'set_upstream_enabled', index, on: !isUpstreamEnabled(state, index) };
}

export function logLevelText(level: string): string {
  return COPY.panel.logLevel[level] ?? level.toUpperCase();
}
