import { describe, expect, it } from 'vitest';

import { COPY } from '../copy';
import type { RouteRule, RuleLookupResult, SaveOutcomeWire } from '../protocol';
import {
  buildRuleFromForm,
  filterRules,
  formFromRule,
  moveRuleTarget,
  normalizeHost,
  parseLookupResult,
  parseRule,
  parseRuleChangedResult,
  parseRules,
  parseRulesResult,
  quickRuleDecision,
  ruleCandidates,
  ruleDetail,
  ruleHostLabel,
  ruleStrategy,
  type RuleForm,
} from '../rules';

const baseForm: RuleForm = {
  host: 'Example.COM.',
  port: '',
  action: 'proxy',
  strategy: '',
  candidates: '',
  test_path: '',
  upstream: '',
  enabled: true,
};

describe('规则解析与容错', () => {
  it('parseRule 保留未知字段，规范化可选字段并填默认动作', () => {
    const parsed = parseRule({
      host: 'example.com',
      action: 'cf',
      port: 8443,
      strategy: 'latency',
      candidates: ['1.1.1.1', 2],
      test_path: '/health',
      upstream: 'clash',
      enabled: false,
      future_field: { keep: true },
    });
    expect(parsed).toMatchObject({
      host: 'example.com',
      action: 'cf',
      port: 8443,
      strategy: 'latency',
      candidates: ['1.1.1.1'],
      test_path: '/health',
      upstream: 'clash',
      enabled: false,
      future_field: { keep: true },
    });

    const minimal = parseRule({ host: 'a.com', action: 'weird', port: 0, unknown: 1 });
    expect(minimal).toEqual({ host: 'a.com', action: 'proxy', unknown: 1 });
    expect(parseRule({ host: '', action: 'proxy' })).toBeNull();
    expect(parseRule('nope')).toBeNull();
    expect(parseRules([{ host: 'a.com', action: 'direct' }, null, { host: 'b.com' }])).toEqual([
      { host: 'a.com', action: 'direct' },
      { host: 'b.com', action: 'proxy' },
    ]);
  });

  it('解析规则列表、变更结果和 lookup 结果', () => {
    expect(parseRulesResult({ rules: [{ host: 'a.com', action: 'cf' }], revision: 7 })).toEqual({
      rules: [{ host: 'a.com', action: 'cf' }],
      revision: 7,
    });
    expect(parseRulesResult({ rules: [], revision: '7' })).toBeNull();

    const outcome: SaveOutcomeWire = { restarted: false, applied_live: true, revision: 8 };
    expect(
      parseRuleChangedResult({
        rules: [{ host: 'a.com', action: 'direct' }],
        outcome,
      }),
    ).toEqual({
      rules: [{ host: 'a.com', action: 'direct' }],
      outcome,
    });
    expect(parseRuleChangedResult({ rules: [], outcome: { revision: 1 } })).toEqual({
      rules: [],
      outcome: { restarted: false, applied_live: false, revision: 1 },
    });
    expect(parseRuleChangedResult({ rules: [] })).toBeNull();

    expect(
      parseLookupResult({ rule: 2, action: 'cf', engine_running: true }),
    ).toEqual({ rule: 2, action: 'cf', engine_running: true });
    expect(parseLookupResult({ rule: null, action: 'direct', engine_running: false })).toEqual({
      rule: null,
      action: 'direct',
      engine_running: false,
    });
    expect(parseLookupResult({ rule: -1, action: 'direct', engine_running: false })).toEqual({
      rule: null,
      action: 'direct',
      engine_running: false,
    });
    expect(
      parseLookupResult({
        rule: null,
        action: 'direct',
        engine_running: true,
        source: 'geosite',
        detail: 'example.cn',
      }),
    ).toEqual({
      rule: null,
      action: 'direct',
      engine_running: true,
      source: 'geosite',
      detail: 'example.cn',
    });
    expect(parseLookupResult({ rule: 0, action: 'bad', engine_running: true })).toBeNull();
  });

  it('formFromRule 与辅助读取函数容忍缺省字段', () => {
    const form = formFromRule({ host: 'a.com', action: 'cf' });
    expect(form).toMatchObject({
      host: 'a.com',
      port: '',
      action: 'cf',
      strategy: '',
      candidates: '',
      test_path: '/',
      upstream: '',
      enabled: true,
    });
    const rule: RouteRule = { host: 'a.com', action: 'cf', candidates: ['1.1.1.1'] };
    expect(ruleCandidates(rule)).toEqual(['1.1.1.1']);
    expect(ruleStrategy(rule)).toBeNull();
    expect(ruleHostLabel({ ...rule, port: 8443 })).toBe('a.com:8443');
    expect(ruleDetail({ host: 'a.com', action: 'proxy', upstream: 'clash' })).toBe(
      COPY.rules.upstreamPrefix('clash'),
    );
    expect(ruleDetail({ host: 'a.com', action: 'proxy' })).toBe(COPY.rules.proxyChain);
    expect(ruleDetail({ host: 'a.com', action: 'cf' })).toBe(COPY.rules.strategyInherit);
    expect(ruleDetail({ host: 'a.com', action: 'cf', strategy: 'throughput' })).toContain(
      COPY.rules.strategies.throughput,
    );
    expect(ruleDetail({ host: 'a.com', action: 'cf', candidates: ['1.1.1.1'] })).toContain('1');
    expect(normalizeHost(' Example.COM. ')).toBe('example.com');
    expect(normalizeHost('[::1]')).toBe('::1');
  });
});

describe('规则表单校验与构造', () => {
  it('构造合法规则、规范化输入并保留未知/隐藏字段', () => {
    const base: RouteRule = {
      host: 'old.com',
      action: 'proxy',
      strategy: 'throughput',
      upstream: 'old',
      candidates: ['9.9.9.9'],
      test_path: '/old',
      extra: 'keep-me',
    };
    const built = buildRuleFromForm(
      {
        ...baseForm,
        host: ' New.Example.COM. ',
        action: 'cf',
        strategy: 'latency',
        candidates: '104.18.33.45, 104.18.33.45\n2606:4700::1111 bad ',
        test_path: '',
        upstream: 'gone',
        enabled: false,
      },
      base,
      ['old'],
    );
    expect(built.ok).toBe(false);
    if (built.ok) return;
    expect(built.error).toBe(COPY.rules.validation.candidateInvalid('bad'));

    const valid = buildRuleFromForm(
      {
        ...baseForm,
        host: ' New.Example.COM. ',
        port: '8443',
        action: 'cf',
        strategy: 'latency',
        candidates: '104.18.33.45, 104.18.33.45\n2606:4700::1111',
        test_path: '',
        upstream: 'gone',
        enabled: false,
      },
      base,
      ['old'],
    );
    expect(valid.ok).toBe(true);
    if (!valid.ok) return;
    expect(valid.rule).toEqual({
      host: 'new.example.com',
      action: 'cf',
      port: 8443,
      strategy: 'latency',
      candidates: ['104.18.33.45', '2606:4700::1111'],
      test_path: '/',
      upstream: 'gone',
      enabled: false,
      extra: 'keep-me',
    });
  });

  it('port 清空、strategy 清空、upstream 清空时删除对应字段', () => {
    const base: RouteRule = {
      host: 'a.com',
      action: 'cf',
      port: 443,
      strategy: 'latency',
      upstream: 'x',
      extra: 1,
    };
    const built = buildRuleFromForm(
      { ...baseForm, host: 'a.com', action: 'direct', upstream: '' },
      base,
      ['x'],
    );
    expect(built.ok).toBe(true);
    if (!built.ok) return;
    expect(built.rule).toEqual({
      host: 'a.com',
      action: 'direct',
      candidates: [],
      test_path: '/',
      enabled: true,
      extra: 1,
    });
  });

  it('拒绝非法 host、端口、策略、CF 通配、上游、路径', () => {
    const errorOf = (patch: Partial<RuleForm>, upstreams: string[] = ['up']): string | undefined => {
      const built = buildRuleFromForm({ ...baseForm, ...patch }, undefined, upstreams);
      return built.ok ? undefined : built.error;
    };
    expect(errorOf({ host: '   ' })).toBe(COPY.rules.validation.hostRequired);
    expect(errorOf({ host: 'a/b' })).toBe(COPY.rules.validation.hostInvalid);
    expect(errorOf({ host: 'a:443' })).toBe(COPY.rules.validation.hostInvalid);
    expect(errorOf({ host: 'a b' })).toBe(COPY.rules.validation.hostInvalid);
    expect(errorOf({ host: 'a.com', port: '0' })).toBe(COPY.rules.validation.portInvalid);
    expect(errorOf({ host: 'a.com', port: '65536' })).toBe(COPY.rules.validation.portInvalid);
    expect(errorOf({ host: 'a.com', port: 'abc' })).toBe(COPY.rules.validation.portInvalid);
    expect(errorOf({ host: '*.a.com', action: 'cf' })).toBe(COPY.rules.validation.cfWildcard);
    expect(errorOf({ host: 'a.com', action: 'proxy', upstream: 'missing' })).toBe(
      COPY.rules.validation.upstreamMissing('missing'),
    );
    expect(errorOf({ host: 'a.com', action: 'direct', upstream: 'missing' })).toBeUndefined();
    expect(errorOf({ host: 'a.com', strategy: 'bogus' as never })).toBe(
      COPY.rules.validation.strategyInvalid,
    );
    expect(errorOf({ host: 'a.com', test_path: 'health' })).toBe(
      COPY.rules.validation.testPathInvalid,
    );
    expect(errorOf({ host: 'a.com', action: 'bogus' as never })).toBe(
      COPY.rules.validation.actionInvalid,
    );
    expect(errorOf({ host: 'a.com', candidates: '1.2.3.999' })).toBe(
      COPY.rules.validation.candidateInvalid('1.2.3.999'),
    );
  });
});

describe('当前站点快捷切换与列表辅助', () => {
  const rule = (patch: Partial<RouteRule>): RouteRule => ({
    host: 'example.com',
    action: 'proxy',
    ...patch,
  });

  it('命中当前域名的精确规则时只改 action，保留其余字段', () => {
    const rules = [rule({ host: 'example.com', action: 'proxy', upstream: 'clash', future: 1 })];
    const lookup: RuleLookupResult = { rule: 0, action: 'proxy', engine_running: true };
    expect(quickRuleDecision(rules, lookup, 'Example.com.', 443, 'cf')).toEqual({
      kind: 'update',
      index: 0,
      rule: {
        host: 'example.com',
        action: 'cf',
        upstream: 'clash',
        future: 1,
      },
    });
    expect(quickRuleDecision(rules, lookup, 'example.com', 443, 'proxy')).toEqual({
      kind: 'noop',
    });
  });

  it('命中父域/通配或未命中时在顶部新增当前域名精确规则', () => {
    const rules = [rule({ host: 'example.com', action: 'direct' })];
    const parentLookup: RuleLookupResult = { rule: 0, action: 'direct', engine_running: true };
    expect(quickRuleDecision(rules, parentLookup, 'www.example.com', 443, 'cf')).toEqual({
      kind: 'add',
      rule: {
        host: 'www.example.com',
        action: 'cf',
        candidates: [],
        test_path: '/',
        enabled: true,
      },
    });
    expect(quickRuleDecision(rules, { rule: null, action: 'direct', engine_running: true }, 'a.test', 80, 'direct')).toEqual({
      kind: 'add',
      rule: {
        host: 'a.test',
        action: 'direct',
        candidates: [],
        test_path: '/',
        enabled: true,
      },
    });
    expect(quickRuleDecision([], null, '', 443, 'direct')).toEqual({ kind: 'noop' });
    // 端口不适用的“命中”不会误改。
    const portRule = [rule({ host: 'example.com', port: 8443, action: 'proxy' })];
    expect(
      quickRuleDecision(
        portRule,
        { rule: 0, action: 'proxy', engine_running: true },
        'example.com',
        443,
        'direct',
      ).kind,
    ).toBe('add');
  });

  it('移动目标与筛选', () => {
    expect(moveRuleTarget(1, 'up', 3)).toBe(0);
    expect(moveRuleTarget(1, 'down', 3)).toBe(2);
    expect(moveRuleTarget(0, 'up', 3)).toBeNull();
    expect(moveRuleTarget(2, 'down', 3)).toBeNull();
    expect(moveRuleTarget(5, 'down', 3)).toBeNull();
    const rules = [
      rule({ host: 'a.com', action: 'proxy', upstream: 'clash' }),
      rule({ host: 'b.org', action: 'direct' }),
      rule({ host: 'c.net', action: 'cf' }),
    ];
    expect(filterRules(rules, 'B', '').map((r) => r.host)).toEqual(['b.org']);
    expect(filterRules(rules, 'clash', '').map((r) => r.host)).toEqual(['a.com']);
    expect(filterRules(rules, '', 'cf').map((r) => r.host)).toEqual(['c.net']);
    expect(filterRules(rules, 'x', 'direct')).toEqual([]);
  });
});
