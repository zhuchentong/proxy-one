import { describe, expect, it } from 'vitest';

import { parseSiteUrl, readActiveSite } from '../tab';

describe('当前标签页站点解析', () => {
  it('提取 http/https 的 host 与默认/自定义端口', () => {
    expect(parseSiteUrl('https://Example.COM./path?x=1')).toEqual({
      host: 'example.com',
      port: 443,
    });
    expect(parseSiteUrl('http://example.com/')).toEqual({ host: 'example.com', port: 80 });
    expect(parseSiteUrl('https://example.com:8443/a')).toEqual({
      host: 'example.com',
      port: 8443,
    });
    expect(parseSiteUrl('http://[::1]:8080/')).toEqual({ host: '::1', port: 8080 });
  });

  it('忽略非 http(s) 与非法 URL', () => {
    expect(parseSiteUrl('chrome://extensions/')).toBeNull();
    expect(parseSiteUrl('file:///tmp/a')).toBeNull();
    expect(parseSiteUrl('not a url')).toBeNull();
    expect(parseSiteUrl(undefined)).toBeNull();
    expect(parseSiteUrl('')).toBeNull();
  });

  it('readActiveSite 只取第一个标签页并在失败时回退 null', async () => {
    expect(await readActiveSite(async () => [{ url: 'https://a.com/x' }, { url: 'https://b.com' }])).toEqual({
      host: 'a.com',
      port: 443,
    });
    expect(await readActiveSite(async () => [{ url: 'chrome://newtab' }])).toBeNull();
    expect(await readActiveSite(async () => [])).toBeNull();
    expect(
      await readActiveSite(async () => {
        throw new Error('no permission');
      }),
    ).toBeNull();
  });
});
