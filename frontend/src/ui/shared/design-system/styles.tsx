export const BCSP_DESIGN_SYSTEM_CSS = String.raw`
@layer bcsp-tokens {
  :root {
    color-scheme: dark;
    --bcsp-paper: #1e1e1e;
    --bcsp-paper-raised: #252526;
    --bcsp-surface-2: #2d2d2d;
    --bcsp-field: #313131;
    --bcsp-surface-3: #383838;
    --bcsp-surface-selected: #20333f;
    --bcsp-accent-tint: var(--bcsp-surface-selected);
    --bcsp-info-tint: var(--bcsp-surface-selected);
    --bcsp-accent-tint-strong: #1c3e55;
    --bcsp-hover: rgba(255, 255, 255, 0.047);
    --bcsp-control-hover: color-mix(in srgb, var(--bcsp-surface-2), var(--bcsp-accent-ink) 4.7%);
    --bcsp-hover-soft: rgba(255, 255, 255, 0.02);
    --bcsp-scrim: rgba(0, 0, 0, 0.6);

    --bcsp-ink: #d4d4d4;
    --bcsp-ink-2: #b7b7b7;
    --bcsp-ink-muted: #9b9b9b;
    --bcsp-ink-faint: var(--bcsp-ink-muted);
    --bcsp-muted-ink: var(--bcsp-ink-muted);
    --bcsp-ink-disabled: #6b6b6b;
    --bcsp-line: #3b3b3b;
    --bcsp-line-soft: #343434;
    --bcsp-line-control: #454545;
    --bcsp-line-strong: #7a7a7a;

    --bcsp-accent: #0e639c;
    --bcsp-accent-hover: #1475b2;
    --bcsp-accent-active: #0c5485;
    --bcsp-accent-line: #2072a7;
    --bcsp-accent-ink: #ffffff;
    --bcsp-accent-text: #4daafc;
    --bcsp-focus: #007fd4;
    --bcsp-info: var(--bcsp-accent-text);
    --bcsp-info-line: #3a5a6b;
    --bcsp-ok: #73c991;
    --bcsp-ok-mark: #2ea043;
    --bcsp-ok-tint: #253c2a;
    --bcsp-ok-line: #305d39;
    --bcsp-warn: #cca700;
    --bcsp-warn-tint: #403a20;
    --bcsp-warn-line: #756623;
    --bcsp-danger: #efb1a8;
    --bcsp-danger-mark: #f14c4c;
    --bcsp-danger-fill: #c24040;
    --bcsp-danger-fill-hover: #ab3838;
    --bcsp-danger-fill-active: #9b3333;
    --bcsp-danger-tint: #4d2424;
    --bcsp-danger-line: #865050;

    --bcsp-radius-1: 2px;
    --bcsp-radius-2: 3px;
    --bcsp-radius-3: 4px;
    --bcsp-radius-pill: 999px;
    --bcsp-elev-1: none;
    --bcsp-elev-2: 0 4px 16px rgba(0, 0, 0, 0.33);
    --bcsp-elev-up: none;

    --bcsp-space-0: 0.25rem;
    --bcsp-space-1: 0.5rem;
    --bcsp-space-2: 0.75rem;
    --bcsp-space-3: 1rem;
    --bcsp-space-4: 1.5rem;
    --bcsp-space-5: 2rem;
    --bcsp-space-6: 3rem;
    --bcsp-space-7: 4rem;
    --bcsp-control-h: 2.75rem;
    --bcsp-control-h-sm: 2.75rem;
    --bcsp-check-size: 1.125rem;
    --bcsp-text-input: 1rem;
    --bcsp-gutter: clamp(0.75rem, 1.25vw, 1.125rem);
    --bcsp-content-max: 100rem;
    --bcsp-detail-max: 55rem;
    --bcsp-nav-h: 3rem;
    --bcsp-navigation-height: 3rem;
    --bcsp-rail-offset: 0px;

    --bcsp-font-sans: 'Segoe UI', 'Microsoft YaHei', system-ui, -apple-system, 'PingFang SC', 'Hiragino Sans GB', Roboto, 'Noto Sans CJK SC', 'Noto Sans SC', sans-serif;
    --bcsp-font-mono: 'Cascadia Code', 'Cascadia Mono', Consolas, ui-monospace, 'SF Mono', Menlo, 'Roboto Mono', monospace;
    --bcsp-font-display: var(--bcsp-font-sans);
    --bcsp-font-data: var(--bcsp-font-mono);
    --bcsp-text-micro: 0.6875rem; --bcsp-lh-micro: 1rem;
    --bcsp-text-meta: 0.75rem; --bcsp-lh-meta: 1.125rem;
    --bcsp-text-data: 0.75rem; --bcsp-lh-data: 1.125rem;
    --bcsp-text-body: 0.8125rem; --bcsp-lh-body: 1.25rem;
    --bcsp-text-body-lg: var(--bcsp-text-body); --bcsp-lh-body-lg: var(--bcsp-lh-body);
    --bcsp-text-subtitle: 0.8125rem; --bcsp-lh-subtitle: 1.25rem;
    --bcsp-text-title: 0.9375rem; --bcsp-lh-title: 1.375rem;
    --bcsp-text-display: 1rem; --bcsp-lh-display: 1.375rem;
    --bcsp-text-stat: 1rem; --bcsp-lh-stat: 1.375rem;

    /* ---- Z-index ---- */
    --bcsp-z-sticky-sub: 1;   /* sub-layer sticky bars: rail group heads, page save bar */
    --bcsp-z-rail-sticky: 2;
    --bcsp-z-rail-footer: 3;
    --bcsp-z-results-head: 4;
    --bcsp-z-nav: 10;
    --bcsp-z-readiness: 15;
    --bcsp-z-popover: 20;
    --bcsp-z-skip: 25;
    --bcsp-z-toast: 30;
    --bcsp-z-sync: 40;

    /* ---- Motion ---- */
    --bcsp-ease-out: cubic-bezier(0.16, 1, 0.3, 1);
    --bcsp-dur-1: 120ms;
    --bcsp-dur-2: 180ms;

    font-family: var(--bcsp-font-sans);
    font-size: 100%;
    line-height: 1.5;
    color: var(--bcsp-ink);
    background: var(--bcsp-paper);
    font-synthesis: none;
    -webkit-font-smoothing: antialiased;
    text-rendering: optimizeLegibility;
  }
}

@media (pointer: fine) {
  html {
    --bcsp-space-0: 0.125rem;
    --bcsp-space-1: 0.25rem;
    --bcsp-space-2: 0.5rem;
    --bcsp-space-3: 0.75rem;
    --bcsp-space-4: 1rem;
    --bcsp-space-5: 1.5rem;
    --bcsp-space-6: 2rem;
    --bcsp-space-7: 3rem;
    --bcsp-control-h: 1.75rem;
    --bcsp-control-h-sm: 1.5rem;
    --bcsp-check-size: 0.875rem;
    --bcsp-text-input: 0.8125rem;
  }
}

/* ---- Global rules that live with the tokens ---- */
*,
*::before,
*::after {
  box-sizing: border-box;
}

/* The hidden attribute wins over any module display rule. */
[hidden] {
  display: none !important;
}

html {
  min-width: 20rem;
  background: var(--bcsp-paper);
  scroll-behavior: auto;
}

body {
  min-width: 20rem;
  min-height: 100dvh;
  margin: 0;
  color: var(--bcsp-ink);
  background-color: var(--bcsp-paper);
  font-family: var(--bcsp-font-sans);
  font-size: var(--bcsp-text-body);
  line-height: var(--bcsp-lh-body);
}

#root {
  min-height: 100dvh;
}

input,
select,
textarea,
progress,
button {
  font: inherit;
  accent-color: var(--bcsp-accent-text);
}

button,
a {
  -webkit-tap-highlight-color: transparent;
}

:focus-visible {
  outline: 2px solid var(--bcsp-focus);
  outline-offset: 1px;
}

::selection {
  color: var(--bcsp-ink);
  background: var(--bcsp-accent-tint-strong);
}

::placeholder {
  color: var(--bcsp-ink-faint);
  opacity: 1;
}

b,
strong,
h1,
h2,
h3,
h4,
h5,
h6 {
  font-weight: 600;
}

h2,
h3 {
  text-wrap: balance;
}

samp,
data,
code,
kbd {
  font-family: var(--bcsp-font-mono);
  font-variant-ligatures: none;
  font-variant-numeric: tabular-nums;
}

input[type='checkbox'],
input[type='radio'] {
  width: var(--bcsp-check-size);
  height: var(--bcsp-check-size);
  flex: none;
  margin: 0;
  accent-color: var(--bcsp-accent-text);
}

input[type='range'] {
  min-height: var(--bcsp-control-h);
  margin: 0;
  accent-color: var(--bcsp-accent-text);
}

/* ---- Locale: Simplified Chinese (scoped by the shell's data-bcsp-locale) ---- */
[data-bcsp-locale='zh-CN'] {
  --bcsp-text-micro: 0.75rem;
  --bcsp-lh-micro: 1.125rem;
  --bcsp-lh-meta: 1.1875rem;
  --bcsp-lh-body: 1.3125rem;
  --bcsp-lh-body-lg: var(--bcsp-lh-body);
  --bcsp-lh-title: 1.5rem;
  --bcsp-lh-display: 1.5rem;
  line-height: var(--bcsp-lh-body);
  word-break: normal;
  overflow-wrap: anywhere;
  line-break: strict;
}

/* ---- Scroll regions: scrollbar hidden until hover / focus-within, no reserved gutter (spec 11.2).
   Apply .bcsp-scroll to any element that sets its own overflow, or copy the six rules below
   onto a module class (FILTER_PANEL_CSS keeps its own literal copies for the subject list and
   the dictionary popover). Never hide a scrollbar with overflow: hidden. ---- */
.bcsp-scroll {
  scrollbar-width: none;
  scrollbar-gutter: auto;
  overscroll-behavior: contain;
}

.bcsp-scroll::-webkit-scrollbar {
  width: 0;
  height: 0;
}

.bcsp-scroll:focus-within {
  scrollbar-width: thin;
  scrollbar-color: var(--bcsp-line-strong) transparent;
}

@media (hover: hover) and (pointer: fine) {
  .bcsp-scroll:hover {
    scrollbar-width: thin;
    scrollbar-color: var(--bcsp-line-strong) transparent;
  }
}

.bcsp-scroll:focus-within::-webkit-scrollbar {
  width: 8px;
  height: 8px;
}

@media (hover: hover) and (pointer: fine) {
  .bcsp-scroll:hover::-webkit-scrollbar {
    width: 8px;
    height: 8px;
  }
}

.bcsp-scroll::-webkit-scrollbar-thumb {
  border: 2px solid transparent;
  border-radius: var(--bcsp-radius-pill);
  background: var(--bcsp-line-strong);
  background-clip: padding-box;
}

.bcsp-scroll::-webkit-scrollbar-track {
  background: transparent;
}

.bcsp-visually-hidden {
  position: absolute !important;
  width: 1px !important;
  height: 1px !important;
  padding: 0 !important;
  margin: -1px !important;
  overflow: hidden !important;
  clip: rect(0 0 0 0) !important;
  white-space: nowrap !important;
  border: 0 !important;
}

/* ---- Buttons (spec 4.1) ---- */
.bcsp-action {
  position: relative;
  display: inline-flex;
  min-height: var(--bcsp-control-h);
  align-items: center;
  justify-content: center;
  gap: var(--bcsp-space-1);
  padding: 0 0.75rem;
  border: 1px solid var(--bcsp-line-control);
  border-radius: var(--bcsp-radius-2);
  color: var(--bcsp-ink);
  background: var(--bcsp-surface-2);
  font-family: var(--bcsp-font-sans);
  font-size: var(--bcsp-text-body);
  font-weight: 400;
  line-height: 1.25rem;
  text-align: center;
  text-decoration: none;
  white-space: nowrap;
  cursor: pointer;
  transition:
    background-color var(--bcsp-dur-1) var(--bcsp-ease-out),
    border-color var(--bcsp-dur-1) var(--bcsp-ease-out),
    color var(--bcsp-dur-1) var(--bcsp-ease-out);
}

.bcsp-action:active:not(:disabled) {
  background: var(--bcsp-surface-3);
}


.bcsp-action--accent {
  color: var(--bcsp-accent-ink);
  border-color: var(--bcsp-accent-line);
  background: var(--bcsp-accent);
}

.bcsp-action--accent:active:not(:disabled) {
  border-color: var(--bcsp-accent-active);
  background: var(--bcsp-accent-active);
}

.bcsp-action--quiet {
  color: var(--bcsp-ink-2);
  border-color: transparent;
  background: transparent;
}

.bcsp-action--quiet:active:not(:disabled) {
  color: var(--bcsp-ink);
  background: var(--bcsp-surface-3);
}

.bcsp-action--danger-outline {
  color: var(--bcsp-danger);
  border-color: var(--bcsp-danger-line);
  background: transparent;
}

.bcsp-action--danger-outline:active:not(:disabled) {
  background: var(--bcsp-danger-tint);
}

.bcsp-action--danger {
  color: var(--bcsp-accent-ink);
  border-color: var(--bcsp-danger-fill);
  background: var(--bcsp-danger-fill);
}

.bcsp-action--danger:active:not(:disabled) {
  border-color: var(--bcsp-danger-fill-active);
  background: var(--bcsp-danger-fill-active);
}

.bcsp-action:disabled {
  color: var(--bcsp-ink-disabled);
  border-color: var(--bcsp-line);
  background: transparent;
  cursor: not-allowed;
  opacity: 1;
}

.bcsp-action--quiet:disabled { border-color: transparent; }

.bcsp-action[aria-busy='true']::before {
  content: '';
  width: 0.875rem;
  height: 0.875rem;
  flex: none;
  border: 2px solid currentColor;
  border-top-color: transparent;
  border-radius: var(--bcsp-radius-pill);
  animation: bcsp-action-busy 700ms linear infinite;
}

@keyframes bcsp-action-busy {
  to { transform: rotate(360deg); }
}

@media (hover: hover) and (pointer: fine) {
  .bcsp-action:hover:not(:disabled):not(:active) {
    border-color: var(--bcsp-line-control);
    background: var(--bcsp-control-hover);
  }

  .bcsp-action--accent:hover:not(:disabled):not(:active) {
    color: var(--bcsp-accent-ink);
    border-color: var(--bcsp-accent-hover);
    background: var(--bcsp-accent-hover);
  }

  .bcsp-action--quiet:hover:not(:disabled):not(:active) {
    color: var(--bcsp-ink);
    border-color: transparent;
    background: var(--bcsp-hover);
  }

  .bcsp-action--danger-outline:hover:not(:disabled):not(:active) {
    color: var(--bcsp-danger);
    border-color: var(--bcsp-danger-line);
    background: var(--bcsp-danger-tint);
  }

  .bcsp-action--danger:hover:not(:disabled):not(:active) {
    color: var(--bcsp-accent-ink);
    border-color: var(--bcsp-danger-fill-hover);
    background: var(--bcsp-danger-fill-hover);
  }
}

[data-bcsp-locale='zh-CN'] .bcsp-action {
  min-width: 3.5rem;
  line-height: 1.3;
}

/* ---- State panels: empty / loading / error (spec 4.13) ---- */
.bcsp-state-panel {
  display: grid;
  max-width: 28rem;
  justify-items: center;
  align-content: center;
  gap: 0.5rem;
  margin: 0 auto;
  padding: 2rem 0.75rem;
  text-align: center;
}

.bcsp-state-panel__marker {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  color: var(--bcsp-ink-muted);
  font-family: var(--bcsp-font-sans);
  font-size: 1.5rem;
  font-weight: 600;
  line-height: 1;
}

.bcsp-state-panel__body {
  display: grid;
  min-width: 0;
  justify-items: center;
  gap: var(--bcsp-space-1);
}

.bcsp-state-panel__title {
  margin: 0;
  font-size: var(--bcsp-text-title);
  font-weight: 600;
  line-height: var(--bcsp-lh-title);
  text-wrap: balance;
}

.bcsp-state-panel__detail {
  max-width: 58ch;
  margin: 0;
  color: var(--bcsp-ink-muted);
  font-size: var(--bcsp-text-meta);
  line-height: var(--bcsp-lh-meta);
}

.bcsp-state-panel__action {
  display: flex;
  flex-wrap: wrap;
  justify-content: center;
  gap: var(--bcsp-space-3);
  margin-top: var(--bcsp-space-1);
}

.bcsp-state-panel--error {
  max-width: 32rem;
  border: 1px solid var(--bcsp-danger-line);
  border-radius: var(--bcsp-radius-3);
  background: var(--bcsp-danger-tint);
  --bcsp-ink-muted: var(--bcsp-ink-2);
}

.bcsp-state-panel--loading .bcsp-state-panel__marker {
  width: 1rem;
  height: 1rem;
  border: 2px solid var(--bcsp-info);
  border-top-color: transparent;
  border-radius: var(--bcsp-radius-pill);
  animation: bcsp-action-busy 900ms linear infinite;
}

/* ---- Status signal tile (spec 4.13 stat tiles, 4.7 tone map) ---- */
.bcsp-status-signal {
  display: grid;
  min-width: 0;
  grid-template-columns: auto minmax(0, 1fr);
  gap: 0.625rem;
  align-items: start;
  padding: var(--bcsp-space-2) var(--bcsp-space-3);
  border-radius: var(--bcsp-radius-2);
  background: var(--bcsp-surface-2);
}

.bcsp-status-signal__mark,
.bcsp-service-status__signal {
  display: inline-flex;
  align-items: center;
  flex: none;
  border: 0;
  background: transparent;
}

.bcsp-status-signal__mark::before,
.bcsp-service-status__signal::before {
  content: '';
  width: 0.5rem;
  height: 0.5rem;
  border: 1px solid var(--bcsp-mark, var(--bcsp-line-strong));
  border-radius: var(--bcsp-radius-1);
  background: var(--bcsp-mark, transparent);
}

.bcsp-status-signal[data-state='ready'] { --bcsp-mark: var(--bcsp-ok-mark); color: var(--bcsp-ok); }
.bcsp-status-signal[data-state='unknown'],
.bcsp-status-signal[data-state='refreshing'],
.bcsp-status-signal[data-state='stale'] { --bcsp-mark: var(--bcsp-warn); color: var(--bcsp-warn); }
.bcsp-status-signal[data-state='offline'] { --bcsp-mark: var(--bcsp-danger-mark); color: var(--bcsp-danger); }

.bcsp-status-signal__label,
.bcsp-status-signal__detail {
  display: block;
}

.bcsp-status-signal__label {
  font-family: var(--bcsp-font-sans);
  font-size: var(--bcsp-text-body);
  font-weight: 600;
  line-height: 1.25rem;
}

.bcsp-status-signal__detail {
  margin-top: 0.125rem;
  color: var(--bcsp-ink-muted);
  font-size: var(--bcsp-text-meta);
  line-height: var(--bcsp-lh-meta);
}

/* ---- Stat tile (spec 4.13) ---- */
.bcsp-metric {
  display: grid;
  min-width: 0;
  align-content: start;
  gap: var(--bcsp-space-0);
  margin: 0;
  padding: var(--bcsp-space-2) var(--bcsp-space-3);
  border-radius: var(--bcsp-radius-2);
  background: var(--bcsp-surface-2);
}

.bcsp-metric__label,
.bcsp-metric__detail {
  color: var(--bcsp-ink-muted);
  font-family: var(--bcsp-font-sans);
  font-size: var(--bcsp-text-meta);
  font-weight: 400;
  line-height: var(--bcsp-lh-meta);
}

.bcsp-metric__value {
  margin: 0;
  overflow-wrap: anywhere;
  color: var(--bcsp-ink);
  font-family: var(--bcsp-font-mono);
  font-variant-ligatures: none;
  font-feature-settings: "tnum" 1;
  font-size: var(--bcsp-text-stat);
  font-variant-numeric: tabular-nums;
  font-weight: 600;
  line-height: var(--bcsp-lh-stat);
}

.bcsp-metric__unit {
  margin-left: 0.25em;
  color: var(--bcsp-ink-muted);
  font-size: var(--bcsp-text-body);
  font-weight: 400;
}

/* ---- Field frame (spec 3 labels, 4.2 invalid state) ---- */
.bcsp-field {
  display: grid;
  gap: var(--bcsp-space-1);
}

.bcsp-field__label {
  color: var(--bcsp-ink-2);
  font-family: var(--bcsp-font-sans);
  font-size: var(--bcsp-text-meta);
  font-weight: 600;
  line-height: 1.25rem;
}

.bcsp-field__helper,
.bcsp-field__error {
  margin: 0;
  font-size: var(--bcsp-text-meta);
  font-weight: 400;
  line-height: var(--bcsp-lh-meta);
}

.bcsp-field__helper {
  color: var(--bcsp-ink-muted);
}

.bcsp-field__error {
  display: flex;
  align-items: flex-start;
  gap: 0.375rem;
  color: var(--bcsp-danger);
}

.bcsp-field__error::before {
  content: '!';
  display: inline-flex;
  width: 1rem;
  height: 1rem;
  flex: none;
  align-items: center;
  justify-content: center;
  margin-top: 0.0625rem;
  border: 1px solid var(--bcsp-danger-line);
  border-radius: var(--bcsp-radius-1);
  background: var(--bcsp-danger-fill);
  font-size: var(--bcsp-text-micro);
  font-weight: 600;
  line-height: 1;
  color: var(--bcsp-accent-ink);
}

@media (prefers-reduced-motion: reduce) {
  html { scroll-behavior: auto; }
  *, *::before, *::after {
    animation: none !important;
    scroll-behavior: auto !important;
    transition: none !important;
  }

  button:active:not(:disabled):not(:focus-visible),
  a:active:not(:focus-visible),
  summary:active:not(:focus-visible) {
    transform: none !important;
  }

  .bcsp-action[aria-busy='true']::before {
    content: '…';
    width: auto;
    height: auto;
    border: 0;
    animation: none;
  }
}

@media (forced-colors: active) {
  .bcsp-action, .filter-panel__chip, .filter-panel__check, .query-scope__option, .watch-workspace__badge, .search-results__badge { border: 1px solid ButtonText; }
}
`;

export function DesignSystemStyles() {
  return <style data-bcsp-design-system="" href="bcsp-design-system" precedence="bcsp">{BCSP_DESIGN_SYSTEM_CSS}</style>;
}
