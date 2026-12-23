import { describe, expect, it } from 'vitest';

import type { HelloMessage } from '../protocol';
import {
  availableTabs,
  initialTab,
  isTabId,
  resolveActiveTab,
} from '../tabs';

function hello(capabilities: string[]): HelloMessage {
  return {
    kind: 'hello',
    wire_version: 1,
    host_version: '0.4.1',
    capabilities,
  };
}

const ALL_CAPABILITIES = ['state', 'logs', 'action', 'start_service', 'custom_endpoint', 'rules'];

describe('tabs', () => {
  it('isTabId 只接受四个标签 id', () => {
    expect(isTabId('status')).toBe(true);
    expect(isTabId('rules')).toBe(true);
    expect(isTabId('logs')).toBe(true);
    expect(isTabId('settings')).toBe(true);
    expect(isTabId('other')).toBe(false);
    expect(isTabId('')).toBe(false);
  });

  it('没有 hello 时不显示任何标签', () => {
    expect(availableTabs({ connection: 'connecting', hello: undefined })).toEqual([]);
    expect(availableTabs({ connection: 'not_installed', hello: undefined })).toEqual([]);
    expect(availableTabs({ connection: 'unsupported', hello: undefined })).toEqual([]);
    expect(availableTabs({ connection: 'disconnected', hello: undefined })).toEqual([]);
  });

  it('connected 且能力齐全时按固定顺序返回四个标签', () => {
    expect(availableTabs({ connection: 'connected', hello: hello(ALL_CAPABILITIES) })).toEqual([
      'status',
      'rules',
      'logs',
      'settings',
    ]);
  });

  it('connected 缺少 rules 能力时仍保留规则标签用于展示不支持提示', () => {
    const tabs = availableTabs({
      connection: 'connected',
      hello: hello(['state', 'logs', 'action']),
    });
    expect(tabs).toEqual(['status', 'rules', 'logs']);
  });

  it('connected 缺少 custom_endpoint 时隐藏设置标签', () => {
    const tabs = availableTabs({
      connection: 'connected',
      hello: hello(['state', 'logs', 'action', 'start_service', 'rules']),
    });
    expect(tabs).toEqual(['status', 'rules', 'logs']);
  });

  it('connected 仅 daemon 支持 split_routing 时也保留设置标签', () => {
    const tabs = availableTabs({
      connection: 'connected',
      hello: hello(['state', 'logs', 'action', 'start_service', 'rules', 'split_routing']),
    });
    expect(tabs).toEqual(['status', 'rules', 'logs', 'settings']);
    expect(
      availableTabs({
        connection: 'disconnected',
        hello: hello(['state', 'logs', 'action', 'split_routing']),
      }),
    ).toEqual(['status', 'settings']);
  });

  it('connected 缺少 state 时只展示有能力的标签', () => {
    const tabs = availableTabs({
      connection: 'connected',
      hello: hello(['logs', 'rules']),
    });
    expect(tabs).toEqual(['rules', 'logs']);
  });

  it('disconnected 且保留 hello 时仅展示状态与可用设置', () => {
    expect(
      availableTabs({ connection: 'disconnected', hello: hello(ALL_CAPABILITIES) }),
    ).toEqual(['status', 'settings']);
    expect(
      availableTabs({
        connection: 'disconnected',
        hello: hello(['state', 'logs', 'action', 'start_service', 'rules']),
      }),
    ).toEqual(['status']);
  });

  it('connecting（含切换地址期间）不显示标签外壳', () => {
    expect(
      availableTabs({ connection: 'connecting', hello: hello(ALL_CAPABILITIES) }),
    ).toEqual([]);
  });

  it('initialTab 优先规则标签', () => {
    expect(initialTab(['status', 'rules', 'logs', 'settings'])).toBe('rules');
    expect(initialTab(['status', 'logs'])).toBe('status');
    expect(initialTab([])).toBeNull();
  });

  it('resolveActiveTab 保留可用标签并回退到第一个可用标签', () => {
    const available: Array<'status' | 'rules' | 'logs' | 'settings'> = [
      'status',
      'rules',
      'logs',
      'settings',
    ];
    expect(resolveActiveTab('logs', available)).toBe('logs');
    expect(resolveActiveTab('rules', ['status', 'settings'])).toBe('status');
    expect(resolveActiveTab(null, available)).toBe('status');
    expect(resolveActiveTab('logs', [])).toBeNull();
  });
});
