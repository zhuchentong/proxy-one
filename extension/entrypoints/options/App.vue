<script lang="ts" setup>
import { computed, ref, watch } from 'vue';

import RuleEditor from '@/components/RuleEditor.vue';
import RuleList from '@/components/RuleList.vue';
import { COPY } from '@/utils/copy';
import {
  activeBanner,
  bannerText,
  hasCapability,
  isEngineActive,
  type PanelState,
} from '@/utils/panel';
import type {
  ConfigChangedEvent,
  HostMessage,
  RouteAction,
  RouteRule,
} from '@/utils/protocol';
import { createRuleController } from '@/utils/rule-controller';
import { filterRules } from '@/utils/rules';
import { useHostSession } from '@/utils/session';

let handleMessage = (_message: HostMessage, _panelState: PanelState): void => {};
const session = useHostSession({
  onMessageProcessed: (message, panelState) => handleMessage(message, panelState),
});
const { state, busy, retryConnection, startService } = session;

const rules = createRuleController({
  transport: { sendRequest: (kind, fields) => session.sendRequest(kind, fields) },
  notify: (tone, message) => session.notify(tone, message),
});

handleMessage = (message, panelState) => {
  if (message.kind === 'state') {
    rules.applySnapshot(message.state.config, message.state.config_revision);
    return;
  }
  if (message.kind === 'status' && message.state === 'disconnected') {
    rules.reset();
    return;
  }
  if (message.kind === 'event' && message.event.type === 'config_changed') {
    if (!rules.busy.value) {
      const event = message.event as ConfigChangedEvent;
      rules.applySnapshot(event.config, event.revision);
    }
  }
  void panelState;
};

const queryHost = ref('');
const queryPort = ref('');
const filterText = ref('');
const filterAction = ref<'' | RouteAction>('');
const editorMode = ref<'add' | 'edit' | null>(null);
const editingIndex = ref<number | null>(null);
const editingBase = ref<RouteRule | null>(null);
const editingConflict = ref(false);
const editorError = ref<string | null>(null);
const editorSession = ref(0);

const banner = computed(() => {
  const kind = activeBanner(state.value);
  return kind ? bannerText(kind) : null;
});
const toast = computed(() => state.value.toast);
const view = computed(() => state.value.state);
const snapshot = computed(() => view.value?.runtime_view.snapshot);
const canRules = computed(() => hasCapability(state.value.hello, 'rules'));
const canStartService = computed(() => hasCapability(state.value.hello, 'start_service'));
const engineActive = computed(() => isEngineActive(snapshot.value?.phase ?? 'Stopped'));
const ruleRuntimes = computed(() => snapshot.value?.rules ?? []);
const upstreamNames = computed(() => {
  const fromConfig = view.value?.config.upstreams;
  const names = Array.isArray(fromConfig)
    ? fromConfig
        .map((u) => (u && typeof u.name === 'string' ? u.name : null))
        .filter((name): name is string => !!name)
    : [];
  if (names.length) return names;
  return (snapshot.value?.upstreams ?? []).map((u) => u.name);
});
const filterActive = computed(() => filterText.value.trim() !== '' || filterAction.value !== '');
const visibleRules = computed(() =>
  filterRules(rules.rules.value, filterText.value, filterAction.value),
);
function resolveVisibleIndex(index: number): number {
  const rule = visibleRules.value[index];
  return rule ? rules.rules.value.indexOf(rule) : index;
}
const editorRule = computed<RouteRule | undefined>(() =>
  editingIndex.value !== null ? rules.rules.value[editingIndex.value] : undefined,
);
const matchedRule = computed(() => rules.lookup.value?.rule ?? null);
const matchedLookupHost = computed(() => {
  const index = rules.lookup.value?.rule;
  return index !== null && index !== undefined ? rules.rules.value[index]?.host : undefined;
});
const lookupDetail = computed(() => {
  const lookup = rules.lookup.value;
  if (!lookup) return '';
  const action = COPY.rules.actions[lookup.action] ?? lookup.action;
  return lookup.rule !== null
    ? `${COPY.rules.lookupRule(lookup.rule)} · ${matchedLookupHost.value ?? ''} → ${action}`
    : `${COPY.rules.lookupNoRule} → ${action}`;
});

watch(
  () => state.value.connection,
  (connection) => {
    if (connection !== 'connected') {
      rules.reset();
      closeEditor();
      rules.clearLookup();
    }
  },
);

watch(canRules, (supported) => {
  if (!supported) {
    rules.reset();
    closeEditor();
  }
});

function parseQueryPort(): number | null {
  const raw = queryPort.value.trim();
  if (!raw) return 443;
  if (!/^\d+$/.test(raw)) {
    session.notify('error', COPY.rules.validation.portInvalid);
    return null;
  }
  const port = Number(raw);
  if (port < 1 || port > 65535) {
    session.notify('error', COPY.rules.validation.portInvalid);
    return null;
  }
  return port;
}

async function runLookup(): Promise<void> {
  const host = queryHost.value.trim();
  if (!host) {
    session.notify('warn', COPY.rules.sitePlaceholder);
    return;
  }
  const port = parseQueryPort();
  if (port === null) return;
  await rules.lookupHost(host, port);
}

function openAdd(): void {
  editorSession.value += 1;
  editorMode.value = 'add';
  editingIndex.value = null;
  editingBase.value = null;
  editingConflict.value = false;
  editorError.value = null;
}

function openEdit(index: number): void {
  const target = rules.rules.value[index];
  if (!target) return;
  editorSession.value += 1;
  editorMode.value = 'edit';
  editingIndex.value = index;
  editingBase.value = { ...target };
  editingConflict.value = false;
  editorError.value = null;
}

function closeEditor(): void {
  editorMode.value = null;
  editingIndex.value = null;
  editingBase.value = null;
  editingConflict.value = false;
  editorError.value = null;
}

function findConflictedIndex(): number | null {
  const base = editingBase.value;
  if (!base) return null;
  const matches = rules.rules.value
    .map((rule, index) => ({ rule, index }))
    .filter(
      ({ rule }) =>
        rule.host === base.host &&
        (rule.port ?? null) === (base.port ?? null),
    );
  return matches.length === 1 ? matches[0]!.index : null;
}

async function saveRule(rule: RouteRule): Promise<void> {
  editorError.value = null;
  if (editorMode.value === 'edit') {
    let index = editingIndex.value;
    if (editingConflict.value) {
      index = findConflictedIndex();
      if (index === null) {
        editorError.value = COPY.rules.conflictRefreshed;
        return;
      }
      editingIndex.value = index;
      editingConflict.value = false;
    }
    if (index === null) return;
    const result = await rules.updateRule(index, rule);
    if (result.ok) {
      closeEditor();
    } else {
      editorError.value = result.error ?? null;
      if (result.conflict) editingConflict.value = true;
      if (result.conflict) {
        const resolved = findConflictedIndex();
        if (resolved !== null) editingIndex.value = resolved;
      }
    }
    return;
  }
  const result = await rules.addRule(rule, 0);
  if (result.ok) {
    closeEditor();
  } else {
    editorError.value = result.error ?? null;
  }
}

async function deleteEditedRule(): Promise<void> {
  if (editingIndex.value === null) return;
  let index = editingIndex.value;
  if (editingConflict.value) {
    const resolved = findConflictedIndex();
    if (resolved === null) {
      editorError.value = COPY.rules.conflictRefreshed;
      return;
    }
    index = resolved;
  }
  const result = await rules.deleteRule(index);
  if (result.ok) closeEditor();
  else {
    editorError.value = result.error ?? null;
    if (result.conflict) editingConflict.value = true;
  }
}

function clearLookup(): void {
  queryHost.value = '';
  queryPort.value = '';
  rules.clearLookup();
}

function setFilterAction(value: string): void {
  filterAction.value = value as '' | RouteAction;
}
</script>

<template>
  <main class="options-page">
    <div v-if="toast" class="toast" :class="`tone-${toast.tone}`" role="status">
      {{ toast.message }}
    </div>
    <div v-if="banner" class="banner" role="alert">{{ banner }}</div>

    <section v-if="state.connection === 'unsupported'" class="screen">
      <p class="screen-title">{{ COPY.unsupported.title }}</p>
    </section>
    <section v-else-if="state.connection === 'not_installed'" class="screen">
      <p class="screen-title">{{ COPY.notInstalled.title }}</p>
      <p class="screen-body">{{ COPY.notInstalled.body }}</p>
      <div class="screen-actions">
        <a class="link" :href="COPY.notInstalled.installGuideUrl" target="_blank" rel="noreferrer">
          {{ COPY.notInstalled.installGuide }}
        </a>
        <button class="btn btn-secondary" type="button" :disabled="busy" @click="retryConnection">
          {{ COPY.notInstalled.retry }}
        </button>
      </div>
    </section>
    <section v-else-if="state.connection === 'connecting'" class="screen screen-center">
      <div class="spinner" aria-hidden="true"></div>
      <p class="screen-body">{{ COPY.connecting }}</p>
    </section>
    <section v-else-if="state.connection === 'disconnected'" class="screen">
      <p class="screen-title">{{ COPY.disconnected.title }}</p>
      <div class="screen-actions">
        <button
          v-if="canStartService"
          class="btn btn-primary"
          type="button"
          :disabled="busy"
          @click="startService"
        >
          {{ COPY.disconnected.startService }}
        </button>
        <button class="btn btn-secondary" type="button" :disabled="busy" @click="retryConnection">
          {{ COPY.disconnected.retry }}
        </button>
      </div>
    </section>

    <template v-else>
      <header class="page-head">
        <div>
          <h1>{{ COPY.rules.title }}</h1>
          <p class="page-subtitle">{{ COPY.rules.optionsSubtitle }}</p>
        </div>
        <span class="count-pill">{{ COPY.rules.rulesCount(rules.rules.value.length) }}</span>
      </header>

      <section v-if="!canRules" class="panel notice-panel">
        {{ COPY.rules.rulesUnsupported }}
      </section>

      <template v-else>
        <section class="panel lookup-panel">
          <div class="panel-head">
            <strong>{{ COPY.rules.lookupTitle }}</strong>
            <span class="muted">{{ COPY.rules.lookupHint }}</span>
          </div>
          <div class="lookup-row">
            <input
              v-model="queryHost"
              class="input lookup-host"
              type="text"
              :placeholder="COPY.rules.lookupInputPlaceholder"
              :disabled="rules.busy.value"
              @keyup.enter="runLookup"
            />
            <input
              v-model="queryPort"
              class="input lookup-port"
              type="text"
              inputmode="numeric"
              :placeholder="COPY.rules.sitePortPlaceholder"
              :disabled="rules.busy.value"
              @keyup.enter="runLookup"
            />
            <button
              class="btn btn-primary"
              type="button"
              :disabled="rules.busy.value || rules.lookupLoading.value"
              @click="runLookup"
            >
              {{ COPY.rules.lookup }}
            </button>
            <button class="btn btn-secondary" type="button" @click="clearLookup">
              {{ COPY.rules.clearLookup }}
            </button>
          </div>
          <p v-if="rules.lookupError.value" class="lookup-line error">{{ rules.lookupError.value }}</p>
          <p v-else-if="rules.lookupLoading.value" class="lookup-line">
            {{ COPY.rules.lookupLoading }}
          </p>
          <p v-else-if="rules.lookup.value" class="lookup-line">
            {{ COPY.rules.lookupResult(lookupDetail) }}
            <span v-if="!rules.lookup.value.engine_running" class="muted">
              · {{ COPY.rules.lookupEngineStopped }}
            </span>
          </p>
        </section>

        <div class="toolbar">
          <button class="btn btn-primary" type="button" :disabled="rules.busy.value" @click="openAdd">
            {{ COPY.rules.addCondition }}
          </button>
          <button
            class="btn btn-secondary"
            type="button"
            :disabled="rules.loading.value"
            @click="rules.loadRules()"
          >
            {{ COPY.rules.refresh }}
          </button>
          <input
            v-model="filterText"
            class="input filter-input"
            type="text"
            :placeholder="COPY.rules.filterPlaceholder"
          />
          <select
            class="input filter-select"
            :value="filterAction"
            @change="setFilterAction(($event.target as HTMLSelectElement).value)"
          >
            <option value="">{{ COPY.rules.allActions }}</option>
            <option value="proxy">{{ COPY.rules.actions.proxy }}</option>
            <option value="direct">{{ COPY.rules.actions.direct }}</option>
            <option value="cf">{{ COPY.rules.actions.cf }}</option>
          </select>
        </div>

        <RuleEditor
          v-if="editorMode"
          :key="`options-editor-${editorSession}`"
          class="panel editor-panel"
          :rule="editorRule"
          :upstream-names="upstreamNames"
          :saving="rules.busy.value"
          :error="editorError"
          @save="saveRule"
          @cancel="closeEditor"
          @delete="deleteEditedRule"
        />

        <p v-if="rules.loadError.value" class="panel notice-panel error">
          {{ rules.loadError.value }}
        </p>
        <section v-else class="panel list-panel">
          <p v-if="rules.loading.value && !rules.loaded.value" class="empty-rules">
            {{ COPY.rules.loadingRules }}
          </p>
          <RuleList
            v-else
            :rules="visibleRules"
            :runtimes="ruleRuntimes"
            :busy="rules.busy.value"
            :engine-running="engineActive"
            :matched-rule="matchedRule"
            :resolve-index="resolveVisibleIndex"
            :can-reorder="!filterActive"
            @edit="openEdit"
            @delete="(index) => rules.deleteRule(index)"
            @move="(from, to) => rules.moveRule(from, to)"
            @set-enabled="(index, on) => rules.setRuleEnabled(index, on)"
            @test="(index) => rules.testRule(index, engineActive)"
          />
        </section>
      </template>
    </template>
  </main>
</template>
