<script lang="ts" setup>
import { computed, ref } from 'vue';

import { COPY } from '@/utils/copy';
import type { RouteAction, RouteRule, RouteStrategy } from '@/utils/protocol';
import {
  buildRuleFromForm,
  formFromRule,
  normalizeHost,
  type RuleForm,
} from '@/utils/rules';

const props = defineProps<{
  rule?: RouteRule;
  siteHost?: string;
  upstreamNames: string[];
  saving: boolean;
  error: string | null;
}>();

const emit = defineEmits<{
  save: [rule: RouteRule];
  cancel: [];
  delete: [];
}>();

function initialForm(): RuleForm {
  if (props.rule) return formFromRule(props.rule);
  return {
    host: props.siteHost ? normalizeHost(props.siteHost) : '',
    port: '',
    action: 'proxy',
    strategy: '',
    candidates: '',
    test_path: '/',
    upstream: '',
    enabled: true,
  };
}

const form = ref<RuleForm>(initialForm());
const localError = ref<string | null>(null);
const deleteArmed = ref(false);

const isEdit = computed(() => props.rule !== undefined);
const title = computed(() => (isEdit.value ? COPY.rules.editTitle : COPY.rules.addTitle));
const displayedError = computed(() => localError.value ?? props.error);
const isCf = computed(() => form.value.action === 'cf');
const isProxy = computed(() => form.value.action === 'proxy');
const knownUpstream = computed(
  () => !form.value.upstream || props.upstreamNames.includes(form.value.upstream),
);

function clearError(): void {
  localError.value = null;
}

function setAction(action: RouteAction): void {
  form.value.action = action;
  localError.value = null;
}

function setStrategy(value: string): void {
  form.value.strategy = value as '' | RouteStrategy;
  localError.value = null;
}

function submit(): void {
  const built = buildRuleFromForm(form.value, props.rule, props.upstreamNames);
  if (!built.ok) {
    localError.value = built.error;
    return;
  }
  localError.value = null;
  emit('save', built.rule);
}

function useCurrentSite(): void {
  if (props.siteHost) form.value.host = normalizeHost(props.siteHost);
  localError.value = null;
}

function useSubdomains(): void {
  if (props.siteHost) form.value.host = `*.${normalizeHost(props.siteHost)}`;
  localError.value = null;
}

function useCustom(): void {
  form.value.host = '';
  localError.value = null;
}

function askDelete(): void {
  if (!deleteArmed.value) {
    deleteArmed.value = true;
    return;
  }
  emit('delete');
}
</script>

<template>
  <form class="rule-editor" @submit.prevent="submit">
    <div class="editor-head">
      <strong>{{ title }}</strong>
      <button class="mini-link" type="button" :disabled="saving" @click="emit('cancel')">
        {{ COPY.rules.cancel }}
      </button>
    </div>

    <div v-if="!isEdit && siteHost" class="pattern-presets">
      <button type="button" class="chip" :disabled="saving" @click="useCurrentSite">
        {{ COPY.rules.patternCurrent }}
      </button>
      <button type="button" class="chip" :disabled="saving" @click="useSubdomains">
        {{ COPY.rules.patternSubdomains }}
      </button>
      <button type="button" class="chip" :disabled="saving" @click="useCustom">
        {{ COPY.rules.patternCustom }}
      </button>
    </div>

    <label class="field">
      <span class="field-title">{{ COPY.rules.hostLabel }}</span>
      <input
        v-model="form.host"
        class="input"
        type="text"
        :placeholder="COPY.rules.hostPlaceholder"
        :disabled="saving"
        @input="clearError"
      />
      <small class="field-hint">{{ COPY.rules.patternHelp }}</small>
    </label>

    <div class="field-grid">
      <label class="field">
        <span class="field-title">{{ COPY.rules.portLabel }}</span>
        <input
          v-model="form.port"
          class="input"
          type="text"
          inputmode="numeric"
          :placeholder="COPY.rules.portPlaceholder"
          :disabled="saving"
          @input="clearError"
        />
      </label>
      <label class="field">
        <span class="field-title">{{ COPY.rules.actionLabel }}</span>
        <span class="segmented" role="group">
          <button
            v-for="action in ['proxy', 'direct', 'cf'] as const"
            :key="action"
            type="button"
            class="seg-btn"
            :class="{ active: form.action === action }"
            :aria-pressed="form.action === action"
            :disabled="saving"
            @click="setAction(action)"
          >
            {{ COPY.rules.actions[action] }}
          </button>
        </span>
      </label>
    </div>

    <label v-if="isProxy" class="field">
      <span class="field-title">{{ COPY.rules.upstreamLabel }}</span>
      <select v-model="form.upstream" class="input" :disabled="saving" @change="clearError">
        <option value="">{{ COPY.rules.upstreamDefault }}</option>
        <option v-for="name in upstreamNames" :key="name" :value="name">{{ name }}</option>
        <option v-if="!knownUpstream" :value="form.upstream">{{ form.upstream }}</option>
      </select>
      <small v-if="!knownUpstream" class="field-error">
        {{ COPY.rules.validation.upstreamMissing(form.upstream) }}
      </small>
    </label>

    <template v-if="isCf">
      <p class="cf-hint">{{ COPY.rules.cfHint }}</p>
      <div class="field-grid">
        <label class="field">
          <span class="field-title">{{ COPY.rules.cfStrategyLabel }}</span>
          <select
            class="input"
            :value="form.strategy"
            :disabled="saving"
            @change="setStrategy(($event.target as HTMLSelectElement).value)"
          >
            <option value="">{{ COPY.rules.strategyInherit }}</option>
            <option value="latency">{{ COPY.rules.strategies.latency }}</option>
            <option value="throughput">{{ COPY.rules.strategies.throughput }}</option>
          </select>
        </label>
        <label class="field">
          <span class="field-title">{{ COPY.rules.cfTestPathLabel }}</span>
          <input
            v-model="form.test_path"
            class="input"
            type="text"
            placeholder="/"
            :disabled="saving"
            @input="clearError"
          />
        </label>
      </div>
      <label class="field">
        <span class="field-title">{{ COPY.rules.cfCandidatesLabel }}</span>
        <textarea
          v-model="form.candidates"
          class="input textarea"
          rows="2"
          :placeholder="COPY.rules.cfCandidatesPlaceholder"
          :disabled="saving"
          @input="clearError"
        ></textarea>
      </label>
    </template>

    <label class="check-row">
      <input v-model="form.enabled" type="checkbox" :disabled="saving" />
      <span>{{ COPY.rules.enabledLabel }}</span>
    </label>

    <p v-if="displayedError" class="form-error" role="alert">{{ displayedError }}</p>

    <div class="editor-actions">
      <button class="btn btn-primary" type="submit" :disabled="saving">
        {{ saving ? COPY.rules.saving : COPY.rules.save }}
      </button>
      <button class="btn btn-secondary" type="button" :disabled="saving" @click="emit('cancel')">
        {{ COPY.rules.cancel }}
      </button>
      <button
        v-if="isEdit"
        class="btn btn-danger"
        type="button"
        :disabled="saving"
        @click="askDelete"
      >
        {{ deleteArmed ? COPY.rules.confirmDeleteRule : COPY.rules.deleteRule }}
      </button>
    </div>
  </form>
</template>

<style scoped>
.rule-editor {
  display: flex;
  flex-direction: column;
  gap: 9px;
  padding: 11px;
  border: 1px solid var(--border);
  border-radius: 11px;
  background: var(--surface);
}

.editor-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
}

.mini-link {
  border: 0;
  background: transparent;
  color: var(--muted);
  font-size: 11px;
  cursor: pointer;
  padding: 2px 4px;
}

.pattern-presets {
  display: flex;
  flex-wrap: wrap;
  gap: 6px;
}

.chip {
  border: 1px solid var(--border-strong);
  border-radius: 999px;
  background: var(--surface-raised);
  color: var(--text);
  font-size: 11px;
  padding: 4px 8px;
  cursor: pointer;
}

.chip:hover:not(:disabled) {
  background: var(--hover);
}

.field {
  display: flex;
  flex-direction: column;
  gap: 4px;
  min-width: 0;
}

.field-title {
  color: var(--muted);
  font-size: 11px;
  font-weight: 600;
}

.input {
  width: 100%;
  min-width: 0;
  padding: 7px 8px;
  border: 1px solid var(--border-strong);
  border-radius: 8px;
  background: var(--field);
  color: var(--text);
  font-size: 12px;
  font-family: inherit;
}

.input:focus {
  outline: 2px solid color-mix(in srgb, var(--accent) 35%, transparent);
  border-color: var(--accent);
}

.textarea {
  resize: vertical;
  font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
}

.field-hint {
  color: var(--muted);
  font-size: 10.5px;
  line-height: 1.45;
}

.field-error,
.form-error {
  margin: 0;
  color: var(--danger);
  font-size: 11px;
  line-height: 1.45;
}

.field-grid {
  display: grid;
  grid-template-columns: 1fr 1.4fr;
  gap: 8px;
}

.segmented {
  display: flex;
  gap: 0;
  border: 1px solid var(--border-strong);
  border-radius: 8px;
  overflow: hidden;
  background: var(--field);
}

.seg-btn {
  flex: 1;
  border: 0;
  border-right: 1px solid var(--border-strong);
  background: transparent;
  color: var(--muted);
  font-size: 11px;
  font-weight: 600;
  padding: 6px 4px;
  cursor: pointer;
  white-space: nowrap;
}

.seg-btn:last-child {
  border-right: 0;
}

.seg-btn.active {
  background: var(--accent);
  color: var(--accent-fg);
}

.cf-hint {
  margin: 0;
  color: var(--muted);
  font-size: 10.5px;
  line-height: 1.5;
}

.check-row {
  display: flex;
  align-items: center;
  gap: 6px;
  font-size: 12px;
}

.editor-actions {
  display: flex;
  flex-wrap: wrap;
  gap: 6px;
}

.editor-actions .btn {
  flex: 1 1 auto;
  padding: 7px 8px;
  font-size: 11.5px;
}
</style>
