import { browser } from 'wxt/browser';

import { COPY } from './copy';
import {
  parseHostMessage,
  type Action,
  type HostMessage,
  type HostResult,
  type ProtocolError,
  type RequestKind,
} from './protocol';

/** 与 `proxyone-nmh` 的 `HOST_NAME` 一致。 */
export const NATIVE_HOST_NAME = 'com.zhuchentong.proxyone';

/** 只用到 Port 的最小接口，方便单测注入假端口。 */
export interface NativePort {
  postMessage(message: unknown): void;
  disconnect(): void;
  onMessage: { addListener(listener: (message: unknown) => void): void };
  onDisconnect: { addListener(listener: () => void): void };
}

export interface NativeConnectionHandlers {
  onMessage(message: HostMessage): void;
  onDisconnect(message: string | undefined): void;
}

export interface NativeConnectionOptions {
  connectNative?: (host: string) => NativePort;
  readLastError?: () => string | undefined;
}

function defaultReadLastError(): string | undefined {
  try {
    const runtime = browser.runtime as unknown as { lastError?: { message?: string } };
    return runtime.lastError?.message;
  } catch {
    return undefined;
  }
}

const NOT_INSTALLED_PATTERN =
  /(?:specified native messaging host not found|native messaging host .+ (?:is )?not found|failed to start native messaging host|could not (?:find|start) native messaging host|cannot (?:find|start) native messaging host)/i;

/** 连接 Host 失败时按 lastError 文案归类：找不到 Host / 无法启动 → not_installed，其余 → disconnected。 */
export function classifyDisconnect(message: string | undefined): 'not_installed' | 'disconnected' {
  if (!message) return 'disconnected';
  return NOT_INSTALLED_PATTERN.test(message) ? 'not_installed' : 'disconnected';
}

/** 面板打开期间的重连退避：1 s、2 s、5 s 封顶。 */
export function nextReconnectDelay(attempt: number): number {
  if (attempt <= 0) return 1_000;
  if (attempt === 1) return 2_000;
  return 5_000;
}

export class NativeConnection {
  private readonly connectNative: (host: string) => NativePort;
  private readonly readLastError: () => string | undefined;
  private port: NativePort | null = null;
  private nextId = 1;
  private pending = new Map<number, (result: HostResult) => void>();
  private closed = false;

  constructor(
    private readonly handlers: NativeConnectionHandlers,
    options: NativeConnectionOptions = {},
  ) {
    this.connectNative =
      options.connectNative ??
      ((host) => browser.runtime.connectNative(host) as unknown as NativePort);
    this.readLastError = options.readLastError ?? defaultReadLastError;
  }

  connect(): void {
    if (this.port || this.closed) return;
    const port = this.connectNative(NATIVE_HOST_NAME);
    this.port = port;
    port.onMessage.addListener((raw) => {
      if (this.port !== port) return;
      this.handleRaw(raw);
    });
    port.onDisconnect.addListener(() => {
      if (this.port !== port) return;
      this.handlePortDisconnect();
    });
  }

  disconnect(): void {
    if (this.closed) return;
    this.closed = true;
    const port = this.port;
    this.port = null;
    this.failPending({ code: 'daemon_not_running', message: COPY.errors.connectionLost });
    if (port) {
      try {
        port.disconnect();
      } catch {
        // 端口已经断开时忽略。
      }
    }
  }

  request(kind: Exclude<RequestKind, 'set_endpoint'>, payload?: Action): Promise<HostResult> {
    if (this.closed || !this.port) {
      return Promise.resolve({
        ok: false,
        error: { code: 'daemon_not_running', message: COPY.errors.noConnection },
      });
    }
    const message: Record<string, unknown> = { kind, id: 0 };
    if (payload !== undefined) message.payload = payload;
    return this.send(message);
  }

  /** 发送自定义 Host 请求，字段直接合并到顶层（用于规则管理请求）。 */
  sendRequest(kind: RequestKind, fields: Record<string, unknown> = {}): Promise<HostResult> {
    if (this.closed || !this.port) {
      return Promise.resolve({
        ok: false,
        error: { code: 'daemon_not_running', message: COPY.errors.noConnection },
      });
    }
    return this.send({ ...fields, kind, id: 0 });
  }

  /** 设置/恢复控制通道地址；`endpoint` 为空字符串表示恢复 Host 默认地址。 */
  setEndpoint(endpoint: string): Promise<HostResult> {
    if (this.closed || !this.port) {
      return Promise.resolve({
        ok: false,
        error: { code: 'daemon_not_running', message: COPY.errors.noConnection },
      });
    }
    return this.send({ kind: 'set_endpoint', id: 0, endpoint });
  }

  private send(message: Record<string, unknown>): Promise<HostResult> {
    const id = this.nextId++;
    message.id = id;
    return new Promise<HostResult>((resolve) => {
      this.pending.set(id, resolve);
      try {
        this.port?.postMessage(message);
      } catch (error) {
        this.pending.delete(id);
        resolve({
          ok: false,
          error: {
            code: 'daemon_not_running',
            message: error instanceof Error ? error.message : COPY.errors.noConnection,
          },
        });
      }
    });
  }

  private handleRaw(raw: unknown): void {
    const message = parseHostMessage(raw);
    if (!message) return;
    if (message.kind === 'result') {
      const resolve = this.pending.get(message.id);
      if (!resolve) return;
      this.pending.delete(message.id);
      if (message.ok) {
        resolve({ ok: true, result: message.result });
      } else {
        resolve({
          ok: false,
          error: message.error ?? { code: 'failed', message: COPY.errors.actionFailed },
        });
      }
      return;
    }
    this.handlers.onMessage(message);
  }

  private handlePortDisconnect(): void {
    this.port = null;
    const message = this.readLastError();
    this.failPending({ code: 'daemon_not_running', message: COPY.errors.connectionLost });
    this.handlers.onDisconnect(message);
  }

  private failPending(error: ProtocolError): void {
    const pending = [...this.pending.values()];
    this.pending.clear();
    for (const resolve of pending) resolve({ ok: false, error });
  }
}
