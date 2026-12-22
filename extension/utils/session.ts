import { onBeforeUnmount, onMounted, ref, watch } from 'vue';
import { browser } from 'wxt/browser';

import { COPY } from './copy';
import { NativeConnection, classifyDisconnect, nextReconnectDelay } from './nm';
import {
  applyActionResult,
  applyHostMessage,
  applyResultError,
  applyStartServiceResult,
  beginConnecting,
  beginEndpointSwitch,
  clearToast,
  connectionLost,
  errorText,
  hasCapability,
  initialPanelState,
  shouldProcessDuringEndpointSwitch,
  showToast,
  unsupportedState,
  isSupportedPlatform,
  type EndpointSwitchPhase,
  type PanelState,
} from './panel';
import {
  loadSavedEndpoint,
  normalizeEndpointInput,
  saveSavedEndpoint,
  validateEndpointInput,
} from './settings';
import type {
  Action,
  HostMessage,
  HostResult,
  RequestKind,
  ToastTone,
} from './protocol';

export interface HostSessionHooks {
  /** 已通过 endpoint 切换过滤并写入面板状态的消息。 */
  onMessageProcessed?: (message: HostMessage, state: PanelState) => void;
}

export function useHostSession(hooks: HostSessionHooks = {}) {
  const state = ref<PanelState>(initialPanelState());
  const busy = ref(false);
  const endpointInput = ref(loadSavedEndpoint());
  const savedEndpoint = ref(endpointInput.value);
  const endpointError = ref<string | null>(null);
  const endpointBusy = ref(false);

  let connection: NativeConnection | null = null;
  let reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  let reconnectAttempt = 0;
  let toastTimer: ReturnType<typeof setTimeout> | null = null;
  let disposed = false;
  let endpointSwitchPhase: EndpointSwitchPhase = 'idle';
  let initialEndpointApplied = false;

  watch(
    () => state.value.toast?.seq,
    (seq) => {
      if (toastTimer) {
        clearTimeout(toastTimer);
        toastTimer = null;
      }
      if (seq === undefined) return;
      toastTimer = setTimeout(() => {
        toastTimer = null;
        if (!disposed) state.value = clearToast(state.value);
      }, 3_500);
    },
  );

  function clearReconnectTimer(): void {
    if (reconnectTimer) {
      clearTimeout(reconnectTimer);
      reconnectTimer = null;
    }
  }

  function scheduleReconnect(): void {
    if (disposed) return;
    clearReconnectTimer();
    const delay = nextReconnectDelay(reconnectAttempt);
    reconnectAttempt += 1;
    reconnectTimer = setTimeout(() => {
      reconnectTimer = null;
      if (!disposed) startConnection(false);
    }, delay);
  }

  function startConnection(showConnecting: boolean): void {
    if (disposed) return;
    clearReconnectTimer();
    endpointSwitchPhase = 'idle';
    initialEndpointApplied = false;
    endpointBusy.value = false;
    if (connection) {
      const old = connection;
      connection = null;
      old.disconnect();
    }
    if (showConnecting) state.value = beginConnecting(state.value);

    const conn = new NativeConnection({
      onMessage: (message) => {
        if (connection !== conn) return;
        if (message.kind === 'hello') {
          state.value = applyHostMessage(state.value, message);
          if (!initialEndpointApplied) {
            initialEndpointApplied = true;
            if (
              savedEndpoint.value &&
              hasCapability(state.value.hello, 'custom_endpoint')
            ) {
              void applyEndpointChange(savedEndpoint.value, true);
            }
          }
          return;
        }
        if (!shouldProcessDuringEndpointSwitch(endpointSwitchPhase, message.kind)) return;
        if (endpointSwitchPhase === 'awaiting_status' && message.kind === 'status') {
          endpointSwitchPhase = 'idle';
        }
        state.value = applyHostMessage(state.value, message);
        if (message.kind === 'status' && message.state === 'connected') {
          reconnectAttempt = 0;
        }
        hooks.onMessageProcessed?.(message, state.value);
      },
      onDisconnect: (message) => {
        if (connection !== conn) return;
        connection = null;
        endpointSwitchPhase = 'idle';
        initialEndpointApplied = false;
        endpointBusy.value = false;
        state.value = connectionLost(state.value, classifyDisconnect(message));
        scheduleReconnect();
      },
    });
    connection = conn;
    try {
      conn.connect();
    } catch (error) {
      if (connection !== conn) return;
      connection = null;
      endpointSwitchPhase = 'idle';
      initialEndpointApplied = false;
      endpointBusy.value = false;
      const message = error instanceof Error ? error.message : String(error);
      state.value = connectionLost(state.value, classifyDisconnect(message));
      scheduleReconnect();
    }
  }

  function clearEndpointError(): void {
    endpointError.value = null;
  }

  async function applyEndpointChange(target: string, initial = false): Promise<void> {
    if (disposed) return;
    const validationError = validateEndpointInput(target);
    if (validationError) {
      endpointError.value = validationError;
      if (initial) {
        // 已保存的旧值不合法（例如手工写入 localStorage）：清掉并按默认地址继续。
        endpointInput.value = '';
        savedEndpoint.value = '';
        saveSavedEndpoint('');
      }
      return;
    }
    const conn = connection;
    if (!conn) {
      endpointError.value = COPY.errors.noConnection;
      return;
    }
    if (endpointBusy.value || (!initial && busy.value)) return;

    const normalized = normalizeEndpointInput(target);
    const previousState = state.value;
    endpointBusy.value = true;
    endpointError.value = null;
    endpointSwitchPhase = 'requesting';
    state.value = beginEndpointSwitch(state.value);
    try {
      const result = await conn.setEndpoint(normalized);
      if (disposed || connection !== conn) return;
      if (result.ok) {
        saveSavedEndpoint(normalized);
        savedEndpoint.value = normalized;
        endpointInput.value = normalized;
        endpointSwitchPhase = 'awaiting_status';
        if (!initial) {
          state.value = showToast(
            state.value,
            'info',
            normalized ? COPY.endpoint.savedCustom : COPY.endpoint.savedDefault,
          );
        }
      } else {
        endpointSwitchPhase = 'idle';
        endpointError.value = errorText(result.error);
        if (initial) {
          // 已保存的地址被 Host 拒绝：清除设置并重连，回到默认地址。
          endpointInput.value = '';
          savedEndpoint.value = '';
          saveSavedEndpoint('');
          startConnection(false);
        } else {
          state.value = applyResultError(previousState, result.error);
        }
      }
    } finally {
      endpointBusy.value = false;
    }
  }

  function saveEndpoint(): void {
    if (endpointBusy.value || busy.value) return;
    void applyEndpointChange(endpointInput.value, false);
  }

  function resetEndpoint(): void {
    if (endpointBusy.value || busy.value) return;
    endpointInput.value = '';
    void applyEndpointChange('', false);
  }

  function retryConnection(): void {
    reconnectAttempt = 0;
    clearReconnectTimer();
    startConnection(true);
  }

  function notify(tone: ToastTone, message: string): void {
    if (disposed) return;
    state.value = showToast(state.value, tone, message);
  }

  async function sendAction(action: Action): Promise<void> {
    if (busy.value) return;
    const conn = connection;
    if (!conn) return;
    busy.value = true;
    try {
      const result = await conn.request('action', action);
      if (disposed || connection !== conn) return;
      if (result.ok) {
        state.value = applyActionResult(state.value, result.result);
      } else {
        state.value = applyResultError(state.value, result.error);
      }
    } finally {
      busy.value = false;
    }
  }

  async function startService(): Promise<void> {
    if (busy.value) return;
    const conn = connection;
    if (!conn) return;
    busy.value = true;
    try {
      const result = await conn.request('start_service');
      if (disposed || connection !== conn) return;
      if (result.ok) {
        state.value = applyStartServiceResult(state.value, result.result);
      } else {
        state.value = applyResultError(state.value, result.error);
      }
    } finally {
      busy.value = false;
    }
  }

  async function sendRequest(
    kind: RequestKind,
    fields: Record<string, unknown> = {},
  ): Promise<HostResult> {
    const conn = connection;
    if (disposed || !conn) {
      return {
        ok: false,
        error: { code: 'daemon_not_running', message: COPY.errors.noConnection },
      };
    }
    return conn.sendRequest(kind, fields);
  }

  onMounted(async () => {
    let os = 'linux';
    try {
      const info = await browser.runtime.getPlatformInfo();
      os = info.os;
    } catch {
      // 读取失败时按支持平台处理，后续连接错误会给出对应提示。
    }
    if (disposed) return;
    if (!isSupportedPlatform(os)) {
      state.value = unsupportedState(state.value);
      return;
    }
    startConnection(false);
  });

  onBeforeUnmount(() => {
    disposed = true;
    clearReconnectTimer();
    if (toastTimer) {
      clearTimeout(toastTimer);
      toastTimer = null;
    }
    const conn = connection;
    connection = null;
    conn?.disconnect();
  });

  return {
    state,
    busy,
    endpointInput,
    savedEndpoint,
    endpointError,
    endpointBusy,
    clearEndpointError,
    saveEndpoint,
    resetEndpoint,
    retryConnection,
    notify,
    sendAction,
    startService,
    sendRequest,
  };
}
