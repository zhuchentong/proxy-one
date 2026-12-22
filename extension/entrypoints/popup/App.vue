<script lang="ts" setup>
import { computed, onMounted, ref, watch } from 'vue';
import { browser } from 'wxt/browser';

import RuleEditor from '@/components/RuleEditor.vue';
import RuleList from '@/components/RuleList.vue';
import { COPY } from '@/utils/copy';
import {
  activeBanner,
  bannerText,
  engineActionForState,
  hasCapability,
  isEngineActive,
  isTunEnabled,
  logLevelText,
  sysproxyActionForState,
  tunActionForState,
  upstreamLatencyText,
  upstreamStatusText,
  type PanelState,
} from '@/utils/panel';
import type {
  ConfigChangedEvent,
  HostMessage,
  RouteAction,
  RouteRule,
} from '@/utils/protocol';
import { createRuleController } from '@/utils/rule-controller';
import { normalizeHost, quickRuleDecision } from '@/utils/rules';
import { useHostSession } from '@/utils/session';
import { readActiveSite, type ActiveSite } from '@/utils/tab';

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
} = session;

const showEndpointSettings = ref(false);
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
    if (
      hasCapability(panelState.hello, 'rules') &&
      rules.loaded.value &&
      !rules.lookup.value &&
      hostDraft.value.trim()
    ) {
      void runLookup(false);
    }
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
};

const banner = computed(() => {
  const kind = activeBanner(state.value);
  return kind ? bannerText(kind) : null;
});
const toast = computed(() => state.value.toast);
const view = computed(() => state.value.state);
const runtime = computed(() => view.value?.runtime_view);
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
const canState = computed(() => hasCapability(state.value.hello, 'state'));
const canLogs = computed(() => hasCapability(state.value.hello, 'logs'));
const canAction = computed(() => hasCapability(state.value.hello, 'action'));
const canStartService = computed(() => hasCapability(state.value.hello, 'start_service'));
const canCustomEndpoint = computed(() =>
  hasCapability(state.value.hello, 'custom_endpoint'),
);
const canRules = computed(() => hasCapability(state.value.hello, 'rules'));
const endpointSummary = computed(() =>
  savedEndpoint.value ? COPY.endpoint.summaryCustom : COPY.endpoint.summaryDefault,
);
const sysproxyOn = computed(() => runtime.value?.sysproxy_on ?? false);
const tunEnabled = computed(() => isTunEnabled(view.value?.config));
const tunCap = computed(() => runtime.value?.tun_cap ?? false);
const upstreams = computed(() => snapshot.value?.upstreams ?? []);
const ruleRuntimes = computed(() => snapshot.value?.rules ?? []);
const upstreamNames = computed(() => {
  const fromConfig = view.value?.config.upstreams;
  if (Array.isArray(fromConfig)) {
    const names = fromConfig
      .map((u) => (u && typeof u.name === 'string' ? u.name : null))
      .filter((name): name is string => !!name);
    if (names.length) return names;
  }
  return upstreams.value.map((u) => u.name);
});
const logsNewestFirst = computed(() => [...state.value.logs].reverse());
const matchedRule = computed(() => rules.lookup.value?.rule ?? null);
const editorRule = computed<RouteRule | undefined>(() =>
  editingIndex.value !== null ? rules.rules.value[editingIndex.value] : undefined,
);
const matchedLookupHost = computed(() => {
  const index = rules.lookup.value?.rule;
  return index !== null && index !== undefined ? rules.rules.value[index]?.host : undefined;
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
  void browser.runtime.openOptionsPage();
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
    void runLookup(false);
  }
});

</script>

<template>
  <main class="popup">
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
        <a
          class="link"
          :href="COPY.notInstalled.installGuideUrl"
          target="_blank"
          rel="noreferrer"
        >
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
              @keyup.enter="runLookup()"
            />
            <input
              v-model="portDraft"
              class="site-port"
              type="text"
              inputmode="numeric"
              :placeholder="COPY.rules.sitePortPlaceholder"
              :disabled="rules.busy.value"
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
              {{
                rules.lookup.value.action === 'direct'
                  ? COPY.rules.lookupDefaultDirect
                  : COPY.rules.lookupDefaultProxy
              }}
            </p>
            <p v-if="!rules.lookup.value.engine_running" class="lookup-detail engine-off">
              {{ COPY.rules.lookupEngineStopped }}
            </p>
          </div>

          <div class="quick-actions">
            <button
              class="quick-btn"
              type="button"
              :disabled="rules.busy.value"
              @click="quickAction('direct')"
            >
              {{ COPY.rules.quickDirect }}
            </button>
            <button
              class="quick-btn"
              type="button"
              :disabled="rules.busy.value"
              @click="quickAction('proxy')"
            >
              {{ COPY.rules.quickProxy }}
            </button>
            <button
              class="quick-btn cf"
              type="button"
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

      <template v-if="canState">
        <template v-if="view && snapshot && runtime">
          <header class="header secondary-header">
            <img src="/icon/128.png" class="logo" alt="" />
            <div class="header-main">
              <div class="phase" :class="phaseClass">
                <span class="phase-dot"></span>{{ phaseLabel }}
              </div>
              <div class="addr">{{ snapshot.listen }}</div>
            </div>
            <span class="version">{{ COPY.panel.versionPrefix }}{{ runtime.daemon_version }}</span>
          </header>

          <div v-if="state.updateReady" class="update-line">
            {{ COPY.panel.updateReady }}
          </div>

          <div v-if="canAction" class="toggles">
            <button
              class="toggle"
              :class="{ on: sysproxyOn }"
              type="button"
              :aria-pressed="sysproxyOn"
              :disabled="busy"
              @click="toggleSysproxy"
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
              @click="toggleTun"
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
              @click="toggleEngine"
            >
              {{
                busy
                  ? COPY.panel.processing
                  : engineActive
                    ? COPY.panel.stopEngine
                    : COPY.panel.startEngine
              }}
            </button>
            <button class="btn btn-primary" type="button" :disabled="busy" @click="testAll">
              {{ COPY.panel.testAll }}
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
              >
                <span class="upstream-name">
                  <i class="dot" :class="`dot-${upstream.status.toLowerCase()}`"></i>
                  {{ upstream.name }}
                </span>
                <span class="upstream-status" :class="`status-${upstream.status.toLowerCase()}`">
                  {{ upstreamStatusText(upstream) }}
                </span>
                <span class="upstream-latency">{{ upstreamLatencyText(upstream) }}</span>
              </li>
            </ul>
            <p v-else class="empty">{{ COPY.panel.emptyUpstreams }}</p>
          </section>
        </template>
        <section v-else class="screen screen-center">
          <div class="spinner" aria-hidden="true"></div>
          <p class="screen-body">{{ COPY.panel.stateLoading }}</p>
        </section>
      </template>

      <section v-if="canLogs" class="section logs-section">
        <div class="section-head">
          <span>{{ COPY.panel.logs }}</span>
          <button
            v-if="canAction"
            class="link-button"
            type="button"
            :disabled="busy || state.logs.length === 0"
            @click="clearLogs"
          >
            {{ COPY.panel.clearLogs }}
          </button>
        </div>
        <div v-if="logsNewestFirst.length" class="logs" role="log">
          <div
            v-for="(entry, index) in logsNewestFirst"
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

    <section
      v-if="canCustomEndpoint && state.connection !== 'connecting'"
      class="endpoint-settings"
    >
      <button
        class="endpoint-head"
        type="button"
        :aria-expanded="showEndpointSettings"
        @click="showEndpointSettings = !showEndpointSettings"
      >
        <span>{{ COPY.endpoint.title }}</span>
        <span class="endpoint-head-meta">
          <span class="endpoint-summary">{{ endpointSummary }}</span>
          <span>{{ showEndpointSettings ? COPY.endpoint.hide : COPY.endpoint.show }}</span>
        </span>
      </button>
      <div v-if="showEndpointSettings" class="endpoint-body">
        <label class="field-label" for="endpoint-input">{{ COPY.endpoint.label }}</label>
        <input
          id="endpoint-input"
          v-model="endpointInput"
          class="endpoint-input"
          type="text"
          :placeholder="COPY.endpoint.placeholder"
          :disabled="endpointBusy || busy"
          @input="clearEndpointError"
          @keyup.enter="saveEndpoint"
        />
        <p class="endpoint-hint">{{ COPY.endpoint.hint }}</p>
        <p v-if="endpointError" class="endpoint-error" role="alert">{{ endpointError }}</p>
        <div class="endpoint-actions">
          <button
            class="btn btn-primary"
            type="button"
            :disabled="endpointBusy || busy"
            @click="saveEndpoint"
          >
            {{ endpointBusy ? COPY.endpoint.saving : COPY.endpoint.save }}
          </button>
          <button
            class="btn btn-secondary"
            type="button"
            :disabled="endpointBusy || busy"
            @click="resetEndpoint"
          >
            {{ COPY.endpoint.reset }}
          </button>
        </div>
      </div>
    </section>
  </main>
</template>
