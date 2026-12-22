import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { browser } from 'wxt/browser';
import { fakeBrowser } from 'wxt/testing/fake-browser';

import { COPY } from '../copy';
import {
  classifyDisconnect,
  NATIVE_HOST_NAME,
  NativeConnection,
  nextReconnectDelay,
  type NativePort,
} from '../nm';
import type { HostMessage } from '../protocol';

class FakePort implements NativePort {
  messages: unknown[] = [];
  disconnected = false;
  messageListeners: Array<(message: unknown) => void> = [];
  disconnectListeners: Array<() => void> = [];

  onMessage = {
    addListener: (listener: (message: unknown) => void) => {
      this.messageListeners.push(listener);
    },
  };

  onDisconnect = {
    addListener: (listener: () => void) => {
      this.disconnectListeners.push(listener);
    },
  };

  postMessage(message: unknown): void {
    this.messages.push(message);
  }

  disconnect(): void {
    this.disconnected = true;
  }

  deliver(message: unknown): void {
    for (const listener of [...this.messageListeners]) listener(message);
  }

  drop(): void {
    for (const listener of [...this.disconnectListeners]) listener();
  }
}

function makeHandlers() {
  const messages: HostMessage[] = [];
  const disconnects: Array<string | undefined> = [];
  return {
    messages,
    disconnects,
    handlers: {
      onMessage: (message: HostMessage) => messages.push(message),
      onDisconnect: (message: string | undefined) => disconnects.push(message),
    },
  };
}

describe('连接状态归类', () => {
  it('区分找不到 Host / 无法启动与其他断开原因', () => {
    expect(classifyDisconnect('Specified native messaging host not found.')).toBe('not_installed');
    expect(classifyDisconnect('Failed to start native messaging host.')).toBe('not_installed');
    expect(classifyDisconnect('Native messaging host com.zhuchentong.proxyone not found.')).toBe(
      'not_installed',
    );
    expect(classifyDisconnect('Native messaging host has exited.')).toBe('disconnected');
    expect(classifyDisconnect('Access to the specified native messaging host is forbidden.')).toBe(
      'disconnected',
    );
    expect(classifyDisconnect('')).toBe('disconnected');
    expect(classifyDisconnect(undefined)).toBe('disconnected');
  });

  it('重连退避为 1 s、2 s、5 s 封顶', () => {
    expect(nextReconnectDelay(0)).toBe(1_000);
    expect(nextReconnectDelay(1)).toBe(2_000);
    expect(nextReconnectDelay(2)).toBe(5_000);
    expect(nextReconnectDelay(3)).toBe(5_000);
    expect(nextReconnectDelay(99)).toBe(5_000);
  });
});

describe('NativeConnection', () => {
  let port: FakePort;

  beforeEach(() => {
    fakeBrowser.reset();
    port = new FakePort();
  });

  afterEach(() => {
    (browser.runtime as unknown as { lastError?: unknown }).lastError = undefined;
    vi.restoreAllMocks();
  });

  it('通过 browser.runtime.connectNative 连接标准 Host 名，并转发已知消息、忽略未知 kind', () => {
    const spy = vi
      .spyOn(browser.runtime as unknown as { connectNative: (host: string) => unknown }, 'connectNative')
      .mockReturnValue(port as unknown as never);
    const { handlers, messages } = makeHandlers();
    const connection = new NativeConnection(handlers);

    connection.connect();
    expect(spy).toHaveBeenCalledWith(NATIVE_HOST_NAME);
    expect(NATIVE_HOST_NAME).toBe('com.zhuchentong.proxyone');

    port.deliver({
      kind: 'hello',
      wire_version: 1,
      host_version: '0.4.0',
      capabilities: ['state', 'logs', 'action'],
      extra: 'ignored',
    });
    port.deliver({ kind: 'future_kind', value: 1 });
    port.deliver({ kind: 'event', event: { type: 'future_event' } });
    port.deliver('not json object');

    expect(messages).toHaveLength(2);
    expect(messages[0]).toMatchObject({
      kind: 'hello',
      capabilities: ['state', 'logs', 'action'],
    });
    expect(messages[1]).toEqual({ kind: 'event', event: { type: 'future_event' } });
  });

  it('request 携带 payload 并按 id 配对 result，失败结果返回 error', async () => {
    const { handlers } = makeHandlers();
    const connection = new NativeConnection(handlers, { connectNative: () => port });
    connection.connect();

    const success = connection.request('action', { action: 'set_sysproxy', on: true });
    expect(port.messages[0]).toEqual({
      kind: 'action',
      id: 1,
      payload: { action: 'set_sysproxy', on: true },
    });
    port.deliver({ kind: 'result', id: 2, ok: true, result: 'wrong id ignored' });
    port.deliver({
      kind: 'result',
      id: 1,
      ok: true,
      result: { restarted: false, message: '已切换', revision: 2 },
      extra: 'ignored',
    });
    await expect(success).resolves.toEqual({
      ok: true,
      result: { restarted: false, message: '已切换', revision: 2 },
    });

    const failure = connection.request('start_service');
    expect(port.messages[1]).toEqual({ kind: 'start_service', id: 2 });
    port.deliver({
      kind: 'result',
      id: 2,
      ok: false,
      error: { code: 'failed', message: 'systemctl 启动失败' },
    });
    await expect(failure).resolves.toEqual({
      ok: false,
      error: { code: 'failed', message: 'systemctl 启动失败' },
    });
  });

  it('setEndpoint 发送顶层 endpoint 字段并按 id 配对 result', async () => {
    const { handlers } = makeHandlers();
    const connection = new NativeConnection(handlers, { connectNative: () => port });
    connection.connect();

    const success = connection.setEndpoint('/tmp/isolated/control.sock');
    expect(port.messages[0]).toEqual({
      kind: 'set_endpoint',
      id: 1,
      endpoint: '/tmp/isolated/control.sock',
    });
    port.deliver({ kind: 'result', id: 1, ok: true, result: { endpoint: '/tmp/isolated/control.sock' } });
    await expect(success).resolves.toEqual({
      ok: true,
      result: { endpoint: '/tmp/isolated/control.sock' },
    });

    const failure = connection.setEndpoint('relative/control.sock');
    expect(port.messages[1]).toEqual({
      kind: 'set_endpoint',
      id: 2,
      endpoint: 'relative/control.sock',
    });
    port.deliver({
      kind: 'result',
      id: 2,
      ok: false,
      error: { code: 'failed', message: '控制通道地址必须是绝对路径' },
    });
    await expect(failure).resolves.toEqual({
      ok: false,
      error: { code: 'failed', message: '控制通道地址必须是绝对路径' },
    });
  });

  it('端口断开时读取 lastError、以失败结束挂起请求并回调 onDisconnect', async () => {
    const { handlers, disconnects } = makeHandlers();
    const connection = new NativeConnection(handlers, { connectNative: () => port });
    connection.connect();
    const pending = connection.request('get_state');

    (browser.runtime as unknown as { lastError?: { message?: string } }).lastError = {
      message: 'Specified native messaging host not found.',
    };
    port.drop();

    expect(disconnects).toEqual(['Specified native messaging host not found.']);
    await expect(pending).resolves.toEqual({
      ok: false,
      error: { code: 'daemon_not_running', message: COPY.errors.connectionLost },
    });
  });

  it('主动 disconnect 关闭端口并结束挂起请求，不触发 onDisconnect 回调', async () => {
    const { handlers, disconnects } = makeHandlers();
    const connection = new NativeConnection(handlers, { connectNative: () => port });
    connection.connect();
    const pending = connection.request('get_state');

    connection.disconnect();
    expect(port.disconnected).toBe(true);
    expect(disconnects).toEqual([]);
    await expect(pending).resolves.toEqual({
      ok: false,
      error: { code: 'daemon_not_running', message: COPY.errors.connectionLost },
    });

    const afterClose = connection.request('ping');
    await expect(afterClose).resolves.toEqual({
      ok: false,
      error: { code: 'daemon_not_running', message: COPY.errors.noConnection },
    });
  });

  it('sendRequest 把字段合并在顶层并配对 result，未连接时立即失败', async () => {
    const { handlers } = makeHandlers();
    const disconnected = new NativeConnection(handlers, { connectNative: () => port });
    await expect(
      disconnected.sendRequest('rule_lookup', { host: 'example.com', port: 443 }),
    ).resolves.toEqual({
      ok: false,
      error: { code: 'daemon_not_running', message: COPY.errors.noConnection },
    });

    const connection = new NativeConnection(handlers, { connectNative: () => port });
    connection.connect();
    const pending = connection.sendRequest('rule_add', {
      base_revision: 3,
      rule: { host: 'example.com', action: 'cf' },
      position: 0,
    });
    expect(port.messages[0]).toEqual({
      kind: 'rule_add',
      id: 1,
      base_revision: 3,
      rule: { host: 'example.com', action: 'cf' },
      position: 0,
    });
    port.deliver({
      kind: 'result',
      id: 1,
      ok: true,
      result: {
        rules: [{ host: 'example.com', action: 'cf' }],
        outcome: { restarted: false, applied_live: true, revision: 4 },
      },
    });
    await expect(pending).resolves.toEqual({
      ok: true,
      result: {
        rules: [{ host: 'example.com', action: 'cf' }],
        outcome: { restarted: false, applied_live: true, revision: 4 },
      },
    });
  });
});
