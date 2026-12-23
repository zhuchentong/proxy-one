<script lang="ts" setup>
import { computed, ref, watch } from 'vue';

import { COPY } from '@/utils/copy';
import type {
  Config,
  HostResult,
  RequestKind,
  RuntimeView,
  SplitRouting,
  SplitStatusWire,
} from '@/utils/protocol';

const props = defineProps<{
  config: Config | undefined;
  runtime: RuntimeView | undefined;
  revision: number | undefined;
  busy: boolean;
  sendRequest: (kind: RequestKind, fields?: Record<string, unknown>) => Promise<HostResult>;
  notify: (tone: 'info' | 'ok' | 'warn' | 'error', message: string) => void;
}>();

const saving = ref(false);
const triggering = ref(false);
const error = ref<string | null>(null);
const enabled = ref(false);
const autoUpdate = ref(true);
const intervalHours = ref('24');
const gfwlistUrl = ref('');
const countryUrl = ref('');
const geositeUrl = ref('');

function applyConfig(cfg: Config | undefined): void {
  const sr = cfg?.split_routing;
  enabled.value = sr?.enabled === true;
  autoUpdate.value = sr?.auto_update !== false;
  intervalHours.value = String(sr?.update_interval_hours ?? 24);
  gfwlistUrl.value = typeof sr?.gfwlist_url === 'string' ? sr.gfwlist_url : '';
  countryUrl.value = typeof sr?.country_mmdb_url === 'string' ? sr.country_mmdb_url : '';
  geositeUrl.value = typeof sr?.geosite_url === 'string' ? sr.geosite_url : '';
}

watch(
  () => props.config,
  (cfg) => applyConfig(cfg),
  { immediate: true, deep: true },
);

const status = computed<SplitStatusWire | undefined>(() => props.runtime?.split);
const updating = computed(() => triggering.value || status.value?.updating === true);
const canAct = computed(() => !props.busy && !saving.value && !updating.value);

const summary = computed(() => {
  const s = status.value;
  if (!s || !enabled.value) return COPY.split.statusDisabled;
  const parts = [
    s.gfwlist_loaded
      ? COPY.split.statusLoaded('gfwlist', s.gfwlist_entries)
      : COPY.split.statusMissing('gfwlist'),
    s.geosite_loaded
      ? COPY.split.statusLoaded('GeoSite', s.geosite_entries)
      : COPY.split.statusMissing('GeoSite'),
    s.geoip_loaded ? COPY.split.statusLoaded('GeoIP') : COPY.split.statusMissing('GeoIP'),
  ];
  return parts.join(' · ');
});

const updatedText = computed(() => {
  const ts = status.value?.last_update;
  if (!ts) return COPY.split.neverUpdated;
  return COPY.split.updatedAt(new Date(ts * 1000).toLocaleString());
});

function errorMessage(result: HostResult): string | null {
  if (result.ok) return null;
  const message = result.error?.message?.trim();
  return message || COPY.errors.actionFailed;
}

async function save(): Promise<void> {
  if (props.revision === undefined || !canAct.value) return;
  const hours = Number(intervalHours.value);
  if (!Number.isFinite(hours) || hours < 1 || hours > 720) {
    error.value = COPY.split.intervalHint;
    return;
  }
  const split_routing: SplitRouting = {
    enabled: enabled.value,
    auto_update: autoUpdate.value,
    update_interval_hours: Math.round(hours),
  };
  const cleanUrl = (v: string) => v.trim();
  if (cleanUrl(gfwlistUrl.value)) split_routing.gfwlist_url = cleanUrl(gfwlistUrl.value);
  if (cleanUrl(countryUrl.value)) split_routing.country_mmdb_url = cleanUrl(countryUrl.value);
  if (cleanUrl(geositeUrl.value)) split_routing.geosite_url = cleanUrl(geositeUrl.value);

  saving.value = true;
  error.value = null;
  try {
    const result = await props.sendRequest('set_split_routing', {
      base_revision: props.revision,
      split_routing,
    });
    const message = errorMessage(result);
    if (message) {
      error.value = message;
      props.notify('error', message);
    } else {
      props.notify('ok', COPY.split.saved);
    }
  } finally {
    saving.value = false;
  }
}

async function updateNow(): Promise<void> {
  if (!canAct.value) return;
  triggering.value = true;
  error.value = null;
  try {
    const result = await props.sendRequest('split_update');
    const message = errorMessage(result);
    if (message) {
      error.value = message;
      props.notify('error', message);
    } else {
      props.notify('info', COPY.split.updateStarted);
    }
  } finally {
    triggering.value = false;
  }
}
</script>

<template>
  <section class="settings-panel">
    <div class="section-head">
      <span>{{ COPY.split.title }}</span>
      <span class="split-summary">{{ enabled ? COPY.split.subtitle : COPY.split.statusDisabled }}</span>
    </div>
    <div class="split-body">
      <label class="check-row">
        <input v-model="enabled" type="checkbox" :disabled="busy || saving || updating" />
        <span>{{ COPY.split.enabled }}</span>
      </label>
      <p class="split-hint">{{ COPY.split.enabledHint }}</p>

      <div class="split-grid">
        <label class="check-row">
          <input v-model="autoUpdate" type="checkbox" :disabled="busy || saving || updating" />
          <span>{{ COPY.split.autoUpdate }}</span>
        </label>
        <label class="interval-row">
          <span class="field-label">{{ COPY.split.interval }}</span>
          <input
            v-model="intervalHours"
            class="split-input interval-input"
            type="number"
            min="1"
            max="720"
            :disabled="busy || saving || updating"
          />
        </label>
      </div>
      <p class="split-hint">{{ COPY.split.intervalHint }}</p>

      <details class="split-details">
        <summary>{{ COPY.split.urlsTitle }}</summary>
        <div class="split-fields">
          <label class="field-label" for="split-gfwlist-url">{{ COPY.split.gfwlistUrl }}</label>
          <input
            id="split-gfwlist-url"
            v-model="gfwlistUrl"
            class="split-input"
            type="text"
            placeholder="https://..."
            :disabled="busy || saving || updating"
          />
          <label class="field-label" for="split-country-url">{{ COPY.split.countryUrl }}</label>
          <input
            id="split-country-url"
            v-model="countryUrl"
            class="split-input"
            type="text"
            placeholder="https://..."
            :disabled="busy || saving || updating"
          />
          <label class="field-label" for="split-geosite-url">{{ COPY.split.geositeUrl }}</label>
          <input
            id="split-geosite-url"
            v-model="geositeUrl"
            class="split-input"
            type="text"
            placeholder="https://..."
            :disabled="busy || saving || updating"
          />
        </div>
      </details>

      <div class="split-status">
        <div class="field-label">{{ COPY.split.statusTitle }}</div>
        <p class="split-status-line">{{ summary }}</p>
        <p class="split-status-line muted">{{ updatedText }}</p>
        <p v-if="status?.last_error" class="endpoint-error" role="alert">
          {{ COPY.split.lastError(status.last_error) }}
        </p>
      </div>

      <p v-if="error" class="endpoint-error" role="alert">{{ error }}</p>
      <div class="endpoint-actions">
        <button class="btn btn-primary" type="button" :disabled="!canAct" @click="save">
          {{ saving ? COPY.split.saving : COPY.split.save }}
        </button>
        <button class="btn btn-secondary" type="button" :disabled="!canAct" @click="updateNow">
          {{ updating ? COPY.split.updating : COPY.split.updateNow }}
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

.split-summary {
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  padding: 2px 6px;
  border-radius: 999px;
  background: var(--neutral-soft);
  color: var(--muted);
  font-size: 10px;
  font-weight: 600;
  letter-spacing: 0;
}

.split-body {
  display: flex;
  flex-direction: column;
  gap: 7px;
  padding: 10px;
}

.check-row {
  display: flex;
  align-items: center;
  gap: 6px;
  color: var(--text);
  font-size: 12px;
  font-weight: 600;
}

.split-hint {
  margin: 0;
  color: var(--muted);
  font-size: 10.5px;
  line-height: 1.5;
}

.split-grid {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
}

.interval-row {
  display: flex;
  align-items: center;
  gap: 6px;
}

.field-label {
  color: var(--muted);
  font-size: 11px;
  font-weight: 600;
}

.split-input {
  width: 100%;
  padding: 7px 8px;
  border: 1px solid var(--border-strong);
  border-radius: 8px;
  background: var(--field);
  color: var(--text);
  font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
  font-size: 11.5px;
}

.split-input:focus {
  outline: none;
  border-color: var(--accent);
}

.interval-input {
  width: 64px;
  font-family: inherit;
}

.split-details {
  border: 1px solid var(--border);
  border-radius: 8px;
  padding: 6px 8px;
  color: var(--muted);
  font-size: 11px;
}

.split-details summary {
  cursor: pointer;
  font-weight: 600;
}

.split-fields {
  display: flex;
  flex-direction: column;
  gap: 5px;
  margin-top: 7px;
}

.split-status {
  display: flex;
  flex-direction: column;
  gap: 3px;
  padding: 7px 8px;
  border-radius: 8px;
  background: var(--neutral-soft);
}

.split-status-line {
  margin: 0;
  font-size: 10.5px;
  line-height: 1.45;
  overflow-wrap: anywhere;
}

.split-status-line.muted {
  color: var(--muted);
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
