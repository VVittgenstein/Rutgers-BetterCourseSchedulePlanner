export const WATCH_WORKSPACE_CSS = String.raw`
@keyframes bcsp-pulse {
  0%, 100% { opacity: 1; }
  50% { opacity: 0.35; }
}

@keyframes bcsp-telemetry-turn {
  to { transform: rotate(1turn); }
}

/* ---- Desk frame ---- */
.watch-workspace { display: grid; gap: var(--bcsp-space-4); }
.watch-workspace__command-grid { display: grid; grid-template-columns: minmax(0, 1fr); align-items: start; gap: var(--bcsp-space-4); }
.watch-workspace__panel,
.watch-workspace > section { min-width: 0; padding: 1rem; border: 1px solid var(--bcsp-line); border-radius: var(--bcsp-radius-3); background: var(--bcsp-paper-raised); }
.watch-workspace__panel, .watch-workspace > section { display: grid; align-content: start; gap: var(--bcsp-space-3); }

/* ---- Type ---- */
.watch-workspace__kicker { margin: 0 0 0.125rem; color: var(--bcsp-ink-muted); font-family: var(--bcsp-font-sans); font-size: var(--bcsp-text-meta); font-weight: 400; line-height: var(--bcsp-lh-meta); }
.watch-workspace__title { margin: 0; font-size: var(--bcsp-text-title); font-weight: 600; line-height: var(--bcsp-lh-title); }
.watch-workspace__lede { max-width: 60ch; margin: var(--bcsp-space-1) 0 0; color: var(--bcsp-ink-muted); font-size: var(--bcsp-text-body); line-height: var(--bcsp-lh-body); }
.watch-workspace__section-head { display: flex; flex-wrap: wrap; align-items: center; justify-content: space-between; gap: var(--bcsp-space-2); min-height: var(--bcsp-control-h); margin: 0; padding: 0; border: 0; }
.watch-workspace__section-title { margin: 0; font-size: var(--bcsp-text-title); font-weight: 600; line-height: var(--bcsp-lh-title); }
.watch-workspace__count { display: inline-flex; width: fit-content; justify-content: center; align-items: center; height: 1.125rem; padding: 0 0.375rem; border-radius: var(--bcsp-radius-1); color: var(--bcsp-ink-2); background: transparent; font-family: var(--bcsp-font-mono); font-variant-ligatures: none; font-feature-settings: "tnum" 1; font-size: var(--bcsp-text-micro); font-variant-numeric: tabular-nums; font-weight: 600; border: 1px solid var(--bcsp-line); }
.watch-workspace__meta { margin: 0.25rem 0 0; color: var(--bcsp-ink-muted); font-family: var(--bcsp-font-sans); font-size: var(--bcsp-text-meta); line-height: var(--bcsp-lh-meta); overflow-wrap: anywhere; }
.watch-workspace__meta[data-state='ATTENTION'] { color: var(--bcsp-warn); }
.watch-workspace__inline-status { margin: 0; color: var(--bcsp-ink-muted); font-family: var(--bcsp-font-sans); font-size: var(--bcsp-text-meta); line-height: var(--bcsp-lh-meta); }
.watch-workspace__inline-status[role='alert'] { color: var(--bcsp-danger); }

/* Selected sections summary */
.watch-workspace__status-strip {
  display: flex;
  flex: 1 1 100%;
  flex-wrap: wrap;
  align-items: center;
  gap: 0.25rem 0.75rem;
}
.watch-workspace__status-strip .bcsp-status-signal,
.watch-workspace__status-strip .bcsp-metric {
  display: inline-flex;
  align-items: baseline;
  gap: 0.375rem;
  padding: 0;
  background: transparent;
}
.watch-workspace__status-strip .bcsp-status-signal { align-items: center; }
.watch-workspace__status-strip .bcsp-status-signal__label,
.watch-workspace__status-strip .bcsp-metric__value { font-size: var(--bcsp-text-meta); line-height: var(--bcsp-lh-meta); }

/* ---- Disclosures (spec 4.11) ---- */
.watch-workspace__diagnostics { margin-top: var(--bcsp-space-2); color: var(--bcsp-ink-2); font-family: var(--bcsp-font-sans); font-size: var(--bcsp-text-body); }
.watch-workspace__diagnostics summary { position: relative; display: flex; align-items: center; min-height: var(--bcsp-control-h); padding: 0 2rem 0 0.5rem; border-radius: var(--bcsp-radius-2); color: var(--bcsp-ink-2); font-weight: 400; list-style: none; cursor: pointer; }
.watch-workspace__diagnostics summary::-webkit-details-marker { display: none; }
.watch-workspace__diagnostics summary::after { content: ''; position: absolute; top: calc(50% - 0.25rem); right: 0.875rem; width: 0.375rem; height: 0.375rem; border-right: 1.5px solid currentColor; border-bottom: 1.5px solid currentColor; transform: rotate(-45deg); transition: transform var(--bcsp-dur-2) var(--bcsp-ease-out); }
.watch-workspace__diagnostics[open] > summary::after { transform: rotate(45deg); }
.watch-workspace__diagnostic-facts { display: flex; flex-wrap: wrap; gap: var(--bcsp-space-2) var(--bcsp-space-4); margin: var(--bcsp-space-1) 0 0; padding: var(--bcsp-space-2); border-radius: var(--bcsp-radius-3); background: var(--bcsp-surface-2); }
.watch-workspace__diagnostic-facts > .watch-telemetry__fact { flex: 1 1 9rem; }

/* ---- Notification form (spec 4.2, 4.3) ---- */
.watch-workspace__form { display: grid; gap: var(--bcsp-space-3); }
.watch-workspace__mode { display: flex; flex-wrap: wrap; gap: var(--bcsp-space-1); min-width: 0; margin: 0; padding: 0; border: 0; }
.watch-workspace__mode legend { padding: 0; margin-bottom: var(--bcsp-space-2); font-size: var(--bcsp-text-title); font-weight: 600; line-height: var(--bcsp-lh-title); }
.watch-workspace__mode label { display: grid; flex: 1 1 14rem; min-width: 0; grid-template-columns: auto minmax(0, 1fr); align-items: start; gap: 0.625rem; min-height: var(--bcsp-control-h); padding: var(--bcsp-space-2) 0.875rem; border: 1px solid var(--bcsp-line-control); border-radius: var(--bcsp-radius-3); color: var(--bcsp-ink-2); background: var(--bcsp-paper-raised); font-size: var(--bcsp-text-body); line-height: var(--bcsp-lh-body); cursor: pointer; transition: background-color var(--bcsp-dur-1) var(--bcsp-ease-out), border-color var(--bcsp-dur-1) var(--bcsp-ease-out); }
.watch-workspace__mode label input { margin-top: 0.1875rem; }
.watch-workspace__mode label:has(input:checked) { border-color: var(--bcsp-accent-line); background: var(--bcsp-accent-tint); color: var(--bcsp-ink); }
.watch-workspace__mode label input:checked + * { font-weight: 600; }
.watch-workspace__mode label:has(input:focus-visible) { outline: 2px solid var(--bcsp-focus); outline-offset: 1px; }
.watch-workspace__field { display: grid; gap: var(--bcsp-space-1); }
.watch-workspace__field label, .watch-workspace__field-title { color: var(--bcsp-ink-2); font-family: var(--bcsp-font-sans); font-size: var(--bcsp-text-meta); font-weight: 600; line-height: 1.25rem; }
.watch-workspace__input, .watch-workspace__select { width: 100%; height: var(--bcsp-control-h); min-height: var(--bcsp-control-h); padding: 0 0.5rem; border: 1px solid var(--bcsp-line-strong); border-radius: var(--bcsp-radius-2); color: var(--bcsp-ink); background: var(--bcsp-field); font-family: var(--bcsp-font-sans); font-size: var(--bcsp-text-input); transition: border-color var(--bcsp-dur-1) var(--bcsp-ease-out); }
.watch-workspace__input[aria-invalid='true'] { border-color: var(--bcsp-danger); }
.watch-workspace__input:focus-visible, .watch-workspace__select:focus-visible { border-color: var(--bcsp-focus); outline: 2px solid var(--bcsp-focus); outline-offset: 1px; }
.watch-workspace__input:disabled, .watch-workspace__select:disabled { color: var(--bcsp-ink-disabled); background: transparent; opacity: 1; border-color: var(--bcsp-line); cursor: not-allowed; }
.watch-workspace__select { appearance: none; padding-right: 2.25rem; }
.watch-workspace__select-control { position: relative; display: block; }
.watch-workspace__select-control::after { content: ''; position: absolute; top: calc(50% - 0.3125rem); right: 0.875rem; width: 0.375rem; height: 0.375rem; border-right: 1.5px solid currentColor; border-bottom: 1.5px solid currentColor; transform: rotate(45deg); pointer-events: none; color: var(--bcsp-ink-muted); }
.watch-workspace__field input[type='range'] { width: 100%; }
.watch-workspace__confirm { display: grid; grid-template-columns: auto minmax(0, 1fr); gap: var(--bcsp-space-2); align-items: center; min-height: var(--bcsp-control-h); margin: 0; padding: 0.625rem var(--bcsp-space-2); border-radius: var(--bcsp-radius-2); color: var(--bcsp-ink); background: var(--bcsp-surface-2); font-size: var(--bcsp-text-body); line-height: var(--bcsp-lh-body); cursor: pointer; }
.watch-workspace__confirm input { margin: 0; }
.watch-workspace__confirm:has(input:focus-visible) { outline: 2px solid var(--bcsp-focus); outline-offset: 1px; }
.watch-workspace__confirm--warn { padding: var(--bcsp-space-2) var(--bcsp-space-3); border: 1px solid var(--bcsp-warn-line); border-radius: var(--bcsp-radius-2); background: var(--bcsp-warn-tint); --bcsp-focus: var(--bcsp-accent-text); --bcsp-ink-muted: var(--bcsp-ink-2); }

/* ---- Inline banner (spec 4.9). A policy that is not confirmed yet is a warning,
   not a failure: loose red text is reserved for something that actually broke. ---- */
.watch-workspace__notice { display: grid; grid-template-columns: auto minmax(0, 1fr); gap: var(--bcsp-space-2); align-items: center; min-height: var(--bcsp-control-h); margin: 0; padding: 0.5rem 0.75rem; border: 1px solid var(--bcsp-warn-line); border-radius: var(--bcsp-radius-2); color: var(--bcsp-ink); background: var(--bcsp-warn-tint); font-family: var(--bcsp-font-sans); font-size: var(--bcsp-text-meta); line-height: 1.6; --bcsp-ink-muted: var(--bcsp-ink-2); }
.watch-workspace__notice:not(.watch-workspace__notice--info, .watch-workspace__notice--danger) { --bcsp-focus: var(--bcsp-accent-text); }
.watch-workspace__notice::before { content: ''; width: 0.5rem; height: 0.5rem; border-radius: var(--bcsp-radius-1); background: var(--bcsp-warn); }
.watch-workspace__notice--danger { border-color: var(--bcsp-danger-line); background: var(--bcsp-danger-tint); color: var(--bcsp-danger); }
.watch-workspace__notice--danger::before { background: var(--bcsp-danger-mark); }
.watch-workspace__notice--info { border-color: var(--bcsp-info-line); background: var(--bcsp-info-tint); }
.watch-workspace__notice--info::before { background: var(--bcsp-info); }
.watch-workspace__actions { display: flex; flex-wrap: wrap; gap: var(--bcsp-space-2); align-items: center; }
.watch-workspace__list ~ .watch-workspace__actions { min-height: var(--bcsp-control-h); justify-content: flex-start; }

/* ---- Selected sections (spec 4.10) ---- */
.watch-workspace__list { display: grid; gap: 0; margin: 0; padding: 0; list-style: none; }
.watch-workspace__item { display: grid; grid-template-columns: minmax(0, 1fr) auto; gap: 0.5rem; align-items: center; min-height: calc(var(--bcsp-control-h) + 0.75rem); padding: 0.375rem 0; border-bottom: 1px solid var(--bcsp-line-soft); }
.watch-workspace__item:last-child { border-bottom: 0; }
.watch-workspace__item:focus-within { outline: 2px solid var(--bcsp-focus); outline-offset: -2px; border-radius: var(--bcsp-radius-2); }
.watch-workspace__identity { display: flex; flex-wrap: wrap; gap: var(--bcsp-space-1); align-items: center; }
.watch-workspace__index { font-family: var(--bcsp-font-mono); font-variant-ligatures: none; font-feature-settings: "tnum" 1; font-size: var(--bcsp-text-subtitle); font-variant-numeric: tabular-nums slashed-zero; font-weight: 600; line-height: var(--bcsp-lh-subtitle); }

/* Status labels keep their text and a separate, non-text indicator. */
.watch-workspace__badge, .watch-readiness__badge {
  display: inline-flex;
  align-items: center;
  gap: 0.375rem;
  border: 0;
  color: var(--bcsp-ink-2);
  background: transparent;
  font-size: var(--bcsp-text-micro);
  font-weight: 600;
  line-height: var(--bcsp-lh-micro);
}
.watch-workspace__badge::before, .watch-readiness__badge::before {
  content: '';
  flex: none;
  width: 0.5rem;
  height: 0.5rem;
  border: 1px solid var(--bcsp-mark, var(--bcsp-line-strong));
  border-radius: var(--bcsp-radius-1);
  background: var(--bcsp-mark, transparent);
}
.watch-workspace__badge:is([data-state='NOT_WATCHING'], [data-state='SELECTED']) { color: var(--bcsp-ink-2); }
.watch-workspace__badge:is([data-state='NOT_WATCHING'], [data-state='SELECTED'])::before {
  border-color: var(--bcsp-line-strong);
  background: transparent;
}
.watch-workspace__badge[data-state='OPEN'], .watch-workspace__badge[data-state='READY'],
.watch-workspace__badge[data-state='WATCHING'], .watch-workspace__badge[data-state='FRESH'],
.watch-readiness__badge[data-level='READY'] { --bcsp-mark: var(--bcsp-ok-mark); color: var(--bcsp-ok); }
.watch-workspace__badge[data-state='STALE'], .watch-workspace__badge[data-state='UNKNOWN'],
.watch-workspace__badge[data-state='PREPARING'], .watch-workspace__badge[data-state='STOPPING'],
.watch-workspace__badge[data-state='ATTENTION'], .watch-readiness__badge[data-level='DEGRADED'] {
  --bcsp-mark: var(--bcsp-warn);
  color: var(--bcsp-warn);
}
.watch-workspace__badge[data-state='ERROR'], .watch-workspace__badge[data-state='BLOCKED'],
.watch-workspace__badge[data-state='OUT_OF_RANGE'], .watch-workspace__badge[data-state='ERROR_NO_DATA'] {
  --bcsp-mark: var(--bcsp-danger-mark);
  color: var(--bcsp-danger);
}
.watch-workspace__badge[data-state='CLOSED'] { --bcsp-mark: var(--bcsp-danger-mark); color: var(--bcsp-ink-2); }
@media (prefers-reduced-motion: no-preference) {
  .watch-workspace__item .watch-workspace__badge[data-state='READY']::before,
  .watch-workspace__badge[data-state='WATCHING']::before { animation: bcsp-pulse 2s ease-in-out infinite; }
}

/* ---- Empty rows and alert center ---- */
.watch-workspace__empty { display: flex; align-items: center; min-height: 0; margin: 0; padding: 0; border: 0; border-radius: var(--bcsp-radius-2); color: var(--bcsp-ink-muted); font-size: var(--bcsp-text-meta); line-height: var(--bcsp-lh-meta); }
.watch-workspace__empty[role='alert'] { gap: var(--bcsp-space-2); border: 1px solid var(--bcsp-danger-line); border-radius: var(--bcsp-radius-2); color: var(--bcsp-danger); background: var(--bcsp-danger-tint); padding: 0.5rem 0.75rem; line-height: 1.6; --bcsp-ink-muted: var(--bcsp-ink-2); }
.watch-workspace__empty[role='alert']::before { content: ''; flex: none; width: 0.5rem; height: 0.5rem; border-radius: var(--bcsp-radius-1); background: var(--bcsp-danger-mark); }
.watch-workspace > section[data-empty] {
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: 0.25rem 0.75rem;
  min-height: 2rem;
  padding: 0.25rem 0.75rem;
}
.watch-workspace__alerts { display: grid; gap: var(--bcsp-space-2); }
.watch-workspace__alert { position: relative; display: grid; grid-template-columns: minmax(0, 1fr) auto; gap: var(--bcsp-space-3); align-items: center; padding: var(--bcsp-space-3) var(--bcsp-space-3) var(--bcsp-space-3) 2.25rem; border: 1px solid var(--bcsp-ok-line); border-radius: var(--bcsp-radius-3); background: var(--bcsp-ok-tint); --bcsp-focus: var(--bcsp-accent-text); --bcsp-ink-muted: var(--bcsp-ink-2); }
.watch-workspace__alert::before { content: ''; position: absolute; top: 1.4375rem; left: var(--bcsp-space-3); width: 0.5rem; height: 0.5rem; border-radius: var(--bcsp-radius-1); background: var(--bcsp-ok-mark); }
.watch-workspace__alert h4 { margin: 0; font-size: var(--bcsp-text-subtitle); font-weight: 600; line-height: var(--bcsp-lh-subtitle); }
.watch-workspace__alert p { margin: 0.25rem 0 0; color: var(--bcsp-ink); font-size: var(--bcsp-text-body); line-height: var(--bcsp-lh-body); }
.watch-workspace__alert p.watch-workspace__meta { color: var(--bcsp-ink-muted); font-size: var(--bcsp-text-meta); line-height: var(--bcsp-lh-meta); }
.watch-workspace__alert[data-alert-visibility='DISMISSED'] { border-color: var(--bcsp-line); background: var(--bcsp-surface-2); }
.watch-workspace__alert[data-alert-visibility='DISMISSED']::before { background: var(--bcsp-ink-muted); }

/* ---- Telemetry (spec 5.5, 4.10) ---- */
.watch-telemetry__body { display: grid; gap: var(--bcsp-space-3); padding-top: 0.5rem; }
.watch-telemetry > details { margin: 0; }
.watch-telemetry { gap: var(--bcsp-space-3); }
.watch-telemetry__resources { display: grid; gap: 0; }
.watch-telemetry__resource { display: grid; grid-template-columns: minmax(0, 1fr) auto; gap: var(--bcsp-space-2); align-items: center; min-width: 0; min-height: var(--bcsp-control-h); padding: 0.625rem 0; border-bottom: 1px solid var(--bcsp-line-soft); }
.watch-telemetry__resource:last-child { border-bottom: 0; }
/* Tone map (spec 4.7): ok = current, warn = stale / last-known-good / never observed,
   danger = a real error, busy = a read in flight. A card is tinted only when the tone
   is warn or danger; "reading the current state" is neither, so it keeps the quiet row
   and says so with a spinner instead of a red surface. */
.watch-telemetry__resource[data-tone='warn'] { padding: 0.625rem var(--bcsp-space-2); border: 1px solid var(--bcsp-warn-line); border-radius: var(--bcsp-radius-3); background: var(--bcsp-warn-tint); --bcsp-focus: var(--bcsp-accent-text); --bcsp-ink-muted: var(--bcsp-ink-2); }
.watch-telemetry__resource[data-tone='danger'] { padding: 0.625rem var(--bcsp-space-2); border: 1px solid var(--bcsp-danger-line); border-radius: var(--bcsp-radius-3); background: var(--bcsp-danger-tint); --bcsp-ink-muted: var(--bcsp-ink-2); }
.watch-telemetry__resource + .watch-telemetry__resource[data-tone='warn'], .watch-telemetry__resource + .watch-telemetry__resource[data-tone='danger'] { margin-top: var(--bcsp-space-1); }
.watch-telemetry__resource h4 { margin: 0; font-family: var(--bcsp-font-sans); font-size: var(--bcsp-text-body); font-weight: 600; line-height: 1.25rem; }
.watch-telemetry__resource p { display: flex; align-items: center; gap: 0.4375rem; margin: 0.125rem 0 0; }
.watch-telemetry__resource p::before { content: ''; flex: none; width: 0.5rem; height: 0.5rem; border-radius: var(--bcsp-radius-1); background: var(--bcsp-ink-muted); }
.watch-telemetry__resource[data-tone='ok'] p::before { background: var(--bcsp-ok-mark); }
.watch-telemetry__resource[data-tone='warn'] p::before { background: var(--bcsp-warn); }
.watch-telemetry__resource[data-tone='danger'] p::before { background: var(--bcsp-danger-mark); }
.watch-telemetry__resource[data-tone='busy'] p { color: var(--bcsp-ink-muted); }
.watch-telemetry__resource[data-tone='busy'] p::before { width: 0.75rem; height: 0.75rem; border: 2px solid var(--bcsp-info); border-top-color: transparent; background: transparent; animation: bcsp-telemetry-turn 700ms linear infinite; border-radius: var(--bcsp-radius-pill); }
.watch-telemetry__resource-actions { display: flex; flex-wrap: wrap; gap: var(--bcsp-space-1); align-items: center; }
.watch-telemetry__resource-actions .watch-workspace__diagnostics { margin-top: 0; }
.watch-telemetry__resource-actions .bcsp-action { padding: 0 var(--bcsp-space-2); font-size: var(--bcsp-text-data); }
.watch-telemetry__grid { display: flex; flex-wrap: wrap; gap: var(--bcsp-space-3); }
.watch-telemetry__batch { flex: 1 1 22rem; min-width: 0; padding: var(--bcsp-space-3); border-radius: var(--bcsp-radius-3); background: var(--bcsp-surface-2); }
.watch-telemetry__batch[data-freshness='STALE'], .watch-telemetry__batch[data-freshness='UNKNOWN'] { background: var(--bcsp-warn-tint); --bcsp-focus: var(--bcsp-accent-text); --bcsp-ink-muted: var(--bcsp-ink-2); }
.watch-telemetry__batch-head { display: flex; justify-content: space-between; gap: var(--bcsp-space-2); align-items: center; min-height: 2.5rem; margin-bottom: var(--bcsp-space-2); }
.watch-telemetry__batch-head h4 { margin: 0; font-family: var(--bcsp-font-mono); font-variant-ligatures: none; font-size: var(--bcsp-text-data); font-weight: 600; line-height: var(--bcsp-lh-data); overflow-wrap: anywhere; }
.watch-telemetry__facts { display: flex; flex-wrap: wrap; gap: var(--bcsp-space-2) var(--bcsp-space-4); margin: 0; }
.watch-telemetry__fact { flex: 1 1 10rem; min-width: 0; }
.watch-telemetry__fact dt { color: var(--bcsp-ink-muted); font-family: var(--bcsp-font-sans); font-size: var(--bcsp-text-meta); line-height: var(--bcsp-lh-meta); }
.watch-telemetry__fact dd { margin: 0.125rem 0 0; overflow-wrap: anywhere; color: var(--bcsp-ink); font-family: var(--bcsp-font-sans); font-feature-settings: "tnum" 1; font-size: var(--bcsp-text-body); font-variant-numeric: tabular-nums; font-weight: 400; line-height: var(--bcsp-lh-body); }
.watch-telemetry__sections { display: flex; flex-wrap: wrap; gap: var(--bcsp-space-2); }
.watch-telemetry__section { flex: 1 1 14rem; min-width: 0; padding: var(--bcsp-space-3); border-radius: var(--bcsp-radius-3); background: var(--bcsp-surface-2); }
.watch-telemetry__section[data-freshness='STALE'], .watch-telemetry__section[data-freshness='UNKNOWN'] { background: var(--bcsp-warn-tint); --bcsp-focus: var(--bcsp-accent-text); --bcsp-ink-muted: var(--bcsp-ink-2); }
.watch-telemetry__section p { margin: 0.25rem 0 0; }

/* ---- Readiness bar: sticky under the app bar (spec 4.9, 5.3) ---- */
.watch-readiness { position: sticky; top: var(--bcsp-navigation-height, 3rem); z-index: var(--bcsp-z-readiness); display: flex; flex-wrap: wrap; gap: var(--bcsp-space-2); align-items: center; justify-content: space-between; min-height: max(var(--bcsp-control-h), 2rem); margin: var(--bcsp-space-1) 0 var(--bcsp-space-3); padding: 0.25rem 0.75rem; border: 1px solid var(--bcsp-ok-line); border-radius: var(--bcsp-radius-2); color: var(--bcsp-ink); background: var(--bcsp-ok-tint); --bcsp-ink-muted: var(--bcsp-ink-2); }
.watch-readiness:not([data-broken-ring='CONNECTION']) { --bcsp-focus: var(--bcsp-accent-text); }
.watch-readiness[data-bcsp-watch-readiness='DEGRADED'] { border-color: var(--bcsp-warn-line); background: var(--bcsp-warn-tint); }
.watch-readiness[data-bcsp-watch-readiness='DEGRADED'][data-broken-ring='CONNECTION'] { border-color: var(--bcsp-danger-line); background: var(--bcsp-danger-tint); }
.watch-readiness[data-broken-ring='CONNECTION'] .watch-readiness__badge { color: var(--bcsp-danger); background: transparent; --bcsp-mark: var(--bcsp-danger-mark); }
.watch-readiness__summary { display: flex; flex-wrap: wrap; gap: var(--bcsp-space-2); align-items: center; min-width: 0; margin: 0; }
.watch-readiness__reason { color: var(--bcsp-ink); font-size: var(--bcsp-text-data); line-height: var(--bcsp-lh-data); overflow-wrap: anywhere; }
.watch-readiness__action { display: inline-flex; align-items: center; justify-content: center; gap: var(--bcsp-space-1); min-height: var(--bcsp-control-h-sm); padding: 0 0.5rem; border: 1px solid var(--bcsp-line-control); border-radius: var(--bcsp-radius-2); color: var(--bcsp-ink); background: var(--bcsp-surface-2); font-family: var(--bcsp-font-sans); font-size: var(--bcsp-text-body); font-weight: 400; line-height: 1.25rem; white-space: nowrap; cursor: pointer; transition: background-color var(--bcsp-dur-1) var(--bcsp-ease-out), border-color var(--bcsp-dur-1) var(--bcsp-ease-out); }
.watch-readiness__action:active:not(:focus-visible) { background: var(--bcsp-surface-3); }

/* ---- Toasts (spec 4.9) ---- */
.watch-toast-region { position: fixed; z-index: var(--bcsp-z-toast); right: 0.75rem; bottom: calc(0.75rem + env(safe-area-inset-bottom)); display: grid; width: min(21.25rem, calc(100vw - 1.5rem)); gap: 0.5rem; pointer-events: none; }
.watch-toast { display: grid; grid-template-columns: minmax(0, 1fr) auto; gap: var(--bcsp-space-2); align-items: start; padding: 0.5rem 0.5rem 0.5rem 0.75rem; border: 1px solid var(--bcsp-line-control); border-radius: var(--bcsp-radius-3); color: var(--bcsp-ink); background: var(--bcsp-paper-raised); box-shadow: var(--bcsp-elev-2); opacity: 1; transition: opacity var(--bcsp-dur-2) var(--bcsp-ease-out); pointer-events: auto; }
@starting-style { .watch-toast { opacity: 0; } }
.watch-toast[data-state='EXITING'], .watch-toast[data-state='exiting'], .watch-toast[data-exiting='true'] { opacity: 0; transition-duration: var(--bcsp-dur-1); }
.watch-toast[data-code='WATCH_ALERT_OPEN'] { border-left: 3px solid var(--bcsp-ok-mark); }
.watch-toast[data-code='SELECTION_SAVE_FAILED'],
.watch-toast[data-code='START_REJECTED'],
.watch-toast[data-code='COMMAND_FAILED'],
.watch-toast[data-code='CONNECTION_LOST'],
.watch-toast[data-code='AUDIO_BLOCKED'],
.watch-toast[data-code='AUDIO_FAILED'] { border-left: 3px solid var(--bcsp-danger-mark); }
.watch-toast[data-code='SELECTION_LIMIT'],
.watch-toast[data-code='SELECTION_BLOCKED'],
.watch-toast[data-code='TERM_OUT_OF_RANGE'],
.watch-toast[data-code='AUDIO_CAP_REACHED'] { border-left: 3px solid var(--bcsp-warn); }
.watch-toast[data-code='WATCH_STOPPED'],
.watch-toast[data-code='AUDIO_CUE_QUEUED'] { border-left: 1px solid var(--bcsp-line-control); }
.watch-toast > div { padding-top: 0; }
.watch-toast__title { margin: 0; font-size: var(--bcsp-text-body); font-weight: 600; line-height: 1.25rem; }
.watch-toast__links { display: flex; flex-wrap: wrap; gap: var(--bcsp-space-2); }
.watch-toast__links a, a.watch-workspace__index { display: inline-flex; align-items: center; min-height: var(--bcsp-control-h-sm); min-width: var(--bcsp-control-h-sm); color: var(--bcsp-accent-text); }
.watch-toast__detail { margin: 0.25rem 0 0; color: var(--bcsp-ink-muted); font-family: var(--bcsp-font-sans); font-size: var(--bcsp-text-meta); line-height: var(--bcsp-lh-meta); overflow-wrap: anywhere; }
.watch-toast__dismiss { display: inline-flex; align-items: center; justify-content: center; width: var(--bcsp-control-h-sm); height: var(--bcsp-control-h-sm); padding: 0; border: 0; border-radius: var(--bcsp-radius-2); color: var(--bcsp-ink-2); background: transparent; font-size: 1.25rem; line-height: 1; cursor: pointer; transition: background-color var(--bcsp-dur-1) var(--bcsp-ease-out), color var(--bcsp-dur-1) var(--bcsp-ease-out); }

/* ---- Section selection toggle in result rows (spec 4.1) ---- */
.watch-selection-action { position: relative; display: inline-flex; align-items: center; justify-content: center; gap: var(--bcsp-space-1); min-height: var(--bcsp-control-h); padding: 0 var(--bcsp-space-2); border: 1px solid var(--bcsp-line-control); border-radius: var(--bcsp-radius-2); color: var(--bcsp-ink); background: var(--bcsp-surface-2); font-family: var(--bcsp-font-sans); font-size: var(--bcsp-text-data); font-weight: 400; line-height: 1.25rem; white-space: nowrap; cursor: pointer; transition: background-color var(--bcsp-dur-1) var(--bcsp-ease-out), border-color var(--bcsp-dur-1) var(--bcsp-ease-out), color var(--bcsp-dur-1) var(--bcsp-ease-out); }
.watch-selection-action[aria-pressed='true'] { color: var(--bcsp-ink); border-color: var(--bcsp-accent-line); background: var(--bcsp-accent-tint); }
.watch-selection-action[aria-pressed='true']::before { content: ''; width: 0.3125rem; height: 0.5625rem; margin: 0 0.125rem 0.125rem 0; border-right: 2px solid currentColor; border-bottom: 2px solid currentColor; transform: rotate(45deg); }
.watch-selection-action:active:not(:disabled):not(:focus-visible) { background: var(--bcsp-surface-3); }
.watch-selection-action:disabled { color: var(--bcsp-ink-disabled); border-color: var(--bcsp-line); background: transparent; cursor: not-allowed; opacity: 1; }
.watch-selection-control { display: grid; justify-items: stretch; gap: 0.375rem; }
.watch-selection-control__link { display: inline-flex; align-items: center; justify-content: center; min-height: var(--bcsp-control-h); padding: 0 var(--bcsp-space-2); border-radius: var(--bcsp-radius-2); color: var(--bcsp-accent-text); font-family: var(--bcsp-font-sans); font-size: var(--bcsp-text-data); font-weight: 400; line-height: 1.25rem; text-align: center; text-decoration: none; transition: background-color var(--bcsp-dur-1) var(--bcsp-ease-out), color var(--bcsp-dur-1) var(--bcsp-ease-out); }

@media (hover: hover) and (pointer: fine) {
  .watch-workspace__mode label:hover { background: var(--bcsp-hover-soft); }
  .watch-workspace__mode label:has(input:checked):hover { background: var(--bcsp-accent-tint-strong); --bcsp-focus: var(--bcsp-accent-text); --bcsp-ink-muted: var(--bcsp-ink-2); }
  .watch-workspace__diagnostics summary:hover { background: var(--bcsp-hover); }
  .watch-workspace__input:hover:not(:disabled):not(:focus-visible), .watch-workspace__select:hover:not(:disabled):not(:focus-visible) { border-color: var(--bcsp-ink-muted); }
  .watch-readiness__action:hover:not(:active) { border-color: var(--bcsp-line-control); background: var(--bcsp-control-hover); }
  .watch-toast__dismiss:hover { color: var(--bcsp-ink); background: var(--bcsp-hover); }
  .watch-selection-action:hover:not(:disabled):not(:active):not([aria-pressed='true']) { border-color: var(--bcsp-line-control); background: var(--bcsp-control-hover); }
  .watch-selection-action[aria-pressed='true']:hover:not(:disabled) { background: var(--bcsp-accent-tint-strong); --bcsp-focus: var(--bcsp-accent-text); --bcsp-ink-muted: var(--bcsp-ink-2); }
  .watch-selection-control__link:hover { color: var(--bcsp-accent-text); background: var(--bcsp-hover); text-decoration: underline; }
}
@media (min-width: 75rem) {
  .watch-workspace__command-grid { grid-template-columns: minmax(0, 7fr) minmax(0, 5fr); }
}
@media (max-width: 47.999rem) {
  .watch-workspace { gap: var(--bcsp-space-2); }
  .watch-workspace__command-grid > .watch-workspace__panel { gap: var(--bcsp-space-1); }
  .watch-workspace__section-head { gap: var(--bcsp-space-0) var(--bcsp-space-1); }
  .watch-readiness { flex-direction: column; align-items: stretch; }
  .watch-telemetry__resource, .watch-workspace__alert { grid-template-columns: minmax(0, 1fr); }
  .watch-workspace__alert { row-gap: 0.25rem; }
  .watch-workspace__alert > .watch-workspace__actions { justify-self: start; justify-content: flex-start; }
  .watch-workspace__actions { align-items: stretch; }
  .watch-workspace__actions > * { flex: 1 1 100%; }
}
@media (max-width: 20.999rem) {
  .watch-workspace { gap: var(--bcsp-space-1); }
  .watch-workspace > section[data-empty] { min-height: 0; padding-block: 0; }
  .watch-workspace__command-grid > .watch-workspace__panel { gap: var(--bcsp-space-0); }
}
@media (prefers-reduced-motion: reduce) {
  .watch-workspace__mode label, .watch-toast__dismiss, .watch-selection-action, .watch-selection-control__link, .watch-readiness__action, .watch-workspace__diagnostics summary::after { transition: none; }
  .watch-workspace__badge::before, .watch-readiness__badge::before, .watch-workspace__status-strip .bcsp-status-signal__mark, .watch-telemetry__resource[data-tone='busy'] p::before { animation: none; }
  .watch-selection-action:active:not(:disabled):not(:focus-visible), .watch-readiness__action:active:not(:focus-visible) { transform: none; }
  .watch-toast { transform: none; transition: none !important; }
  @starting-style { .watch-toast { opacity: 0; transform: none; } }
  .watch-toast[data-state='EXITING'], .watch-toast[data-state='exiting'], .watch-toast[data-exiting='true'] { opacity: 0; transform: none; }
}
@media (forced-colors: active) {
  .watch-workspace__badge, .watch-readiness__badge, .watch-readiness, .watch-workspace__alert, .watch-workspace__confirm, .watch-workspace__notice, .watch-toast, .watch-workspace__mode label { border: 1px solid CanvasText; }
  .watch-selection-action, .watch-readiness__action, .watch-toast__dismiss { border: 1px solid ButtonText; }
}
`;

export function WatchWorkspaceStyles() {
  return <style data-bcsp-watch-workspace="" href="bcsp-watch-workspace" precedence="bcsp">{WATCH_WORKSPACE_CSS}</style>;
}
