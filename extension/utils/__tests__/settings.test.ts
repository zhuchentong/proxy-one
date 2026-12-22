import { describe, expect, it } from 'vitest';

import { COPY } from '../copy';
import {
  ENDPOINT_STORAGE_KEY,
  loadSavedEndpoint,
  MAX_ENDPOINT_LEN,
  normalizeEndpointInput,
  saveSavedEndpoint,
  validateEndpointInput,
  type EndpointStore,
} from '../settings';

class MemoryStore implements EndpointStore {
  values = new Map<string, string>();

  getItem(key: string): string | null {
    return this.values.get(key) ?? null;
  }

  setItem(key: string, value: string): void {
    this.values.set(key, value);
  }

  removeItem(key: string): void {
    this.values.delete(key);
  }
}

describe('控制通道地址设置存储', () => {
  it('读写 localStorage key，空字符串会移除存储项', () => {
    const store = new MemoryStore();
    expect(loadSavedEndpoint(store)).toBe('');

    saveSavedEndpoint('/tmp/proxyone/control.sock', store);
    expect(store.getItem(ENDPOINT_STORAGE_KEY)).toBe('/tmp/proxyone/control.sock');
    expect(loadSavedEndpoint(store)).toBe('/tmp/proxyone/control.sock');

    saveSavedEndpoint('', store);
    expect(store.getItem(ENDPOINT_STORAGE_KEY)).toBeNull();
    expect(loadSavedEndpoint(store)).toBe('');
  });

  it('存储不可用或抛出异常时不崩溃', () => {
    const throwing: EndpointStore = {
      getItem() {
        throw new Error('denied');
      },
      setItem() {
        throw new Error('denied');
      },
      removeItem() {
        throw new Error('denied');
      },
    };
    expect(loadSavedEndpoint(throwing)).toBe('');
    expect(() => saveSavedEndpoint('/tmp/x.sock', throwing)).not.toThrow();
    expect(loadSavedEndpoint(null)).toBe('');
    expect(() => saveSavedEndpoint('/tmp/x.sock', null)).not.toThrow();
  });
});

describe('控制通道地址输入校验', () => {
  it('去除首尾空白，空串表示使用默认地址', () => {
    expect(normalizeEndpointInput('  /tmp/x.sock  ')).toBe('/tmp/x.sock');
    expect(validateEndpointInput('')).toBeNull();
    expect(validateEndpointInput('   ')).toBeNull();
  });

  it('接受绝对路径，拒绝相对路径与 NUL', () => {
    expect(validateEndpointInput('/tmp/proxyone/control.sock')).toBeNull();
    expect(validateEndpointInput('relative/control.sock')).toBe(COPY.endpoint.errorAbsolute);
    expect(validateEndpointInput('/tmp/a\0b')).toBe(COPY.endpoint.errorNul);
  });

  it('Windows：接受命名管道路径，拒绝普通盘符相对路径', () => {
    expect(validateEndpointInput('\\\\.\\pipe\\proxyone-S-1-5-21-1')).toBeNull();
    expect(validateEndpointInput('//./pipe/proxyone-S-1-5-21-1')).toBeNull();
    expect(validateEndpointInput('pipe\\proxyone')).toBe(COPY.endpoint.errorAbsolute);
    expect(validateEndpointInput('C:relative')).toBe(COPY.endpoint.errorAbsolute);
    expect(validateEndpointInput('\\\\.\\pipe\\a\0b')).toBe(COPY.endpoint.errorNul);
  });

  it('拒绝超过 4096 字节的地址', () => {
    const longPath = `/${'a'.repeat(MAX_ENDPOINT_LEN)}`;
    expect(validateEndpointInput(longPath)).toBe(COPY.endpoint.errorTooLong);
    const exactPath = `/${'a'.repeat(MAX_ENDPOINT_LEN - 1)}`;
    expect(validateEndpointInput(exactPath)).toBeNull();
  });
});
