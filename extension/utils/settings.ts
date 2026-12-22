import { COPY } from './copy';

/** localStorage 中保存自定义控制通道地址的 key。 */
export const ENDPOINT_STORAGE_KEY = 'proxyone.endpoint';
/** 与 Host 的 MAX_ENDPOINT_LEN 一致。 */
export const MAX_ENDPOINT_LEN = 4096;

export interface EndpointStore {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
  removeItem(key: string): void;
}

function defaultEndpointStore(): EndpointStore | null {
  try {
    return typeof globalThis.localStorage !== 'undefined' ? globalThis.localStorage : null;
  } catch {
    return null;
  }
}

export function loadSavedEndpoint(store: EndpointStore | null = defaultEndpointStore()): string {
  if (!store) return '';
  try {
    return store.getItem(ENDPOINT_STORAGE_KEY) ?? '';
  } catch {
    return '';
  }
}

/** 空字符串会移除存储项，表示使用默认控制通道地址。 */
export function saveSavedEndpoint(
  endpoint: string,
  store: EndpointStore | null = defaultEndpointStore(),
): void {
  if (!store) return;
  try {
    if (endpoint) {
      store.setItem(ENDPOINT_STORAGE_KEY, endpoint);
    } else {
      store.removeItem(ENDPOINT_STORAGE_KEY);
    }
  } catch {
    // 隐私模式或存储不可用时只在内存中生效，不影响连接切换。
  }
}

export function normalizeEndpointInput(raw: string): string {
  return raw.trim();
}

/** Windows 命名管道前缀（接受反斜杠与正斜杠两种写法）。 */
const WINDOWS_PIPE_PREFIX = /^(\\\\\.\\pipe\\|\/\/\.\/pipe\/)/i;

/**
 * 与 Host 校验规则一致：Linux 必须是以 / 开头的绝对路径，Windows 允许
 * `\\.\pipe\...`（Rust `Path::is_absolute` 对该前缀返回 true）。
 * 空输入合法（表示默认地址）。返回文案或 null。
 */
export function validateEndpointInput(raw: string): string | null {
  const value = normalizeEndpointInput(raw);
  if (!value) return null;
  if (value.includes('\0')) return COPY.endpoint.errorNul;
  if (new TextEncoder().encode(value).length > MAX_ENDPOINT_LEN) {
    return COPY.endpoint.errorTooLong;
  }
  if (!value.startsWith('/') && !WINDOWS_PIPE_PREFIX.test(value)) {
    return COPY.endpoint.errorAbsolute;
  }
  return null;
}
