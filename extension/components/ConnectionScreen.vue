<script lang="ts" setup>
import { COPY } from '@/utils/copy';
import type { ConnectionState } from '@/utils/panel';

withDefaults(
  defineProps<{
    connection: ConnectionState;
    canStartService?: boolean;
    busy?: boolean;
    fill?: boolean;
  }>(),
  {
    canStartService: false,
    busy: false,
    fill: false,
  },
);

const emit = defineEmits<{
  retry: [];
  'start-service': [];
}>();
</script>

<template>
  <section v-if="connection === 'unsupported'" class="screen" :class="{ fill }">
    <p class="screen-title">{{ COPY.unsupported.title }}</p>
  </section>

  <section v-else-if="connection === 'not_installed'" class="screen" :class="{ fill }">
    <p class="screen-title">{{ COPY.notInstalled.title }}</p>
    <p class="screen-body">{{ COPY.notInstalled.body }}</p>
    <div class="screen-actions">
      <a
        class="link"
        :href="COPY.notInstalled.installGuideUrl"
        target="_blank"
        rel="noreferrer"
      >
        {{ COPY.notInstalled.installGuide }}
      </a>
      <button class="btn btn-secondary" type="button" :disabled="busy" @click="emit('retry')">
        {{ COPY.notInstalled.retry }}
      </button>
    </div>
  </section>

  <section v-else-if="connection === 'connecting'" class="screen screen-center" :class="{ fill }">
    <div class="spinner" aria-hidden="true"></div>
    <p class="screen-body">{{ COPY.connecting }}</p>
  </section>

  <section v-else-if="connection === 'disconnected'" class="screen" :class="{ fill }">
    <p class="screen-title">{{ COPY.disconnected.title }}</p>
    <div class="screen-actions">
      <button
        v-if="canStartService"
        class="btn btn-primary"
        type="button"
        :disabled="busy"
        @click="emit('start-service')"
      >
        {{ COPY.disconnected.startService }}
      </button>
      <button class="btn btn-secondary" type="button" :disabled="busy" @click="emit('retry')">
        {{ COPY.disconnected.retry }}
      </button>
    </div>
  </section>

  <section v-else class="screen screen-center" :class="{ fill }">
    <div class="spinner" aria-hidden="true"></div>
    <p class="screen-body">{{ COPY.panel.stateLoading }}</p>
  </section>
</template>

<style scoped>
.screen {
  display: flex;
  flex-direction: column;
  align-items: center;
  gap: 9px;
  padding: 28px 10px;
  text-align: center;
}

.screen-center {
  justify-content: center;
}

.screen.fill {
  height: 100%;
  justify-content: center;
}

.screen-title {
  margin: 0;
  font-size: 15px;
  font-weight: 600;
  line-height: 1.45;
}

.screen-body {
  margin: 0;
  color: var(--muted);
  font-size: 12px;
  line-height: 1.6;
}

.screen-actions {
  display: flex;
  align-items: center;
  justify-content: center;
  flex-wrap: wrap;
  gap: 8px;
  margin-top: 5px;
}

.link {
  color: var(--accent);
  font-size: 12px;
  font-weight: 600;
  text-decoration: none;
}

.link:hover {
  text-decoration: underline;
}

.spinner {
  width: 20px;
  height: 20px;
  border-radius: 50%;
  border: 2px solid var(--border);
  border-top-color: var(--accent);
  animation: spin 0.8s linear infinite;
}

.btn {
  padding: 8px 12px;
  border-radius: 9px;
  border: 1px solid transparent;
  font-family: inherit;
  font-size: 12.5px;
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

.btn-secondary {
  background: var(--surface);
  border-color: var(--border-strong);
  color: var(--text);
}

.btn-secondary:hover:not(:disabled) {
  background: var(--hover);
}

@keyframes spin {
  to {
    transform: rotate(360deg);
  }
}

@media (prefers-reduced-motion: reduce) {
  .spinner {
    animation-duration: 1.6s;
  }
}
</style>
