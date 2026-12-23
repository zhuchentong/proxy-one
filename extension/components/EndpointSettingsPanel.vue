<script lang="ts" setup>
import { computed } from 'vue';

import { COPY } from '@/utils/copy';

const props = defineProps<{
  modelValue: string;
  savedEndpoint: string;
  endpointError: string | null;
  endpointBusy: boolean;
  busy: boolean;
}>();

const emit = defineEmits<{
  'update:modelValue': [value: string];
  'clear-error': [];
  save: [];
  reset: [];
}>();

const input = computed({
  get: () => props.modelValue,
  set: (value: string) => emit('update:modelValue', value),
});

const endpointSummary = computed(() =>
  props.savedEndpoint ? COPY.endpoint.summaryCustom : COPY.endpoint.summaryDefault,
);
</script>

<template>
  <section class="settings-panel">
    <div class="section-head">
      <span>{{ COPY.endpoint.title }}</span>
      <span class="endpoint-summary">{{ endpointSummary }}</span>
    </div>
    <div class="endpoint-body">
      <label class="field-label" for="endpoint-input">{{ COPY.endpoint.label }}</label>
      <input
        id="endpoint-input"
        v-model="input"
        class="endpoint-input"
        type="text"
        :placeholder="COPY.endpoint.placeholder"
        :disabled="endpointBusy || busy"
        @input="emit('clear-error')"
        @keyup.enter="emit('save')"
      />
      <p class="endpoint-hint">{{ COPY.endpoint.hint }}</p>
      <p v-if="endpointError" class="endpoint-error" role="alert">{{ endpointError }}</p>
      <div class="endpoint-actions">
        <button
          class="btn btn-primary"
          type="button"
          :disabled="endpointBusy || busy"
          @click="emit('save')"
        >
          {{ endpointBusy ? COPY.endpoint.saving : COPY.endpoint.save }}
        </button>
        <button
          class="btn btn-secondary"
          type="button"
          :disabled="endpointBusy || busy"
          @click="emit('reset')"
        >
          {{ COPY.endpoint.reset }}
        </button>
      </div>
    </div>
  </section>
</template>

<style scoped>
.settings-panel {
  border: 1px solid var(--border);
  border-radius: 11px;
  background: var(--surface);
  overflow: hidden;
}

.section-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  padding: 9px 10px;
  color: var(--muted);
  font-size: 11px;
  font-weight: 700;
  letter-spacing: 0.04em;
  border-bottom: 1px solid var(--border);
}

.endpoint-summary {
  padding: 2px 6px;
  border-radius: 999px;
  background: var(--neutral-soft);
  color: var(--muted);
  font-size: 10px;
  font-weight: 600;
  letter-spacing: 0;
}

.endpoint-body {
  display: flex;
  flex-direction: column;
  gap: 6px;
  padding: 10px;
}

.field-label {
  color: var(--muted);
  font-size: 11px;
  font-weight: 600;
}

.endpoint-input {
  width: 100%;
  padding: 7px 8px;
  border: 1px solid var(--border-strong);
  border-radius: 8px;
  background: var(--field);
  color: var(--text);
  font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
  font-size: 11.5px;
}

.endpoint-input:focus {
  outline: none;
  border-color: var(--accent);
}

.endpoint-input:disabled {
  opacity: 0.55;
}

.endpoint-hint {
  margin: 0;
  color: var(--muted);
  font-size: 10.5px;
  line-height: 1.5;
}

.endpoint-error {
  margin: 0;
  color: var(--danger);
  font-size: 11px;
  overflow-wrap: anywhere;
}

.endpoint-actions {
  display: flex;
  gap: 8px;
  margin-top: 2px;
}

.btn {
  flex: 1;
  min-width: 0;
  padding: 8px 10px;
  border-radius: 9px;
  border: 1px solid transparent;
  font-family: inherit;
  font-size: 12px;
  font-weight: 700;
  cursor: pointer;
  white-space: nowrap;
}

.btn:disabled {
  opacity: 0.55;
  cursor: not-allowed;
}

.btn-primary {
  background: var(--accent);
  color: var(--accent-fg);
}

.btn-primary:hover:not(:disabled) {
  filter: brightness(1.05);
}

.btn-secondary {
  background: var(--surface);
  border-color: var(--border-strong);
  color: var(--text);
}

.btn-secondary:hover:not(:disabled) {
  background: var(--hover);
}
</style>
