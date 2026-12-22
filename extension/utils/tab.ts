import { browser } from 'wxt/browser';

import { normalizeHost } from './rules';

export interface ActiveSite {
  host: string;
  port: number;
}

interface TabLike {
  url?: string;
}

export type ActiveTabQuery = () => Promise<TabLike[]>;

const defaultQuery: ActiveTabQuery = async () => {
  const tabs = await browser.tabs.query({ active: true, currentWindow: true });
  return tabs.map((tab) => ({ url: tab.url }));
};

/** 从 http(s) URL 提取站点 host 与端口；其他协议或无效 URL 返回 null。 */
export function parseSiteUrl(rawUrl: string | undefined): ActiveSite | null {
  if (!rawUrl) return null;
  let url: URL;
  try {
    url = new URL(rawUrl);
  } catch {
    return null;
  }
  if (url.protocol !== 'http:' && url.protocol !== 'https:') return null;
  const host = normalizeHost(url.hostname);
  if (!host) return null;
  const port = url.port
    ? Number(url.port)
    : url.protocol === 'https:'
      ? 443
      : 80;
  if (!Number.isInteger(port) || port < 1 || port > 65535) return null;
  return { host, port };
}

/** 点击插件图标时读取当前标签页站点；失败时安静回退为 null。 */
export async function readActiveSite(query: ActiveTabQuery = defaultQuery): Promise<ActiveSite | null> {
  try {
    const tabs = await query();
    return parseSiteUrl(tabs[0]?.url);
  } catch {
    return null;
  }
}
