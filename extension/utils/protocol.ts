/**
 * Native Messaging Host 与 daemon 协议 v2 的 TypeScript 类型。
 *
 * 只声明插件实际用到的字段；协议新增的未知字段在解析时自然忽略。
 * 注意：`Phase` / `HealthStatus` / `LogLevel` 在 Rust 侧没有 rename_all，
 * serde 输出的变体名是 PascalCase；`UpdateUiWire` / `ToastTone` 等是 snake_case。
 */

export type Phase = 'Stopped' | 'Starting' | 'Running' | 'BindFailed' | 'Stopping';
export type HealthStatus = 'Unknown' | 'Up' | 'Down';
export type LogLevel = 'Info' | 'Ok' | 'Warn' | 'Error';

export interface LogEntry {
  time: string;
  level: LogLevel;
  msg: string;
}

export interface UpstreamState {
  name: string;
  status: HealthStatus;
  detected: string | null;
  latency_ms: number | null;
  last_check: string | null;
  fail_streak: number;
  ok_streak: number;
  conns: number;
  bytes_up: number;
  bytes_down: number;
  rate_up: number;
  rate_down: number;
  peak_up: number;
  peak_down: number;
  peak_at: string | null;
  checks_total: number;
  checks_failed: number;
  testing: boolean;
  /** 协议 v2 内的兼容新增：旧后台不下发，缺省按 false 处理。 */
  last_check_failed?: boolean;
  disabled?: boolean;
}

export interface Snapshot {
  phase: Phase;
  listen: string;
  error: string | null;
  upstreams: UpstreamState[];
  active: string | null;
  logs: LogEntry[];
  pool: unknown;
  rules: RuleRuntime[];
  /** 手动「测试全部」整体进行中；旧后台没有这个字段。 */
  testing_all?: boolean;
}

export interface UpdateStatusWire {
  state: 'idle' | 'checking' | 'downloading' | 'ready';
  pending_tag: string | null;
  downloaded: number;
  total: number;
}

export interface SplitStatusWire {
  enabled: boolean;
  auto_update: boolean;
  updating: boolean;
  gfwlist_loaded: boolean;
  geosite_loaded: boolean;
  geoip_loaded: boolean;
  gfwlist_entries: number;
  geosite_entries: number;
  data_version: number;
  last_update?: number | null;
  last_attempt?: number | null;
  last_error?: string | null;
}

export interface RuntimeView {
  proto_version: number;
  daemon_version: string;
  daemon_instance: number;
  config_revision: number;
  log_epoch: number;
  snapshot: Snapshot;
  sysproxy_on: boolean;
  sysproxy_active: boolean;
  tun_cap: boolean;
  tun_cap_disk: boolean;
  autostart: boolean;
  update: UpdateStatusWire;
  split?: SplitStatusWire;
}

export interface TunConfig {
  enabled?: boolean;
  tun_name?: string;
  mtu?: number;
  fake_ip_pool?: string;
  ipv6_enabled?: boolean;
  udp_enabled?: boolean;
  udp_timeout?: number;
  fwmark?: number;
  route_table?: number;
  bypass_cidrs?: string[];
  drain_secs?: number;
}

export interface SplitRouting {
  enabled: boolean;
  auto_update: boolean;
  update_interval_hours: number;
  gfwlist_url?: string;
  country_mmdb_url?: string;
  geosite_url?: string;
  [key: string]: unknown;
}

export type RouteAction = 'proxy' | 'direct' | 'cf';
export type RouteStrategy = 'latency' | 'throughput';

/** 一条转发规则；可选字段缺省语义与 daemon 的 RouteRule 一致。 */
export interface RouteRule {
  host: string;
  port?: number | null;
  action: RouteAction;
  strategy?: RouteStrategy | null;
  candidates?: string[];
  test_path?: string;
  upstream?: string;
  enabled?: boolean;
  [key: string]: unknown;
}

export interface RuleRuntime {
  hits: number;
  last_ip: string | null;
  last_used: string | null;
  last_test: string | null;
}

export interface UpstreamConfig {
  name: string;
  [key: string]: unknown;
}

export interface Config {
  /** 全默认时 `tun` 段会被省略；读取时按关闭处理。 */
  tun?: TunConfig;
  split_routing?: SplitRouting;
  upstreams?: UpstreamConfig[];
  routes?: RouteRule[];
  [key: string]: unknown;
}

export interface NoticeWire {
  id: number;
  text: string;
}

export interface StateResponse {
  runtime_view: RuntimeView;
  config: Config;
  cfg_path: string;
  warnings: string[];
  config_revision: number;
  log_epoch: number;
  notices: NoticeWire[];
}

export interface ActionOutcomeWire {
  restarted: boolean;
  message: string | null;
  revision: number;
}

export interface SaveOutcomeWire {
  restarted: boolean;
  applied_live: boolean;
  revision: number;
}

export interface RuleLookupResult {
  rule: number | null;
  action: RouteAction;
  engine_running: boolean;
  source?: string | null;
  detail?: string | null;
}

export interface RulesResult {
  rules: RouteRule[];
  revision: number;
}

export interface RuleChangedResult {
  rules: RouteRule[];
  outcome: SaveOutcomeWire;
}

export interface ProtocolError {
  code: string;
  message: string;
}

/** 允许的动作；与 `proxyone-nmh` 的 `ALLOWED_ACTION_NAMES` 一致。 */
export type Action =
  | { action: 'engine_start' }
  | { action: 'engine_stop' }
  | { action: 'test_all' }
  | { action: 'set_sysproxy'; on: boolean }
  | { action: 'set_tun'; on: boolean }
  | { action: 'clear_logs' }
  | { action: 'test_rule'; idx: number }
  | { action: 'set_upstream_enabled'; index: number; on: boolean };

export type ToastTone = 'info' | 'ok' | 'warn' | 'error';

export type DisconnectReason =
  | 'daemon_not_running'
  | 'version_mismatch'
  | 'unauthorized'
  | 'io_error'
  | 'protocol_error';

export type Capability =
  | 'state'
  | 'logs'
  | 'action'
  | 'start_service'
  | 'custom_endpoint'
  | 'rules'
  | 'split_routing';

export interface HelloMessage {
  kind: 'hello';
  wire_version: number;
  host_version: string;
  capabilities: string[];
}

export interface StatusMessage {
  kind: 'status';
  state: 'connected' | 'disconnected';
  reason?: DisconnectReason | string;
  daemon_version?: string;
  daemon_instance?: number;
}

export interface StateMessage {
  kind: 'state';
  state: StateResponse;
}

export interface LogsSnapshotMessage {
  kind: 'logs_snapshot';
  epoch: number;
  entries: LogEntry[];
}

export interface StateEvent {
  type: 'state_event';
  view: RuntimeView;
}

export interface LogDeltaEvent {
  type: 'log_delta';
  epoch: number;
  seq: number;
  entries: LogEntry[];
}

export interface ConfigChangedEvent {
  type: 'config_changed';
  revision: number;
  config: Config;
  cfg_path: string;
  warnings: string[];
}

export interface ToastEvent {
  type: 'toast';
  tone: ToastTone;
  message: string;
}

export interface UpdateProgressEvent {
  type: 'update_progress';
  update: UpdateStatusWire;
}

export interface UnknownEvent {
  type: string;
  [key: string]: unknown;
}

export type ServerEvent =
  | StateEvent
  | LogDeltaEvent
  | ConfigChangedEvent
  | ToastEvent
  | UpdateProgressEvent
  | UnknownEvent;

export interface EventMessage {
  kind: 'event';
  event: ServerEvent;
}

export interface ResultMessage {
  kind: 'result';
  id: number;
  ok: boolean;
  result?: unknown;
  error?: ProtocolError;
}

export type HostMessage =
  | HelloMessage
  | StatusMessage
  | StateMessage
  | LogsSnapshotMessage
  | EventMessage
  | ResultMessage;

export type RequestKind =
  | 'ping'
  | 'get_state'
  | 'get_logs'
  | 'action'
  | 'start_service'
  | 'set_endpoint'
  | 'get_rules'
  | 'get_split_status'
  | 'split_update'
  | 'set_split_routing'
  | 'rule_lookup'
  | 'rule_add'
  | 'rule_update'
  | 'rule_delete'
  | 'rule_move'
  | 'rule_set_enabled';

export type HostResult =
  | { ok: true; result: unknown }
  | { ok: false; error: ProtocolError };

export function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

function asString(value: unknown, fallback = ''): string {
  return typeof value === 'string' ? value : fallback;
}

function asNumber(value: unknown, fallback = 0): number {
  return typeof value === 'number' && Number.isFinite(value) ? value : fallback;
}

function normalizeLogEntry(value: unknown): LogEntry | null {
  if (!isRecord(value)) return null;
  const level = asString(value.level, 'Info');
  return {
    time: asString(value.time),
    level: (['Info', 'Ok', 'Warn', 'Error'].includes(level) ? level : 'Info') as LogLevel,
    msg: asString(value.msg),
  };
}

function normalizeEntries(value: unknown): LogEntry[] {
  if (!Array.isArray(value)) return [];
  return value.map(normalizeLogEntry).filter((entry): entry is LogEntry => entry !== null);
}

/**
 * 把 Host 发来的任意 JSON 解析成已知消息；未知 `kind` 返回 `null`（静默忽略）。
 * 多出的未知字段一律忽略。
 */
export function parseHostMessage(raw: unknown): HostMessage | null {
  if (!isRecord(raw)) return null;
  if (typeof raw.kind !== 'string') return null;

  switch (raw.kind) {
    case 'hello':
      return {
        kind: 'hello',
        wire_version: asNumber(raw.wire_version),
        host_version: asString(raw.host_version),
        capabilities: Array.isArray(raw.capabilities)
          ? raw.capabilities.filter((cap): cap is string => typeof cap === 'string')
          : [],
      };
    case 'status': {
      if (raw.state !== 'connected' && raw.state !== 'disconnected') return null;
      const status: StatusMessage = { kind: 'status', state: raw.state };
      if (typeof raw.reason === 'string') status.reason = raw.reason;
      if (typeof raw.daemon_version === 'string') status.daemon_version = raw.daemon_version;
      if (typeof raw.daemon_instance === 'number') status.daemon_instance = raw.daemon_instance;
      return status;
    }
    case 'state':
      if (!isRecord(raw.state)) return null;
      return { kind: 'state', state: raw.state as unknown as StateResponse };
    case 'logs_snapshot':
      return {
        kind: 'logs_snapshot',
        epoch: asNumber(raw.epoch),
        entries: normalizeEntries(raw.entries),
      };
    case 'event':
      if (!isRecord(raw.event) || typeof raw.event.type !== 'string') return null;
      return { kind: 'event', event: raw.event as unknown as ServerEvent };
    case 'result': {
      if (typeof raw.id !== 'number') return null;
      const result: ResultMessage = {
        kind: 'result',
        id: raw.id,
        ok: raw.ok === true,
      };
      if (raw.result !== undefined) result.result = raw.result;
      if (isRecord(raw.error)) {
        result.error = {
          code: asString(raw.error.code, 'failed'),
          message: asString(raw.error.message),
        };
      }
      return result;
    }
    default:
      return null;
  }
}

export function actionOutcomeMessage(value: unknown): string | null {
  if (!isRecord(value)) return null;
  return typeof value.message === 'string' && value.message.length > 0 ? value.message : null;
}

export function startServiceMessage(value: unknown): string | null {
  return actionOutcomeMessage(value);
}
