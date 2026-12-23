<script lang="ts" setup>
import { nextTick } from 'vue';

import { COPY } from '@/utils/copy';
import type { TabId, TabItem } from '@/utils/tabs';

const props = withDefaults(
  defineProps<{
    tabs: TabItem[];
    active: TabId | null;
    variant?: 'compact' | 'page';
    ariaLabel?: string;
  }>(),
  {
    variant: 'compact',
    ariaLabel: COPY.tabs.label,
  },
);

const emit = defineEmits<{
  select: [id: TabId];
}>();

function selectTab(id: TabId): void {
  emit('select', id);
}

function moveFocus(event: KeyboardEvent, index: number): void {
  const count = props.tabs.length;
  if (!count) return;
  let next = index;
  if (event.key === 'ArrowDown' || event.key === 'ArrowRight') {
    next = (index + 1) % count;
  } else if (event.key === 'ArrowUp' || event.key === 'ArrowLeft') {
    next = (index - 1 + count) % count;
  } else if (event.key === 'Home') {
    next = 0;
  } else if (event.key === 'End') {
    next = count - 1;
  } else {
    return;
  }
  event.preventDefault();
  const target = props.tabs[next];
  if (!target) return;
  emit('select', target.id);
  const root = (event.currentTarget as HTMLElement | null)?.parentElement;
  void nextTick(() => {
    root?.querySelectorAll<HTMLElement>('[role="tab"]')[next]?.focus();
  });
}
</script>

<template>
  <nav
    class="tab-rail"
    :class="`tab-rail-${variant}`"
    role="tablist"
    :aria-label="ariaLabel"
    aria-orientation="vertical"
  >
    <div v-if="variant === 'page'" class="tab-brand">
      <img src="/icon/icon.svg" class="brand-logo" alt="" />
      <span class="brand-name">ProxyOne</span>
    </div>

    <button
      v-for="(tab, index) in tabs"
      :id="`tab-${tab.id}`"
      :key="tab.id"
      class="tab-btn"
      :class="{ active: tab.id === active }"
      type="button"
      role="tab"
      :aria-selected="tab.id === active"
      :aria-controls="`panel-${tab.id}`"
      :tabindex="tab.id === active ? 0 : -1"
      @click="selectTab(tab.id)"
      @keydown="moveFocus($event, index)"
    >
      <svg
        class="tab-icon"
        viewBox="0 0 24 24"
        width="18"
        height="18"
        fill="none"
        stroke="currentColor"
        stroke-width="1.8"
        stroke-linecap="round"
        stroke-linejoin="round"
        aria-hidden="true"
      >
        <template v-if="tab.id === 'status'">
          <path d="M4 11.5 12 4l8 7.5" />
          <path d="M6.5 10.5V20h11v-9.5" />
          <path d="M10 20v-5h4v5" />
        </template>
        <template v-else-if="tab.id === 'rules'">
          <circle cx="6" cy="6" r="2.2" />
          <circle cx="18" cy="18" r="2.2" />
          <path d="M8.2 6H14a3 3 0 0 1 3 3v3" />
          <path d="M15.8 18H10a3 3 0 0 1-3-3v-3" />
        </template>
        <template v-else-if="tab.id === 'logs'">
          <path d="M6 3.5h8l4 4V20.5H6z" />
          <path d="M14 3.5v4h4" />
          <path d="M9 12h6M9 15.5h6M9 8.5h2" />
        </template>
        <template v-else>
          <circle cx="12" cy="12" r="3.2" />
          <path
            d="M12 2.8v2.4M12 18.8v2.4M4.5 12H2.1M21.9 12h-2.4M6.7 6.7 5 5M19 19l-1.7-1.7M17.3 6.7 19 5M5 19l1.7-1.7"
          />
        </template>
      </svg>
      <span class="tab-label">{{ tab.label }}</span>
      <span v-if="tab.badge !== undefined" class="tab-badge">{{ tab.badge }}</span>
    </button>
  </nav>
</template>

<style scoped>
.tab-rail {
  display: flex;
  flex-direction: column;
  flex: none;
  background: var(--surface);
}

.tab-rail-compact {
  width: 84px;
  height: 100%;
  gap: 4px;
  padding: 10px 6px;
  border-right: 1px solid var(--border);
}

.tab-rail-page {
  width: 204px;
  gap: 6px;
  padding: 14px 10px;
  border: 1px solid var(--border);
  border-radius: 14px;
  position: sticky;
  top: 16px;
  align-self: flex-start;
}

.tab-brand {
  display: flex;
  align-items: center;
  gap: 8px;
  padding: 4px 8px 14px;
  color: var(--text);
  font-size: 15px;
  font-weight: 800;
  letter-spacing: 0.01em;
}

.brand-logo {
  width: 26px;
  height: 26px;
  border-radius: 7px;
  flex: none;
}

.tab-btn {
  position: relative;
  display: flex;
  align-items: center;
  width: 100%;
  border: 0;
  border-radius: 9px;
  background: transparent;
  color: var(--muted);
  font-family: inherit;
  font-size: 12px;
  font-weight: 600;
  cursor: pointer;
  transition:
    background 0.15s ease,
    color 0.15s ease;
}

.tab-btn:hover:not(.active) {
  background: var(--hover);
  color: var(--text);
}

.tab-btn:focus-visible {
  outline: 2px solid color-mix(in srgb, var(--accent) 45%, transparent);
  outline-offset: 1px;
}

.tab-btn.active {
  background: var(--accent-soft);
  color: var(--accent);
}

.tab-btn.active::before {
  content: '';
  position: absolute;
  left: 0;
  top: 8px;
  bottom: 8px;
  width: 3px;
  border-radius: 0 3px 3px 0;
  background: var(--accent);
}

.tab-icon {
  flex: none;
}

/* popup 紧凑竖排标签 */
.tab-rail-compact .tab-btn {
  flex-direction: column;
  justify-content: center;
  gap: 4px;
  padding: 9px 4px;
  font-size: 11px;
}

.tab-rail-compact .tab-badge {
  position: absolute;
  top: 4px;
  right: 6px;
  min-width: 16px;
  padding: 0 4px;
  border-radius: 999px;
  background: var(--accent);
  color: var(--accent-fg);
  font-size: 9px;
  font-weight: 700;
  line-height: 16px;
  text-align: center;
}

/* options 页面横排标签 */
.tab-rail-page .tab-btn {
  gap: 8px;
  padding: 9px 10px;
  font-size: 13px;
  text-align: left;
}

.tab-rail-page .tab-btn.active::before {
  left: -1px;
  top: 7px;
  bottom: 7px;
}

.tab-rail-page .tab-label {
  flex: 1;
  min-width: 0;
}

.tab-rail-page .tab-badge {
  flex: none;
  min-width: 20px;
  padding: 1px 6px;
  border-radius: 999px;
  background: var(--neutral-soft);
  color: var(--muted);
  font-size: 10.5px;
  font-weight: 700;
  line-height: 16px;
  text-align: center;
}

.tab-rail-page .tab-btn.active .tab-badge {
  background: color-mix(in srgb, var(--accent) 18%, transparent);
  color: var(--accent);
}

@media (max-width: 720px) {
  .tab-rail-page {
    position: static;
    width: 100%;
    flex-direction: row;
    align-items: center;
    gap: 4px;
    padding: 8px 10px;
    border-radius: 12px;
    overflow-x: auto;
  }

  .tab-rail-page .tab-brand {
    flex: none;
    padding: 0 10px 0 2px;
  }

  .tab-rail-page .tab-btn {
    flex: none;
    width: auto;
    padding: 8px 10px;
  }

  .tab-rail-page .tab-btn.active::before {
    display: none;
  }

  .tab-rail-page .tab-btn.active {
    box-shadow: inset 0 -2px 0 var(--accent);
  }
}
</style>
