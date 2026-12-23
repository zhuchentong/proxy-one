import { COPY } from './copy';
import {
  isRecord,
  type RouteAction,
  type RouteRule,
  type RouteStrategy,
  type RuleChangedResult,
  type RuleLookupResult,
  type RulesResult,
  type SaveOutcomeWire,
} from './protocol';

export const ROUTE_ACTIONS: readonly RouteAction[] = ['proxy', 'direct', 'cf'];
export const ROUTE_STRATEGIES: readonly RouteStrategy[] = ['latency', 'throughput'];

export interface RuleForm {
  host: string;
  port: string;
  action: RouteAction;
  strategy: '' | RouteStrategy;
  candidates: string;
  test_path: string;
  upstream: string;
  enabled: boolean;
}

export type RuleFormBuild =
  | { ok: true; rule: RouteRule }
  | { ok: false; error: string };

export type QuickRuleDecision =
  | { kind: 'noop' }
  | { kind: 'update'; index: number; rule: RouteRule }
  | { kind: 'add'; rule: RouteRule };

function isRouteAction(value: unknown): value is RouteAction {
  return value === 'proxy' || value === 'direct' || value === 'cf';
}

function isRouteStrategy(value: unknown): value is RouteStrategy {
  return value === 'latency' || value === 'throughput';
}

/** 与 daemon `normalize_host` 一致：小写、去尾点、去 IPv6 方括号。 */
export function normalizeHost(host: string): string {
  return host
    .trim()
    .toLowerCase()
    .replace(/\.+$/, '')
    .replace(/^\[/, '')
    .replace(/\]$/, '');
}

export function parseRule(raw: unknown): RouteRule | null {
  if (!isRecord(raw) || typeof raw.host !== 'string' || raw.host.trim() === '') return null;
  const rule: RouteRule = {
    ...raw,
    host: raw.host,
    action: isRouteAction(raw.action) ? raw.action : 'proxy',
  };
  if (typeof raw.port === 'number' && Number.isInteger(raw.port) && raw.port > 0) {
    rule.port = raw.port;
  } else {
    delete rule.port;
  }
  if (isRouteStrategy(raw.strategy)) {
    rule.strategy = raw.strategy;
  } else {
    delete rule.strategy;
  }
  if (Array.isArray(raw.candidates)) {
    rule.candidates = raw.candidates.filter((item): item is string => typeof item === 'string');
  } else {
    delete rule.candidates;
  }
  if (typeof raw.test_path === 'string' && raw.test_path !== '') {
    rule.test_path = raw.test_path;
  } else {
    delete rule.test_path;
  }
  if (typeof raw.upstream === 'string' && raw.upstream !== '') {
    rule.upstream = raw.upstream;
  } else {
    delete rule.upstream;
  }
  if (typeof raw.enabled === 'boolean') {
    rule.enabled = raw.enabled;
  } else {
    delete rule.enabled;
  }
  return rule;
}

export function parseRules(raw: unknown): RouteRule[] {
  if (!Array.isArray(raw)) return [];
  return raw.map(parseRule).filter((rule): rule is RouteRule => rule !== null);
}

export function parseRulesResult(raw: unknown): RulesResult | null {
  if (!isRecord(raw)) return null;
  if (!Array.isArray(raw.rules) || typeof raw.revision !== 'number') return null;
  return { rules: parseRules(raw.rules), revision: raw.revision };
}

export function parseRuleChangedResult(raw: unknown): RuleChangedResult | null {
  if (!isRecord(raw) || !Array.isArray(raw.rules) || !isRecord(raw.outcome)) return null;
  const outcome = raw.outcome;
  if (typeof outcome.revision !== 'number') return null;
  const parsedOutcome: SaveOutcomeWire = {
    restarted: outcome.restarted === true,
    applied_live: outcome.applied_live === true,
    revision: outcome.revision,
  };
  return { rules: parseRules(raw.rules), outcome: parsedOutcome };
}

export function parseLookupResult(raw: unknown): RuleLookupResult | null {
  if (!isRecord(raw)) return null;
  if (!isRouteAction(raw.action)) return null;
  const rule =
    typeof raw.rule === 'number' && Number.isInteger(raw.rule) && raw.rule >= 0 ? raw.rule : null;
  const result: RuleLookupResult = {
    rule,
    action: raw.action,
    engine_running: raw.engine_running === true,
  };
  if (typeof raw.source === 'string' && raw.source) result.source = raw.source;
  if (typeof raw.detail === 'string' && raw.detail) result.detail = raw.detail;
  return result;
}

export function formFromRule(rule: RouteRule): RuleForm {
  return {
    host: rule.host,
    port: typeof rule.port === 'number' ? String(rule.port) : '',
    action: rule.action,
    strategy: isRouteStrategy(rule.strategy) ? rule.strategy : '',
    candidates: Array.isArray(rule.candidates) ? rule.candidates.join('\n') : '',
    test_path: typeof rule.test_path === 'string' ? rule.test_path : '/',
    upstream: typeof rule.upstream === 'string' ? rule.upstream : '',
    enabled: rule.enabled !== false,
  };
}

function emptyRule(host: string, action: RouteAction): RouteRule {
  return {
    host,
    action,
    candidates: [],
    test_path: '/',
    enabled: true,
  };
}

export function ruleAction(rule: RouteRule | undefined): RouteAction {
  return rule && isRouteAction(rule.action) ? rule.action : 'proxy';
}

export function ruleEnabled(rule: RouteRule | undefined): boolean {
  return rule?.enabled !== false;
}

export function ruleCandidates(rule: RouteRule): string[] {
  return Array.isArray(rule.candidates)
    ? rule.candidates.filter((item): item is string => typeof item === 'string')
    : [];
}

export function ruleTestPath(rule: RouteRule): string {
  return typeof rule.test_path === 'string' && rule.test_path ? rule.test_path : '/';
}

export function ruleUpstream(rule: RouteRule): string {
  return typeof rule.upstream === 'string' ? rule.upstream : '';
}

export function ruleStrategy(rule: RouteRule): RouteStrategy | null {
  return isRouteStrategy(rule.strategy) ? rule.strategy : null;
}

export function ruleHostLabel(rule: RouteRule): string {
  return typeof rule.port === 'number' ? `${rule.host}:${rule.port}` : rule.host;
}

export function ruleDetail(rule: RouteRule): string {
  switch (ruleAction(rule)) {
    case 'direct':
      return '';
    case 'proxy': {
      const upstream = ruleUpstream(rule).trim();
      return upstream ? COPY.rules.upstreamPrefix(upstream) : COPY.rules.proxyChain;
    }
    case 'cf': {
      const strategy = ruleStrategy(rule);
      const strategyLabel = strategy
        ? (COPY.rules.strategies[strategy] ?? strategy)
        : COPY.rules.strategyInherit;
      const candidates = ruleCandidates(rule).length;
      return candidates > 0
        ? `${strategyLabel} · ${COPY.rules.candidatesCount(candidates)}`
        : strategyLabel;
    }
  }
}

function isIPv4(text: string): boolean {
  const parts = text.split('.');
  if (parts.length !== 4) return false;
  return parts.every((part) => /^\d{1,3}$/.test(part) && Number(part) <= 255);
}

function isIPv6(text: string): boolean {
  if (!text.includes(':') || !/^[0-9a-fA-F:.]+$/.test(text)) return false;
  try {
    new URL(`http://[${text}]/`);
    return true;
  } catch {
    return false;
  }
}

export function isValidIp(text: string): boolean {
  return isIPv4(text) || isIPv6(text);
}

function parseCandidates(raw: string): { ok: true; values: string[] } | { ok: false; error: string } {
  const values: string[] = [];
  const seen = new Set<string>();
  for (const part of raw.split(/[,\s;，；]+/u)) {
    const text = part.trim();
    if (!text) continue;
    if (!isValidIp(text)) {
      return { ok: false, error: COPY.rules.validation.candidateInvalid(text) };
    }
    const key = text.toLowerCase();
    if (seen.has(key)) continue;
    seen.add(key);
    values.push(text);
  }
  return { ok: true, values };
}

export function buildRuleFromForm(
  form: RuleForm,
  base: RouteRule | undefined,
  upstreamNames: readonly string[],
): RuleFormBuild {
  const rawHost = form.host.trim();
  if (!rawHost) return { ok: false, error: COPY.rules.validation.hostRequired };
  if (/[\/:\s]/.test(rawHost)) {
    return { ok: false, error: COPY.rules.validation.hostInvalid };
  }
  if (!isRouteAction(form.action)) {
    return { ok: false, error: COPY.rules.validation.actionInvalid };
  }
  const host = normalizeHost(rawHost);
  if (form.action === 'cf' && host.includes('*')) {
    return { ok: false, error: COPY.rules.validation.cfWildcard };
  }

  let port: number | undefined;
  const rawPort = form.port.trim();
  if (rawPort) {
    if (!/^\d+$/.test(rawPort)) {
      return { ok: false, error: COPY.rules.validation.portInvalid };
    }
    port = Number(rawPort);
    if (port < 1 || port > 65535) {
      return { ok: false, error: COPY.rules.validation.portInvalid };
    }
  }

  let strategy: RouteStrategy | undefined;
  const rawStrategy = form.strategy.trim();
  if (rawStrategy) {
    if (!isRouteStrategy(rawStrategy)) {
      return { ok: false, error: COPY.rules.validation.strategyInvalid };
    }
    strategy = rawStrategy;
  }

  const upstream = form.upstream.trim();
  if (
    form.action === 'proxy' &&
    upstream &&
    !upstreamNames.includes(upstream)
  ) {
    return { ok: false, error: COPY.rules.validation.upstreamMissing(upstream) };
  }

  const parsedCandidates = parseCandidates(form.candidates);
  if (!parsedCandidates.ok) return parsedCandidates;

  let testPath = form.test_path.trim();
  if (!testPath) {
    testPath = '/';
  } else if (!testPath.startsWith('/')) {
    return { ok: false, error: COPY.rules.validation.testPathInvalid };
  }

  // 展开原规则以保留未知字段与当前动作不展示的字段。
  const rule: RouteRule = {
    ...(base ?? {}),
    host,
    action: form.action,
    candidates: parsedCandidates.values,
    test_path: testPath,
    enabled: form.enabled,
  };
  if (port !== undefined) {
    rule.port = port;
  } else {
    delete rule.port;
  }
  if (strategy !== undefined) {
    rule.strategy = strategy;
  } else {
    delete rule.strategy;
  }
  if (upstream) {
    rule.upstream = upstream;
  } else {
    delete rule.upstream;
  }
  return { ok: true, rule };
}

/**
 * 当前站点快捷切换的决策：
 * - 命中的规则本就是当前域名的精确规则（且端口适用）→ 改它的动作；
 * - 命中父域 / 通配规则 / 未命中 → 在顶部新增一条当前域名的规则，不修改范围更大的规则；
 * - 已是相同动作 → 无操作。
 */
export function quickRuleDecision(
  rules: readonly RouteRule[],
  lookup: RuleLookupResult | null,
  host: string,
  port: number,
  action: RouteAction,
): QuickRuleDecision {
  const normalized = normalizeHost(host);
  if (!normalized) return { kind: 'noop' };
  if (lookup?.rule !== null && lookup?.rule !== undefined) {
    const matched = rules[lookup.rule];
    if (
      matched &&
      normalizeHost(matched.host) === normalized &&
      (matched.port == null || matched.port === port)
    ) {
      if (ruleAction(matched) === action) return { kind: 'noop' };
      return { kind: 'update', index: lookup.rule, rule: { ...matched, action } };
    }
  }
  return { kind: 'add', rule: emptyRule(normalized, action) };
}

export function moveRuleTarget(
  index: number,
  direction: 'up' | 'down',
  length: number,
): number | null {
  if (index < 0 || index >= length) return null;
  const target = direction === 'up' ? index - 1 : index + 1;
  if (target < 0 || target >= length) return null;
  return target;
}

export function filterRules(
  rules: readonly RouteRule[],
  query: string,
  action: '' | RouteAction,
): RouteRule[] {
  const keyword = query.trim().toLowerCase();
  return rules.filter((rule) => {
    if (action && ruleAction(rule) !== action) return false;
    if (!keyword) return true;
    return (
      rule.host.toLowerCase().includes(keyword) ||
      (rule.upstream ?? '').toLowerCase().includes(keyword)
    );
  });
}
