<script lang="ts" setup>
import { nextTick, ref, watch } from 'vue';

import { COPY } from '@/utils/copy';
import type { RouteRule, RuleRuntime } from '@/utils/protocol';
import {
  moveRuleTarget,
  ruleAction,
  ruleCandidates,
  ruleDetail,
  ruleEnabled,
  ruleHostLabel,
  ruleStrategy,
  ruleUpstream,
  ruleTestPath,
} from '@/utils/rules';

const props = defineProps<{
  rules: RouteRule[];
  runtimes: RuleRuntime[];
  busy: boolean;
  engineRunning: boolean;
  matchedRule?: number | null;
  resolveIndex?: (index: number) => number;
  canReorder?: boolean;
}>();

const emit = defineEmits<{
  edit: [index: number];
  delete: [index: number];
  move: [from: number, to: number];
  setEnabled: [index: number, on: boolean];
  test: [index: number];
}>();

const confirmDelete = ref<number | null>(null);
const listRef = ref<HTMLElement | null>(null);

watch(
  [() => props.matchedRule, () => props.rules],
  async ([matched]) => {
    if (matched === null || matched === undefined) return;
    await nextTick();
    const row = listRef.value?.querySelector<HTMLElement>('.rule-row.matched');
    row?.scrollIntoView?.({ block: 'nearest', inline: 'nearest' });
  },
  { flush: 'post', immediate: true },
);

function originalIndex(index: number): number {
  return props.resolveIndex ? props.resolveIndex(index) : index;
}

function isMatched(index: number): boolean {
  return props.matchedRule !== null && props.matchedRule !== undefined && props.matchedRule === originalIndex(index);
}

function actionLabel(rule: RouteRule): string {
  return COPY.rules.actions[ruleAction(rule)] ?? ruleAction(rule);
}

function runtimeFor(index: number): RuleRuntime | undefined {
  return props.runtimes?.[originalIndex(index)];
}

function runtimeHits(index: number): string {
  const hits = runtimeFor(index)?.hits;
  return hits ? COPY.rules.hits(hits) : '';
}

function runtimeLastUsed(index: number): string {
  const value = runtimeFor(index)?.last_used;
  return value ? COPY.rules.lastUsed(value) : '';
}

function runtimeLastIp(index: number): string {
  const value = runtimeFor(index)?.last_ip;
  return value ? COPY.rules.lastIp(value) : '';
}

function runtimeLastTest(index: number): string {
  const value = runtimeFor(index)?.last_test;
  return value ? COPY.rules.lastTest(value) : '';
}

function askDelete(index: number): void {
  if (confirmDelete.value === index) {
    confirmDelete.value = null;
    emit('delete', originalIndex(index));
  } else {
    confirmDelete.value = index;
  }
}

function move(index: number, direction: 'up' | 'down'): void {
  if (props.canReorder === false) return;
  const target = moveRuleTarget(index, direction, props.rules.length);
  if (target !== null) emit('move', originalIndex(index), originalIndex(target));
}

function testTitle(): string {
  return props.engineRunning ? '' : COPY.rules.testNeedsEngine;
}

function cfTitle(rule: RouteRule): string {
  if (ruleAction(rule) !== 'cf') return '';
  const parts: string[] = [];
  const strategy = ruleStrategy(rule);
  parts.push(strategy ? (COPY.rules.strategies[strategy] ?? strategy) : COPY.rules.strategyInherit);
  const candidates = ruleCandidates(rule);
  if (candidates.length) parts.push(candidates.join(', '));
  parts.push(ruleTestPath(rule));
  return parts.join(' · ');
}

function proxyTitle(rule: RouteRule): string {
  return ruleAction(rule) === 'proxy' && ruleUpstream(rule)
    ? COPY.rules.upstreamPrefix(ruleUpstream(rule))
    : '';
}
</script>

<template>
  <ul v-if="rules.length" ref="listRef" class="rule-list">
    <li
      v-for="(rule, index) in rules"
      :key="`${index}-${rule.host}-${rule.port ?? ''}-${rule.action}`"
      class="rule-row"
      :class="{ disabled: !ruleEnabled(rule), matched: isMatched(index) }"
    >
      <div class="rule-main">
        <span class="rule-index">{{ index + 1 }}</span>
        <div class="rule-info">
          <div class="rule-title-line">
            <span class="rule-host" :title="ruleHostLabel(rule)">{{ ruleHostLabel(rule) }}</span>
            <span class="badge" :class="`action-${ruleAction(rule)}`" :title="cfTitle(rule) || proxyTitle(rule)">
              {{ actionLabel(rule) }}
            </span>
            <span v-if="!ruleEnabled(rule)" class="badge off">已停用</span>
            <span v-if="isMatched(index)" class="badge hit">命中</span>
          </div>
          <div class="rule-meta">
            <span v-if="ruleDetail(rule)">{{ ruleDetail(rule) }}</span>
            <span v-if="runtimeHits(index)">{{ runtimeHits(index) }}</span>
            <span v-if="runtimeLastUsed(index)">{{ runtimeLastUsed(index) }}</span>
            <span v-if="runtimeLastIp(index)">{{ runtimeLastIp(index) }}</span>
          </div>
          <div v-if="runtimeLastTest(index)" class="rule-test-result">
            {{ runtimeLastTest(index) }}
          </div>
        </div>
      </div>
      <div class="rule-actions">
        <button
          class="row-btn"
          type="button"
          :disabled="busy"
          :aria-pressed="ruleEnabled(rule)"
          @click="emit('setEnabled', originalIndex(index), !ruleEnabled(rule))"
        >
          {{ ruleEnabled(rule) ? COPY.rules.disable : COPY.rules.enable }}
        </button>
        <button
          class="row-btn"
          type="button"
          :disabled="busy || canReorder === false || index === 0"
          :title="COPY.rules.up"
          @click="move(index, 'up')"
        >
          ↑
        </button>
        <button
          class="row-btn"
          type="button"
          :disabled="busy || canReorder === false || index === rules.length - 1"
          :title="COPY.rules.down"
          @click="move(index, 'down')"
        >
          ↓
        </button>
        <button class="row-btn" type="button" :disabled="busy" @click="emit('edit', originalIndex(index))">
          {{ COPY.rules.edit }}
        </button>
        <button
          class="row-btn"
          type="button"
          :disabled="busy || !engineRunning"
          :title="testTitle()"
          @click="emit('test', originalIndex(index))"
        >
          {{ COPY.rules.test }}
        </button>
        <button
          class="row-btn danger"
          type="button"
          :disabled="busy"
          @click="askDelete(index)"
        >
          {{ confirmDelete === index ? COPY.rules.confirmDelete : COPY.rules.delete }}
        </button>
      </div>
    </li>
  </ul>
  <p v-else class="empty-rules">{{ COPY.rules.noRules }}</p>
</template>

<style scoped>
.rule-list {
  list-style: none;
  margin: 0;
  padding: 0;
  display: flex;
  flex-direction: column;
  gap: 6px;
}

.rule-row {
  padding: 8px;
  border: 1px solid var(--border);
  border-radius: 10px;
  background: var(--surface);
}

.rule-row.disabled {
  opacity: 0.62;
}

.rule-row.matched {
  border-color: color-mix(in srgb, var(--accent) 65%, var(--border));
  background: color-mix(in srgb, var(--accent) 8%, var(--surface));
  box-shadow:
    0 0 0 1px color-mix(in srgb, var(--accent) 28%, transparent),
    inset 3px 0 0 var(--accent);
}

.rule-main {
  display: flex;
  gap: 7px;
  min-width: 0;
}

.rule-index {
  flex: none;
  width: 18px;
  height: 18px;
  border-radius: 6px;
  background: var(--neutral-soft);
  color: var(--muted);
  font-size: 10.5px;
  line-height: 18px;
  text-align: center;
}

.rule-info {
  flex: 1;
  min-width: 0;
}

.rule-title-line {
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: 5px;
}

.rule-host {
  font-size: 12.5px;
  font-weight: 700;
  overflow-wrap: anywhere;
}

.badge {
  flex: none;
  padding: 1px 6px;
  border-radius: 999px;
  font-size: 10px;
  font-weight: 700;
  background: var(--neutral-soft);
  color: var(--muted);
}

.badge.action-proxy {
  background: var(--info-soft);
  color: var(--info);
}

.badge.action-direct {
  background: var(--success-soft);
  color: var(--success);
}

.badge.action-cf {
  background: var(--warning-soft);
  color: var(--warning);
}

.badge.off {
  background: var(--danger-soft);
  color: var(--danger);
}

.badge.hit {
  background: var(--accent);
  color: var(--accent-fg);
}

.rule-meta {
  display: flex;
  flex-wrap: wrap;
  gap: 4px 8px;
  margin-top: 2px;
  color: var(--muted);
  font-size: 10.5px;
}

.rule-test-result {
  margin-top: 3px;
  color: var(--muted);
  font-size: 10.5px;
  overflow-wrap: anywhere;
}

.rule-actions {
  display: flex;
  flex-wrap: wrap;
  gap: 4px;
  margin-top: 6px;
}

.row-btn {
  border: 1px solid var(--border);
  border-radius: 6px;
  background: var(--surface-raised);
  color: var(--text);
  font-size: 10.5px;
  padding: 3px 6px;
  cursor: pointer;
}

.row-btn:hover:not(:disabled) {
  background: var(--hover);
}

.row-btn:disabled {
  opacity: 0.45;
  cursor: not-allowed;
}

.row-btn.danger {
  color: var(--danger);
}

.empty-rules {
  margin: 0;
  padding: 12px;
  text-align: center;
  color: var(--muted);
  font-size: 12px;
}
</style>
