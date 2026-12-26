<script lang="ts" setup>
import { computed } from 'vue';

import { COPY } from '@/utils/copy';
import {
  isEngineActive,
  isTestingAll,
  isTunEnabled,
  upstreamLatencyText,
  upstreamStatusText,
} from '@/utils/panel';
import type { StateResponse } from '@/utils/protocol';

const props = withDefaults(
  defineProps<{
    view: StateResponse | undefined;
    busy: boolean;
    canAction: boolean;
    updateReady: boolean;
    fill?: boolean;
  }>(),
  {
    fill: false,
  },
);

const emit = defineEmits<{
  'toggle-sysproxy': [];
  'toggle-tun': [];
  'toggle-engine': [];
  'test-all': [];
  'toggle-upstream': [index: number];
}>();

const runtime = computed(() => props.view?.runtime_view);
const snapshot = computed(() => runtime.value?.snapshot);
const phase = computed(() => snapshot.value?.phase ?? 'Stopped');
const phaseLabel = computed(() => COPY.panel.phase[phase.value] ?? phase.value);
const phaseClass = computed(() => {
  switch (phase.value) {
    case 'Running':
      return 'phase-running';
    case 'Starting':
    case 'Stopping':
      return 'phase-transition';
    case 'BindFailed':
      return 'phase-failed';
    default:
      return 'phase-stopped';
  }
});
const engineActive = computed(() => isEngineActive(phase.value));
const sysproxyOn = computed(() => runtime.value?.sysproxy_on ?? false);
const tunEnabled = computed(() => isTunEnabled(props.view?.config));
const tunCap = computed(() => runtime.value?.tun_cap ?? false);
const upstreams = computed(() => snapshot.value?.upstreams ?? []);
const ready = computed(() => Boolean(props.view && snapshot.value && runtime.value));
// 测试进行中（这里点的，或桌面端/托盘触发的）：按钮禁用并改文案，避免重复触发
const testingAll = computed(() => isTestingAll(props.view));
const enabledCount = computed(() => upstreams.value.filter((u) => !u.disabled).length);
const allOff = computed(() => upstreams.value.length > 0 && enabledCount.value === 0);
</script>

<template>
  <div v-if="ready" class="status-panel" :class="{ fill }">
    <header class="status-head">
      <img src="/icon/128.png" class="logo" alt="" />
      <div class="header-main">
        <div class="phase" :class="phaseClass">
          <span class="phase-dot"></span>{{ phaseLabel }}
        </div>
        <div class="addr">{{ snapshot?.listen }}</div>
      </div>
      <span class="version">{{ COPY.panel.versionPrefix }}{{ runtime?.daemon_version }}</span>
    </header>

    <div v-if="updateReady" class="update-line">
      {{ COPY.panel.updateReady }}
    </div>

    <div v-if="canAction" class="toggles">
      <button
        class="toggle"
        :class="{ on: sysproxyOn }"
        type="button"
        :aria-pressed="sysproxyOn"
        :disabled="busy"
        @click="emit('toggle-sysproxy')"
      >
        <span>{{ COPY.panel.sysproxy }}</span>
        <span class="switch" :class="{ on: sysproxyOn }"></span>
      </button>
      <button
        class="toggle"
        :class="{ on: tunEnabled, unavailable: !tunCap }"
        type="button"
        :aria-pressed="tunEnabled"
        :disabled="busy || !tunCap"
        :title="!tunCap ? COPY.panel.tunNeedsPermission : undefined"
        @click="emit('toggle-tun')"
      >
        <span class="toggle-label">
          {{ COPY.panel.tun }}
          <small v-if="!tunCap" class="toggle-note">{{ COPY.panel.tunNeedsPermission }}</small>
        </span>
        <span class="switch" :class="{ on: tunEnabled }"></span>
      </button>
    </div>

    <div v-if="canAction" class="actions">
      <button
        class="btn"
        :class="engineActive ? 'btn-danger' : 'btn-secondary'"
        type="button"
        :disabled="busy"
        @click="emit('toggle-engine')"
      >
        {{
          busy
            ? COPY.panel.processing
            : engineActive
              ? COPY.panel.stopEngine
              : COPY.panel.startEngine
        }}
      </button>
      <button
        class="btn btn-primary"
        type="button"
        :disabled="busy || testingAll"
        @click="emit('test-all')"
      >
        {{ testingAll ? COPY.panel.testAllRunning : COPY.panel.testAll }}
      </button>
    </div>

    <section class="section">
      <div class="section-head">
        <span>{{ COPY.panel.upstreams }}</span>
        <span class="section-meta">{{ COPY.panel.upstreamCount(upstreams.length) }}</span>
      </div>
      <ul v-if="upstreams.length" class="upstreams">
        <li
          v-for="(upstream, index) in upstreams"
          :key="`${upstream.name}-${index}`"
          class="upstream"
          :class="{ off: upstream.disabled }"
        >
          <span class="upstream-name">
            <i
              class="dot"
              :class="`dot-${upstream.disabled ? 'off' : upstream.status.toLowerCase()}`"
            ></i>
            {{ upstream.name }}
          </span>
          <span
            class="upstream-status"
            :class="`status-${upstream.disabled ? 'off' : upstream.status.toLowerCase()}`"
          >
            {{ upstreamStatusText(upstream) }}
          </span>
          <span class="upstream-latency">{{ upstreamLatencyText(upstream) }}</span>
          <button
            v-if="canAction"
            class="upstream-switch"
            type="button"
            :class="{ on: !upstream.disabled }"
            :aria-pressed="!upstream.disabled"
            :disabled="busy"
            :title="upstream.disabled ? COPY.panel.enableUpstream : COPY.panel.disableUpstream"
            @click="emit('toggle-upstream', index)"
          >
            <span class="switch" :class="{ on: !upstream.disabled }"></span>
          </button>
        </li>
      </ul>
      <p v-else class="empty">{{ COPY.panel.emptyUpstreams }}</p>
      <p v-if="allOff" class="alloff">{{ COPY.panel.allOff }}</p>
    </section>
  </div>

  <section v-else class="screen screen-center" :class="{ fill }">
    <div class="spinner" aria-hidden="true"></div>
    <p class="screen-body">{{ COPY.panel.stateLoading }}</p>
  </section>
</template>

<style scoped>
.status-panel {
  display: flex;
  flex-direction: column;
}

.status-panel.fill {
  height: 100%;
  min-height: 0;
}

.status-panel.fill .section {
  flex: 1;
  min-height: 0;
  display: flex;
  flex-direction: column;
}

.status-panel.fill .upstreams {
  flex: 1;
  min-height: 0;
  max-height: none;
}

.status-panel.fill .empty {
  flex: 1;
  min-height: 0;
  display: flex;
  align-items: center;
  justify-content: center;
}

.screen.fill {
  height: 100%;
}

.status-head {
  display: flex;
  align-items: center;
  gap: 10px;
}

.logo {
  width: 34px;
  height: 34px;
  border-radius: 9px;
  flex: none;
}

.header-main {
  flex: 1;
  min-width: 0;
}

.phase {
  display: flex;
  align-items: center;
  gap: 6px;
  font-size: 14px;
  font-weight: 700;
}

.phase-dot {
  width: 8px;
  height: 8px;
  border-radius: 50%;
  background: var(--muted);
  flex: none;
}

.phase-running .phase-dot {
  background: var(--success);
  box-shadow: 0 0 0 3px color-mix(in srgb, var(--success) 18%, transparent);
}

.phase-running {
  color: var(--success);
}

.phase-transition .phase-dot {
  background: var(--warning);
}

.phase-failed .phase-dot {
  background: var(--danger);
}

.phase-failed {
  color: var(--danger);
}

.addr {
  margin-top: 1px;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  color: var(--muted);
  font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
  font-size: 11.5px;
}

.version {
  flex: none;
  padding: 4px 8px;
  border-radius: 999px;
  background: var(--neutral-soft);
  color: var(--muted);
  font-size: 11px;
}

.update-line {
  margin-top: 9px;
  padding: 7px 10px;
  border-radius: 8px;
  background: var(--info-soft);
  color: var(--info);
  font-size: 12px;
}

.toggles {
  display: grid;
  grid-template-columns: 1fr 1fr;
  gap: 8px;
  margin-top: 10px;
}

.toggle {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  min-width: 0;
  padding: 9px 10px;
  border-radius: 10px;
  border: 1px solid var(--border);
  background: var(--surface);
  color: var(--text);
  font-family: inherit;
  font-size: 12.5px;
  font-weight: 600;
  text-align: left;
  cursor: pointer;
  transition:
    background 0.15s ease,
    border-color 0.15s ease;
}

.toggle:hover:not(:disabled) {
  border-color: var(--border-strong);
  background: var(--hover);
}

.toggle.on {
  border-color: color-mix(in srgb, var(--success) 50%, var(--border));
  background: var(--success-soft);
}

.toggle.unavailable {
  opacity: 0.62;
  cursor: not-allowed;
}

.toggle:disabled {
  cursor: not-allowed;
}

.toggle-label {
  display: flex;
  flex-direction: column;
  gap: 2px;
  min-width: 0;
}

.toggle-note {
  color: var(--muted);
  font-size: 10px;
  font-weight: 500;
  line-height: 1.2;
}

.switch {
  position: relative;
  flex: none;
  width: 34px;
  height: 19px;
  border-radius: 999px;
  background: var(--border-strong);
  transition: background 0.15s ease;
}

.switch::after {
  content: '';
  position: absolute;
  top: 2px;
  left: 2px;
  width: 15px;
  height: 15px;
  border-radius: 50%;
  background: #fff;
  box-shadow: 0 1px 3px rgba(0, 0, 0, 0.25);
  transition: left 0.15s ease;
}

.switch.on {
  background: var(--accent);
}

.switch.on::after {
  left: 17px;
}

.actions {
  display: flex;
  gap: 8px;
  margin-top: 9px;
}

.btn {
  flex: 1;
  min-width: 0;
  padding: 9px 10px;
  border-radius: 10px;
  border: 1px solid transparent;
  font-family: inherit;
  font-size: 12.5px;
  font-weight: 700;
  cursor: pointer;
  white-space: nowrap;
  transition:
    background 0.15s ease,
    border-color 0.15s ease,
    opacity 0.15s ease;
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

.btn-danger {
  background: var(--danger-soft);
  color: var(--danger);
  border-color: color-mix(in srgb, var(--danger) 40%, transparent);
}

.btn-danger:hover:not(:disabled) {
  filter: brightness(1.03);
}

.section {
  margin-top: 12px;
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

.section-meta {
  font-weight: 500;
  letter-spacing: 0;
}

.upstreams {
  list-style: none;
  margin: 0;
  padding: 0;
  max-height: 142px;
  overflow-y: auto;
  border: 1px solid var(--border);
  border-radius: 11px;
  background: var(--surface);
}

.upstream {
  display: grid;
  grid-template-columns: minmax(0, 1fr) auto 52px 22px;
  align-items: center;
  gap: 8px;
  padding: 8px 10px;
  border-bottom: 1px solid var(--border);
  font-size: 12px;
}

.upstream:last-child {
  border-bottom: 0;
}

.upstream.off .upstream-name {
  color: var(--muted);
}

.upstream-switch {
  display: flex;
  align-items: center;
  justify-content: flex-end;
  padding: 0;
  border: 0;
  background: none;
  cursor: pointer;
}

.upstream-switch:disabled {
  cursor: not-allowed;
  opacity: 0.55;
}

.upstream-switch .switch {
  width: 22px;
  height: 13px;
}

.upstream-switch .switch::after {
  width: 9px;
  height: 9px;
}

.upstream-switch .switch.on::after {
  left: 11px;
}

.alloff {
  margin: 8px 0 0;
  padding: 7px 10px;
  border-radius: 8px;
  background: var(--warning-soft, var(--neutral-soft));
  color: var(--warning);
  font-size: 11.5px;
  line-height: 1.5;
}

.upstream-name {
  display: flex;
  align-items: center;
  gap: 6px;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-weight: 600;
}

.dot {
  width: 7px;
  height: 7px;
  border-radius: 50%;
  background: var(--muted);
  flex: none;
}

.dot-up {
  background: var(--success);
}

.dot-down {
  background: var(--danger);
}

.dot-off {
  background: var(--border-strong);
}

.upstream-status {
  color: var(--muted);
  font-size: 11px;
  text-align: right;
}

.status-up {
  color: var(--success);
}

.status-down {
  color: var(--danger);
}

.status-off {
  color: var(--muted);
}

.upstream-latency {
  color: var(--muted);
  font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
  font-size: 11px;
  text-align: right;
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

.screen-body {
  margin: 0;
  color: var(--muted);
  font-size: 12px;
  line-height: 1.6;
}

.spinner {
  width: 20px;
  height: 20px;
  border-radius: 50%;
  border: 2px solid var(--border);
  border-top-color: var(--accent);
  animation: spin 0.8s linear infinite;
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
