import { ref } from 'vue';

import { COPY } from './copy';
import { errorText } from './panel';
import type {
  Config,
  HostResult,
  ProtocolError,
  RouteRule,
  RuleChangedResult,
  RuleLookupResult,
  RequestKind,
  ToastTone,
} from './protocol';
import {
  parseLookupResult,
  parseRuleChangedResult,
  parseRules,
  parseRulesResult,
} from './rules';

export interface RuleTransport {
  sendRequest(kind: RequestKind, fields?: Record<string, unknown>): Promise<HostResult>;
}

export interface RuleControllerOptions {
  transport: RuleTransport;
  notify?: (tone: ToastTone, message: string) => void;
}

export interface RuleOperationResult {
  ok: boolean;
  error?: string;
  conflict?: boolean;
  result?: RuleChangedResult;
}

export type RuleController = ReturnType<typeof createRuleController>;

export function createRuleController(options: RuleControllerOptions) {
  const rules = ref<RouteRule[]>([]);
  const revision = ref(0);
  const loaded = ref(false);
  const loading = ref(false);
  const busy = ref(false);
  const loadError = ref<string | null>(null);
  const lookup = ref<RuleLookupResult | null>(null);
  const lookupLoading = ref(false);
  const lookupError = ref<string | null>(null);

  let lookupQuery: { host: string; port: number } | null = null;
  let lookupSeq = 0;
  let loadSeq = 0;
  let epoch = 0;

  const notify = options.notify ?? (() => {});

  function errorMessage(error: ProtocolError): string {
    const message = error.message?.trim();
    return message || errorText(error);
  }

  function refreshLookup(): void {
    if (!lookupQuery) return;
    lookup.value = null;
    void lookupHost(lookupQuery.host, lookupQuery.port);
  }

  async function loadRules(silent = false): Promise<boolean> {
    const seq = ++loadSeq;
    const startEpoch = epoch;
    loading.value = true;
    const result = await options.transport.sendRequest('get_rules');
    if (seq !== loadSeq || startEpoch !== epoch) return false;
    loading.value = false;
    if (!result.ok) {
      const message = errorMessage(result.error);
      loadError.value = message;
      if (!silent) notify('error', message);
      return false;
    }
    const parsed = parseRulesResult(result.result);
    if (!parsed) {
      const message = COPY.errors.actionFailed;
      loadError.value = message;
      if (!silent) notify('error', message);
      return false;
    }
    rules.value = parsed.rules;
    revision.value = parsed.revision;
    loaded.value = true;
    loadError.value = null;
    refreshLookup();
    return true;
  }

  function reset(): void {
    epoch += 1;
    lookupSeq += 1;
    loadSeq += 1;
    rules.value = [];
    revision.value = 0;
    loaded.value = false;
    loading.value = false;
    busy.value = false;
    loadError.value = null;
    lookup.value = null;
    lookupLoading.value = false;
    lookupError.value = null;
    lookupQuery = null;
  }

  function applySnapshot(config: Config | undefined, configRevision: number | undefined): void {
    if (!config || typeof configRevision !== 'number' || !Array.isArray(config.routes)) return;
    if (loaded.value && configRevision < revision.value) return;
    rules.value = parseRules(config.routes);
    revision.value = configRevision;
    loaded.value = true;
    loadError.value = null;
    refreshLookup();
  }

  async function lookupHost(host: string, port: number): Promise<RuleLookupResult | null> {
    const target = host.trim();
    if (!target) {
      lookupQuery = null;
      lookup.value = null;
      lookupError.value = null;
      return null;
    }
    lookupQuery = { host: target, port };
    const seq = ++lookupSeq;
    const startEpoch = epoch;
    lookupLoading.value = true;
    const result = await options.transport.sendRequest('rule_lookup', { host: target, port });
    if (seq !== lookupSeq || startEpoch !== epoch) return null;
    lookupLoading.value = false;
    if (!result.ok) {
      lookup.value = null;
      lookupError.value = errorMessage(result.error);
      return null;
    }
    const parsed = parseLookupResult(result.result);
    if (!parsed) {
      lookup.value = null;
      lookupError.value = COPY.errors.actionFailed;
      return null;
    }
    lookup.value = parsed;
    lookupError.value = null;
    return parsed;
  }

  function clearLookup(): void {
    lookupSeq += 1;
    lookupQuery = null;
    lookup.value = null;
    lookupLoading.value = false;
    lookupError.value = null;
  }

  async function fail(error: ProtocolError): Promise<RuleOperationResult> {
    if (error.code === 'conflict' || error.code === 'not_found') {
      await loadRules(true);
      notify('error', COPY.rules.conflictRefreshed);
      return { ok: false, error: COPY.rules.conflictRefreshed, conflict: true };
    }
    const message = errorMessage(error);
    notify('error', message);
    return { ok: false, error: message };
  }

  async function mutate(
    kind: RequestKind,
    fields: Record<string, unknown>,
    successMessage: string,
  ): Promise<RuleOperationResult> {
    if (!loaded.value) {
      return { ok: false, error: COPY.rules.notLoaded };
    }
    if (busy.value) return { ok: false, error: COPY.rules.saving };
    const startEpoch = epoch;
    busy.value = true;
    try {
      const result = await options.transport.sendRequest(kind, {
        ...fields,
        base_revision: revision.value,
      });
      if (startEpoch !== epoch) return { ok: false, error: '' };
      if (!result.ok) return await fail(result.error);
      const parsed = parseRuleChangedResult(result.result);
      if (!parsed) {
        const message = COPY.errors.actionFailed;
        notify('error', message);
        return { ok: false, error: message };
      }
      rules.value = parsed.rules;
      revision.value = parsed.outcome.revision;
      loaded.value = true;
      loadError.value = null;
      refreshLookup();
      notify('ok', successMessage);
      return { ok: true, result: parsed };
    } finally {
      if (startEpoch === epoch) busy.value = false;
    }
  }

  function addRule(rule: RouteRule, position?: number): Promise<RuleOperationResult> {
    const fields: Record<string, unknown> = { rule };
    if (position !== undefined) fields.position = position;
    return mutate('rule_add', fields, COPY.rules.addedRule);
  }

  function updateRule(index: number, rule: RouteRule): Promise<RuleOperationResult> {
    return mutate('rule_update', { index, rule }, COPY.rules.savedRule);
  }

  function deleteRule(index: number): Promise<RuleOperationResult> {
    return mutate('rule_delete', { index }, COPY.rules.deletedRule);
  }

  function moveRule(from: number, to: number): Promise<RuleOperationResult> {
    return mutate('rule_move', { from, to }, COPY.rules.movedRule);
  }

  function setRuleEnabled(index: number, on: boolean): Promise<RuleOperationResult> {
    return mutate(
      'rule_set_enabled',
      { index, on },
      on ? COPY.rules.enabledRule : COPY.rules.disabledRule,
    );
  }

  async function testRule(index: number, engineRunning: boolean): Promise<RuleOperationResult> {
    if (!engineRunning) {
      notify('error', COPY.rules.testNeedsEngine);
      return { ok: false, error: COPY.rules.testNeedsEngine };
    }
    if (busy.value) return { ok: false, error: COPY.rules.saving };
    const startEpoch = epoch;
    busy.value = true;
    try {
      const result = await options.transport.sendRequest('action', {
        payload: { action: 'test_rule', idx: index },
      });
      if (startEpoch !== epoch) return { ok: false, error: '' };
      if (!result.ok) return await fail(result.error);
      notify('info', COPY.rules.testRequested);
      return { ok: true };
    } finally {
      if (startEpoch === epoch) busy.value = false;
    }
  }

  return {
    rules,
    revision,
    loaded,
    loading,
    busy,
    loadError,
    lookup,
    lookupLoading,
    lookupError,
    loadRules,
    reset,
    applySnapshot,
    lookupHost,
    clearLookup,
    refreshLookup,
    addRule,
    updateRule,
    deleteRule,
    moveRule,
    setRuleEnabled,
    testRule,
  };
}
