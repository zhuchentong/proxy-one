import { hasCapability, type ConnectionState, type PanelState } from './panel';

export type TabId = 'status' | 'rules' | 'logs' | 'settings';

export const TAB_IDS: readonly TabId[] = ['status', 'rules', 'logs', 'settings'];

export interface TabItem {
  id: TabId;
  label: string;
  badge?: string | number;
}

export interface TabAvailabilityInput {
  connection: ConnectionState;
  hello: PanelState['hello'];
}

export function isTabId(value: string): value is TabId {
  return (TAB_IDS as readonly string[]).includes(value);
}

/**
 * 计算当前连接状态下可展示的标签：
 * - 无 hello（未安装、Host 断开、初始连接等）不显示标签外壳；
 * - connected 且存在 hello 时始终保留「规则」（缺少能力时在标签内展示不支持提示）；
 * - disconnected 且保留 hello（Host 存活、daemon 不可达）仅展示「状态」与可用的「设置」。
 */
export function availableTabs({ connection, hello }: TabAvailabilityInput): TabId[] {
  if (!hello) return [];
  if (connection === 'disconnected') {
    const tabs: TabId[] = ['status'];
    if (hasCapability(hello, 'custom_endpoint') || hasCapability(hello, 'split_routing'))
      tabs.push('settings');
    return tabs;
  }
  if (connection !== 'connected') return [];
  const tabs: TabId[] = [];
  if (hasCapability(hello, 'state')) tabs.push('status');
  tabs.push('rules');
  if (hasCapability(hello, 'logs')) tabs.push('logs');
  if (hasCapability(hello, 'custom_endpoint') || hasCapability(hello, 'split_routing'))
      tabs.push('settings');
  return tabs;
}

/** 首次进入外壳时的默认标签：优先「规则」（当前站点首屏），否则回退到第一个可用标签。 */
export function initialTab(available: readonly TabId[]): TabId | null {
  if (available.includes('rules')) return 'rules';
  return available[0] ?? null;
}

/** 当前标签仍可用则保留，否则按 状态 → 规则 → 日志 → 设置 的顺序回退。 */
export function resolveActiveTab(
  preferred: TabId | null,
  available: readonly TabId[],
): TabId | null {
  if (preferred && available.includes(preferred)) return preferred;
  return available[0] ?? null;
}
