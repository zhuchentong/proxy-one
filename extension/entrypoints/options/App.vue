<script lang="ts" setup>
import { computed, ref, watch } from 'vue';

import ConnectionScreen from '@/components/ConnectionScreen.vue';
import EndpointSettingsPanel from '@/components/EndpointSettingsPanel.vue';
import LogsPanel from '@/components/LogsPanel.vue';
import RuleEditor from '@/components/RuleEditor.vue';
import RuleList from '@/components/RuleList.vue';
import SplitRoutingPanel from '@/components/SplitRoutingPanel.vue';
import StatusPanel from '@/components/StatusPanel.vue';
import TabSidebar from '@/components/TabSidebar.vue';
import { COPY } from '@/utils/copy';
import {
  activeBanner,
  bannerText,
  engineActionForState,
  hasCapability,
  isEngineActive,
  sysproxyActionForState,
  tunActionForState,
  upstreamEnabledAction,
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
import {
  availableTabs,
  initialTab,
  isTabId,
  type TabId,
  type TabItem,
} from '@/utils/tabs';

let handleMessage = (_message: HostMessage, _panelState: PanelState): void => {};
const session = useHostSession({
  onMessageProcessed: (message, panelState) => handleMessage(message, panelState),
});
const {
  state,
  busy,
  endpointInput,
  savedEndpoint,
  endpointError,
  endpointBusy,
  clearEndpointError,
  saveEndpoint,
  resetEndpoint,
  retryConnection,
  startService,
  notify,
  sendRequest,
} = session;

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

function hashTab(): TabId | null {
  const raw = window.location.hash.replace(/^#/, '');
  return isTabId(raw) ? raw : null;
}

const activeTab = ref<TabId>('rules');
const pendingTab = ref<TabId | null>(hashTab());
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
const canAction = computed(() => hasCapability(state.value.hello, 'action'));
const canSplit = computed(() => hasCapability(state.value.hello, 'split_routing'));
const engineActive = computed(() => isEngineActive(snapshot.value?.phase ?? 'Stopped'));
const ruleRuntimes = computed(() => snapshot.value?.rules ?? []);
const tabs = computed(() =>
  availableTabs({ connection: state.value.connection, hello: state.value.hello }),
);
const tabItems = computed<TabItem[]>(() =>
  tabs.value.map((id) => ({
    id,
    label: COPY.tabs[id],
    badge:
      id === 'rules' && rules.loaded.value ? rules.rules.value.length : undefined,
  })),
);
const showShell = computed(() => tabs.value.length > 0);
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
  if (lookup.rule !== null) {
    return `${COPY.rules.lookupRule(lookup.rule)} · ${matchedLookupHost.value ?? ''} → ${action} · ${COPY.rules.splitSources.manual}`;
  }
  if (lookup.source) {
    const label = COPY.rules.splitSources[lookup.source] ?? lookup.source;
    const suffix = lookup.detail ? `（${lookup.detail}）` : '';
    return `${COPY.rules.lookupNoRule} → ${action} · ${label}${suffix}`;
  }
  return `${COPY.rules.lookupNoRule} → ${action}`;
});

function syncHash(id: TabId): void {
  const next = `#${id}`;
  if (window.location.hash !== next) {
    window.history.replaceState(null, '', next);
  }
}

function selectTab(id: TabId): void {
  activeTab.value = id;
  syncHash(id);
}

watch(
  tabs,
  (list) => {
    if (!list.length) return;
    const preferred = pendingTab.value;
    pendingTab.value = null;
    if (preferred && list.includes(preferred)) {
      activeTab.value = preferred;
    } else if (!list.includes(activeTab.value)) {
      activeTab.value = initialTab(list) ?? list[0]!;
    }
    syncHash(activeTab.value);
  },
  { immediate: true },
);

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
  if (editorMode.value === 'edit' && editingIndex.value !== null) {
    let index: number | null = editingIndex.value;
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
  if (result.ok) closeEditor();
  else editorError.value = result.error ?? null;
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

function toggleEngine(): void {
  const current = view.value;
  if (!current || !canAction.value || busy.value) return;
  void session.sendAction(engineActionForState(current));
}

function toggleSysproxy(): void {
  const current = view.value;
  if (!current || !canAction.value || busy.value) return;
  void session.sendAction(sysproxyActionForState(current));
}

function toggleTun(): void {
  const current = view.value;
  if (!current || !canAction.value || busy.value || !current.runtime_view.tun_cap) return;
  void session.sendAction(tunActionForState(current));
}

function testAll(): void {
  if (!canAction.value || busy.value) return;
  void session.sendAction({ action: 'test_all' });
}

function toggleUpstream(index: number): void {
  const current = view.value;
  if (!current || !canAction.value || busy.value) return;
  void session.sendAction(upstreamEnabledAction(current, index));
}

function clearLogs(): void {
  if (!canAction.value || busy.value || state.value.logs.length === 0) return;
  void session.sendAction({ action: 'clear_logs' });
}
</script>

<template>
  <main class="options-root" :class="showShell ? 'options-shelled' : 'options-full'">
    <template v-if="showShell">
      <div class="options-shell">
        <TabSidebar
          variant="page"
          :tabs="tabItems"
          :active="activeTab"
          :aria-label="COPY.tabs.label"
          @select="selectTab"
        />
        <div class="options-workspace">
          <div v-if="toast || banner" class="notices">
            <div v-if="toast" class="toast" :class="`tone-${toast.tone}`" role="status">
              {{ toast.message }}
            </div>
            <div v-if="banner" class="banner" role="alert">{{ banner }}</div>
          </div>
          <div class="options-panels">
            <section
              v-show="activeTab === 'status'"
              id="panel-status"
              class="tab-panel"
              role="tabpanel"
              aria-labelledby="tab-status"
            >
              <header class="page-head">
                <div>
                  <h1>{{ COPY.tabs.status }}</h1>
                </div>
              </header>
              <ConnectionScreen
                v-if="state.connection === 'disconnected'"
                :connection="state.connection"
                :can-start-service="canStartService"
                :busy="busy"
                @retry="retryConnection"
                @start-service="startService"
              />
              <StatusPanel
                v-else
                :view="view"
                :busy="busy"
                :can-action="canAction"
                :update-ready="state.updateReady"
                @toggle-sysproxy="toggleSysproxy"
                @toggle-tun="toggleTun"
                @toggle-engine="toggleEngine"
                @test-all="testAll"
                @toggle-upstream="toggleUpstream"
              />
            </section>

            <section
              v-show="activeTab === 'rules'"
              id="panel-rules"
              class="tab-panel"
              role="tabpanel"
              aria-labelledby="tab-rules"
            >
              <template v-if="canRules">
                <header class="page-head">
                  <div>
                    <h1>{{ COPY.rules.title }}</h1>
                    <p class="page-subtitle">{{ COPY.rules.optionsSubtitle }}</p>
                  </div>
                  <span class="count-pill">{{ COPY.rules.rulesCount(rules.rules.value.length) }}</span>
                </header>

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
              <section v-else class="panel notice-panel">
                {{ COPY.rules.rulesUnsupported }}
              </section>
            </section>

            <section
              v-show="activeTab === 'logs'"
              id="panel-logs"
              class="tab-panel"
              role="tabpanel"
              aria-labelledby="tab-logs"
            >
              <header class="page-head">
                <div>
                  <h1>{{ COPY.panel.logs }}</h1>
                </div>
              </header>
              <LogsPanel
                :logs="state.logs"
                :busy="busy"
                :can-action="canAction"
                @clear="clearLogs"
              />
            </section>

            <section
              v-show="activeTab === 'settings'"
              id="panel-settings"
              class="tab-panel"
              role="tabpanel"
              aria-labelledby="tab-settings"
            >
              <EndpointSettingsPanel
                v-model="endpointInput"
                :saved-endpoint="savedEndpoint"
                :endpoint-error="endpointError"
                :endpoint-busy="endpointBusy"
                :busy="busy"
                @clear-error="clearEndpointError"
                @save="saveEndpoint"
                @reset="resetEndpoint"
              />
              <SplitRoutingPanel
                v-if="canSplit && view"
                :config="view.config"
                :runtime="view.runtime_view"
                :revision="view.config_revision"
                :busy="busy"
                :send-request="sendRequest"
                :notify="notify"
              />
            </section>
          </div>
        </div>
      </div>
    </template>

    <template v-else>
      <div v-if="toast || banner" class="notices notices-screen">
        <div v-if="toast" class="toast" :class="`tone-${toast.tone}`" role="status">
          {{ toast.message }}
        </div>
        <div v-if="banner" class="banner" role="alert">{{ banner }}</div>
      </div>
      <ConnectionScreen
        :connection="state.connection"
        :can-start-service="canStartService"
        :busy="busy"
        @retry="retryConnection"
        @start-service="startService"
      />
    </template>
  </main>
</template>
