<script lang="ts" setup>
import { computed, onMounted, ref, watch } from 'vue';
import { browser } from 'wxt/browser';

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
import { normalizeHost, quickRuleDecision, ruleDetail } from '@/utils/rules';
import { useHostSession } from '@/utils/session';
import { readActiveSite, type ActiveSite } from '@/utils/tab';
import {
  availableTabs,
  resolveActiveTab,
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
  notify,
  sendRequest,
} = session;

const activeTab = ref<TabId>('rules');
const hostDraft = ref('');
const portDraft = ref('');
const activeSite = ref<ActiveSite | null>(null);
const editorMode = ref<'add' | 'edit' | null>(null);
const editingIndex = ref<number | null>(null);
const editorError = ref<string | null>(null);
const editorSession = ref(0);
const editingBase = ref<RouteRule | null>(null);
const editingConflict = ref(false);

let disposed = false;

const rules = createRuleController({
  transport: {
    sendRequest: (kind, fields) => session.sendRequest(kind, fields),
  },
  notify: (tone, message) => session.notify(tone, message),
});

handleMessage = (message, panelState) => {
  if (message.kind === 'state') {
    rules.applySnapshot(message.state.config, message.state.config_revision);
    maybeAutoLookup();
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
      maybeAutoLookup();
    }
  }
  void panelState;
};

const banner = computed(() => {
  const kind = activeBanner(state.value);
  return kind ? bannerText(kind) : null;
});
const toast = computed(() => state.value.toast);
const view = computed(() => state.value.state);
const snapshot = computed(() => view.value?.runtime_view?.snapshot);
const engineActive = computed(() => isEngineActive(snapshot.value?.phase ?? 'Stopped'));
const canAction = computed(() => hasCapability(state.value.hello, 'action'));
const canStartService = computed(() => hasCapability(state.value.hello, 'start_service'));
const canRules = computed(() => hasCapability(state.value.hello, 'rules'));
const canSplit = computed(() => hasCapability(state.value.hello, 'split_routing'));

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

const ruleRuntimes = computed(() => snapshot.value?.rules ?? []);
const upstreamNames = computed(() => {
  const fromConfig = view.value?.config.upstreams;
  if (Array.isArray(fromConfig)) {
    const names = fromConfig
      .map((u) => (u && typeof u.name === 'string' ? u.name : null))
      .filter((name): name is string => !!name);
    if (names.length) return names;
  }
  return (snapshot.value?.upstreams ?? []).map((u) => u.name);
});
const matchedRule = computed(() => rules.lookup.value?.rule ?? null);
const currentAction = computed<RouteAction | null>(() => rules.lookup.value?.action ?? null);
const matchedRuleItem = computed(() =>
  matchedRule.value !== null ? rules.rules.value[matchedRule.value] : undefined,
);
const matchedRuleDetail = computed(() =>
  matchedRuleItem.value ? ruleDetail(matchedRuleItem.value) : '',
);
const editorRule = computed<RouteRule | undefined>(() =>
  editingIndex.value !== null ? rules.rules.value[editingIndex.value] : undefined,
);
const matchedLookupHost = computed(() => {
  const index = rules.lookup.value?.rule;
  return index !== null && index !== undefined ? rules.rules.value[index]?.host : undefined;
});
const lookupSourceText = computed(() => {
  const lookup = rules.lookup.value;
  if (!lookup) return '';
  if (lookup.rule !== null) return '';
  if (lookup.source === 'default') return COPY.rules.lookupDefaultProxy;
  if (lookup.source === 'bypass' || lookup.source === 'no_upstream') {
    return COPY.rules.lookupDefaultDirect;
  }
  if (!lookup.source) {
    return lookup.action === 'direct'
      ? COPY.rules.lookupDefaultDirect
      : COPY.rules.lookupDefaultProxy;
  }
  const label = COPY.rules.splitSources[lookup.source] ?? lookup.source;
  const detail = lookup.detail ? `（${lookup.detail}）` : '';
  return COPY.rules.lookupSource(label, detail ? lookup.detail : undefined);
});
const editorSiteHost = computed(() =>
  activeSite.value?.host ?? (hostDraft.value ? normalizeHost(hostDraft.value) : undefined),
);

watch(
  () => state.value.connection,
  (connection) => {
    if (connection !== 'connected') {
      rules.reset();
      editorMode.value = null;
      editingIndex.value = null;
    }
  },
);

watch(canRules, (supported) => {
  if (!supported) {
    rules.reset();
    editorMode.value = null;
    editingIndex.value = null;
  }
});

watch(
  tabs,
  (list) => {
    if (!list.length) return;
    activeTab.value = resolveActiveTab(activeTab.value, list) ?? 'rules';
  },
  { immediate: true },
);

function parsePortDraft(): number | null {
  const raw = portDraft.value.trim();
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

function maybeAutoLookup(): void {
  if (!hasCapability(state.value.hello, 'rules')) return;
  if (!rules.loaded.value || rules.lookup.value || rules.lookupLoading.value) return;
  if (!hostDraft.value.trim()) return;
  void runLookup(false);
}

async function runLookup(showError = true): Promise<void> {
  const host = hostDraft.value.trim();
  if (!host) {
    if (showError) session.notify('warn', COPY.rules.sitePlaceholder);
    return;
  }
  const port = parsePortDraft();
  if (port === null) return;
  await rules.lookupHost(host, port);
}

function applySite(site: ActiveSite): void {
  activeSite.value = site;
  if (!hostDraft.value.trim()) {
    hostDraft.value = site.host;
    portDraft.value = String(site.port);
  }
}

async function quickAction(action: RouteAction): Promise<void> {
  const host = hostDraft.value.trim();
  if (!host) {
    session.notify('warn', COPY.rules.sitePlaceholder);
    return;
  }
  if (!rules.loaded.value) {
    session.notify('warn', COPY.rules.notLoaded);
    return;
  }
  const port = parsePortDraft();
  if (port === null) return;
  const lookup = await rules.lookupHost(host, port);
  if (!lookup) return;
  const decision = quickRuleDecision(rules.rules.value, lookup, host, port, action);
  if (decision.kind === 'noop') {
    session.notify(
      'info',
      COPY.rules.quickUnchanged(COPY.rules.actions[action] ?? action),
    );
    return;
  }
  if (decision.kind === 'update') {
    const result = await rules.updateRule(decision.index, decision.rule);
    if (result.conflict) {
      editorMode.value = null;
      editingIndex.value = null;
    }
  } else {
    await rules.addRule(decision.rule, 0);
  }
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
        rule.host === base.host && (rule.port ?? null) === (base.port ?? null),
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
      if (result.conflict) {
        editingConflict.value = true;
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

function editRuleByIndex(index: number): void {
  openEdit(index);
}

function deleteRuleByIndex(index: number): void {
  void rules.deleteRule(index);
}

function moveRule(from: number, to: number): void {
  void rules.moveRule(from, to);
}

function setRuleEnabled(index: number, on: boolean): void {
  void rules.setRuleEnabled(index, on);
}

function testRule(index: number): void {
  void rules.testRule(index, engineActive.value);
}

function refreshRules(): void {
  void rules.loadRules();
}

function manageRules(): void {
  const url = `${browser.runtime.getURL('/options.html')}#rules`;
  void browser.tabs.create({ url });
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

function startService(): void {
  void session.startService();
}

onMounted(async () => {
  const site = await readActiveSite();
  if (disposed) return;
  if (site) applySite(site);
  if (
    site &&
    canRules.value &&
    rules.loaded.value &&
    state.value.connection === 'connected'
  ) {
    maybeAutoLookup();
  }
});
</script>

<template>
  <main class="popup" :class="showShell ? 'popup-shelled' : 'popup-full'">
    <template v-if="showShell">
      <div class="popup-shell">
        <TabSidebar
          variant="compact"
          :tabs="tabItems"
          :active="activeTab"
          :aria-label="COPY.tabs.label"
          @select="activeTab = $event"
        />
        <div class="workspace">
          <div v-if="toast || banner" class="notices">
            <div v-if="toast" class="toast" :class="`tone-${toast.tone}`" role="status">
              {{ toast.message }}
            </div>
            <div v-if="banner" class="banner" role="alert">{{ banner }}</div>
          </div>
          <div class="panels">
            <section
              v-show="activeTab === 'status'"
              id="panel-status"
              class="tab-panel"
              role="tabpanel"
              aria-labelledby="tab-status"
            >
              <ConnectionScreen
                v-if="state.connection === 'disconnected'"
                :connection="state.connection"
                :can-start-service="canStartService"
                :busy="busy"
                fill
                @retry="retryConnection"
                @start-service="startService"
              />
              <StatusPanel
                v-else
                :view="view"
                :busy="busy"
                :can-action="canAction"
                :update-ready="state.updateReady"
                fill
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
              <section v-if="canRules" class="rules-section">
                <div class="section-head rules-head">
                  <span>{{ COPY.rules.title }}</span>
                  <span class="rules-head-actions">
                    <span class="section-meta">{{ COPY.rules.rulesCount(rules.rules.value.length) }}</span>
                    <button class="link-button" type="button" :disabled="rules.loading.value" @click="refreshRules">
                      {{ COPY.rules.refresh }}
                    </button>
                    <button class="link-button" type="button" @click="manageRules">
                      {{ COPY.rules.manageAll }}
                    </button>
                  </span>
                </div>

                <div class="site-card">
                  <label class="field-label" for="site-host">{{ COPY.rules.currentSite }}</label>
                  <div class="site-query-row">
                    <input
                      id="site-host"
                      v-model="hostDraft"
                      class="site-input"
                      type="text"
                      :placeholder="COPY.rules.sitePlaceholder"
                      :disabled="rules.busy.value"
                      @input="rules.clearLookup()"
                      @keyup.enter="runLookup()"
                    />
                    <input
                      v-model="portDraft"
                      class="site-port"
                      type="text"
                      inputmode="numeric"
                      :placeholder="COPY.rules.sitePortPlaceholder"
                      :disabled="rules.busy.value"
                      @input="rules.clearLookup()"
                      @keyup.enter="runLookup()"
                    />
                    <button
                      class="btn btn-secondary site-query-btn"
                      type="button"
                      :disabled="rules.busy.value || rules.lookupLoading.value"
                      @click="runLookup()"
                    >
                      {{ COPY.rules.lookup }}
                    </button>
                  </div>

                  <p v-if="rules.lookupError.value" class="lookup-line error">{{ rules.lookupError.value }}</p>
                  <p v-else-if="rules.lookupLoading.value" class="lookup-line">{{ COPY.rules.lookupLoading }}</p>
                  <div v-else-if="rules.lookup.value" class="lookup-result">
                    <div class="lookup-primary">
                      <span v-if="rules.lookup.value.rule !== null" class="lookup-rule">
                        {{ COPY.rules.lookupRule(rules.lookup.value.rule) }}
                        <template v-if="matchedLookupHost"> · {{ matchedLookupHost }}</template>
                      </span>
                      <span v-else>{{ COPY.rules.lookupNoRule }}</span>
                      <span class="badge" :class="`action-${rules.lookup.value.action}`">
                        {{ COPY.rules.actions[rules.lookup.value.action] }}
                      </span>
                    </div>
                    <p v-if="rules.lookup.value.rule === null" class="lookup-detail">
                      {{ lookupSourceText }}
                    </p>
                    <p v-else-if="matchedRuleDetail" class="lookup-detail matched-detail">
                      {{ matchedRuleDetail }}
                    </p>
                    <p v-if="!rules.lookup.value.engine_running" class="lookup-detail engine-off">
                      {{ COPY.rules.lookupEngineStopped }}
                    </p>
                  </div>

                  <div class="quick-actions">
                    <button
                      class="quick-btn direct"
                      :class="{ active: currentAction === 'direct' }"
                      type="button"
                      :aria-pressed="currentAction === 'direct'"
                      :disabled="rules.busy.value"
                      @click="quickAction('direct')"
                    >
                      {{ COPY.rules.quickDirect }}
                    </button>
                    <button
                      class="quick-btn proxy"
                      :class="{ active: currentAction === 'proxy' }"
                      type="button"
                      :aria-pressed="currentAction === 'proxy'"
                      :disabled="rules.busy.value"
                      @click="quickAction('proxy')"
                    >
                      {{ COPY.rules.quickProxy }}
                    </button>
                    <button
                      class="quick-btn cf"
                      :class="{ active: currentAction === 'cf' }"
                      type="button"
                      :aria-pressed="currentAction === 'cf'"
                      :disabled="rules.busy.value"
                      @click="quickAction('cf')"
                    >
                      {{ COPY.rules.quickCf }}
                    </button>
                  </div>
                  <p class="site-hint">{{ COPY.rules.quickHint }}</p>

                  <div class="site-actions">
                    <button class="btn btn-primary" type="button" :disabled="rules.busy.value" @click="openAdd">
                      {{ COPY.rules.addCondition }}
                    </button>
                    <button
                      v-if="matchedRule !== null && rules.rules.value[matchedRule]"
                      class="btn btn-secondary"
                      type="button"
                      :disabled="rules.busy.value"
                      @click="openEdit(matchedRule)"
                    >
                      {{ COPY.rules.editMatched }}
                    </button>
                  </div>
                </div>

                <RuleEditor
                  v-if="editorMode"
                  :key="`editor-${editorSession}`"
                  :rule="editorRule"
                  :site-host="editorSiteHost"
                  :upstream-names="upstreamNames"
                  :saving="rules.busy.value"
                  :error="editorError"
                  @save="saveRule"
                  @cancel="closeEditor"
                  @delete="deleteEditedRule"
                />

                <p v-if="rules.loadError.value" class="lookup-line error">{{ rules.loadError.value }}</p>
                <p v-else-if="rules.loading.value && !rules.loaded.value" class="lookup-line">
                  {{ COPY.rules.loadingRules }}
                </p>
                <RuleList
                  v-else
                  :rules="rules.rules.value"
                  :runtimes="ruleRuntimes"
                  :busy="rules.busy.value"
                  :engine-running="engineActive"
                  :matched-rule="matchedRule"
                  @edit="editRuleByIndex"
                  @delete="deleteRuleByIndex"
                  @move="moveRule"
                  @set-enabled="setRuleEnabled"
                  @test="testRule"
                />

                <div class="rules-footer">
                  <button class="link-button" type="button" :disabled="rules.busy.value" @click="openAdd">
                    {{ COPY.rules.addRule }}
                  </button>
                </div>
              </section>

              <p v-else-if="state.hello" class="rules-unsupported">{{ COPY.rules.rulesUnsupported }}</p>
            </section>

            <section
              v-show="activeTab === 'logs'"
              id="panel-logs"
              class="tab-panel"
              role="tabpanel"
              aria-labelledby="tab-logs"
            >
              <LogsPanel
                :logs="state.logs"
                :busy="busy"
                :can-action="canAction"
                fill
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
