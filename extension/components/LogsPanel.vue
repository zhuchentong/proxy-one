<script lang="ts" setup>
import { computed } from 'vue';

import { COPY } from '@/utils/copy';
import { logLevelText } from '@/utils/panel';
import type { LogEntry } from '@/utils/protocol';

const props = withDefaults(
  defineProps<{
    logs: LogEntry[];
    busy: boolean;
    canAction: boolean;
    fill?: boolean;
  }>(),
  {
    fill: false,
  },
);

const emit = defineEmits<{
  clear: [];
}>();

const newestFirst = computed(() => [...props.logs].reverse());
</script>

<template>
  <section class="logs-panel" :class="{ fill }">
    <div class="section-head">
      <span>{{ COPY.panel.logs }}</span>
      <button
        v-if="canAction"
        class="link-button"
        type="button"
        :disabled="busy || logs.length === 0"
        @click="emit('clear')"
      >
        {{ COPY.panel.clearLogs }}
      </button>
    </div>
    <div v-if="newestFirst.length" class="logs" role="log">
      <div
        v-for="(entry, index) in newestFirst"
        :key="`${entry.time}-${index}-${entry.msg}`"
        class="log-line"
        :class="`log-${entry.level.toLowerCase()}`"
      >
        <span class="log-time">{{ entry.time }}</span>
        <span class="log-level">[{{ logLevelText(entry.level) }}]</span>
        <span class="log-msg">{{ entry.msg }}</span>
      </div>
    </div>
    <p v-else class="empty">{{ COPY.panel.emptyLogs }}</p>
  </section>
</template>

<style scoped>
.logs-panel {
  display: flex;
  flex-direction: column;
}

.logs-panel.fill {
  height: 100%;
  min-height: 0;
}

.logs-panel.fill .logs {
  flex: 1;
  min-height: 0;
  max-height: none;
}

.logs-panel.fill .empty {
  flex: 1;
  min-height: 0;
  display: flex;
  align-items: center;
  justify-content: center;
}

.section-head {
  flex: none;
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  margin-bottom: 6px;
  padding: 0 2px;
  color: var(--muted);
  font-size: 11px;
  font-weight: 700;
  letter-spacing: 0.04em;
}

.link-button {
  padding: 0;
  border: 0;
  background: none;
  color: var(--muted);
  font-family: inherit;
  font-size: 11px;
  font-weight: 500;
  cursor: pointer;
}

.link-button:hover:not(:disabled) {
  color: var(--text);
  text-decoration: underline;
}

.link-button:disabled {
  opacity: 0.4;
  cursor: default;
}

.logs {
  max-height: 380px;
  overflow-y: auto;
  padding: 7px 9px;
  border: 1px solid var(--border);
  border-radius: 10px;
  background: var(--field);
  font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
  font-size: 10.5px;
  line-height: 1.65;
}

.log-line {
  display: grid;
  grid-template-columns: auto auto minmax(0, 1fr);
  gap: 5px;
  align-items: baseline;
}

.log-time {
  color: var(--muted);
}

.log-level {
  font-weight: 700;
}

.log-info .log-level {
  color: var(--info);
}

.log-ok .log-level {
  color: var(--success);
}

.log-warn .log-level {
  color: var(--warning);
}

.log-error .log-level {
  color: var(--danger);
}

.log-msg {
  min-width: 0;
  color: var(--text);
  overflow-wrap: anywhere;
}

.empty {
  margin: 0;
  padding: 10px;
  border: 1px solid var(--border);
  border-radius: 10px;
  background: var(--surface);
  color: var(--muted);
  font-size: 11px;
  text-align: center;
}
</style>
