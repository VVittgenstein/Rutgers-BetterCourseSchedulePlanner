/*
 * Local pages: saved views, history, settings (design spec v2: sections 4.2,
 * 4.5, 4.7, 4.9, 5.6-5.8, 11.1). Tokens only, weights 400/600, no uppercase
 * or tracking; every card/tile/fact grid fills its row.
 */
const LOCAL_PERSONAL_CSS = String.raw`
.local-personal { display: grid; max-width: 64rem; gap: var(--bcsp-space-4); margin-top: var(--bcsp-space-1); }
.local-personal__meta, .local-personal__status { margin: 0; color: var(--bcsp-ink-muted); font-family: var(--bcsp-font-sans); font-size: var(--bcsp-text-meta); font-weight: 400; line-height: var(--bcsp-lh-meta); }
.local-personal__label { margin: 0; color: var(--bcsp-ink-2); font-family: var(--bcsp-font-sans); font-size: var(--bcsp-text-meta); font-weight: 600; line-height: var(--bcsp-lh-meta); }

/* ---- Section cards (spec 4.5, 4.6) ---- */
.local-personal__section { display: grid; align-content: start; gap: var(--bcsp-space-3); min-width: 0; padding: 1rem; border: 1px solid var(--bcsp-line); border-radius: var(--bcsp-radius-3); background: var(--bcsp-paper-raised); }
.local-personal__section-head { display: flex; flex-wrap: wrap; align-items: center; justify-content: space-between; gap: var(--bcsp-space-2); min-height: var(--bcsp-control-h); }
.local-personal__section-head > p { flex: 1 1 100%; margin: 0; color: var(--bcsp-ink-muted); font-size: var(--bcsp-text-body); line-height: var(--bcsp-lh-body); }
.local-personal__section-title { margin: 0; font-size: var(--bcsp-text-title); font-weight: 600; line-height: var(--bcsp-lh-title); }
.local-personal__section-title:focus-visible { outline: 2px solid var(--bcsp-focus); outline-offset: 1px; border-radius: var(--bcsp-radius-1); }

/* ---- Forms and fields (spec 4.2) ---- */
.local-personal__form, .local-personal__grid, .local-personal__list { margin: 0; padding: 0; list-style: none; }
.local-personal__form { display: grid; grid-template-columns: minmax(0, 1fr) auto; gap: var(--bcsp-space-2); align-items: end; }
.local-personal__field { display: grid; gap: var(--bcsp-space-1); min-width: 0; }
.local-personal__field > span, .local-personal__field label { color: var(--bcsp-ink-2); font-family: var(--bcsp-font-sans); font-size: var(--bcsp-text-meta); font-weight: 600; line-height: var(--bcsp-lh-meta); }
.local-personal input:where(:not([type='range'], [type='checkbox'], [type='radio'])), .local-personal select { width: 100%; min-width: 0; height: var(--bcsp-control-h); min-height: var(--bcsp-control-h); padding: 0 0.5rem; border: 1px solid var(--bcsp-line-strong); border-radius: var(--bcsp-radius-2); color: var(--bcsp-ink); background: var(--bcsp-field); font: inherit; font-size: var(--bcsp-text-input); transition: border-color var(--bcsp-dur-1) var(--bcsp-ease-out); }
.local-personal input:focus-visible, .local-personal select:focus-visible { border-color: var(--bcsp-focus); outline: 2px solid var(--bcsp-focus); outline-offset: 1px; }
.local-personal input:disabled, .local-personal select:disabled { color: var(--bcsp-ink-disabled); background: transparent; opacity: 1; border-color: var(--bcsp-line); cursor: not-allowed; }
.local-personal input:enabled[aria-invalid='true'], .local-personal input:enabled:invalid:not(:placeholder-shown) { border-color: var(--bcsp-danger); }
.local-personal select { appearance: none; padding-right: 2.25rem; }
.local-personal__select-control { position: relative; display: block; min-width: 0; }
.local-personal__select-control::after { content: ''; position: absolute; top: calc(50% - 0.3125rem); right: 0.875rem; width: 0.375rem; height: 0.375rem; border-right: 1.5px solid currentColor; border-bottom: 1.5px solid currentColor; transform: rotate(45deg); pointer-events: none; color: var(--bcsp-ink-muted); }
.local-personal input[type='range'] { width: 100%; }
.local-personal__form > .bcsp-action { min-width: 0; }

/* ---- Card lists: flex wrap with growing items so every row is filled (spec 11.1) ---- */
.local-personal__list { display: flex; flex-wrap: wrap; gap: var(--bcsp-space-3); }
.local-personal__list > li, .local-personal__history > li { flex: 1 1 18rem; min-width: 0; }
.local-personal__history > li { flex-basis: 20rem; }
.local-personal__card { display: grid; align-content: start; gap: var(--bcsp-space-2); min-width: 0; padding: 0.75rem; border-radius: var(--bcsp-radius-3); background: transparent; border: 1px solid var(--bcsp-line); }
.local-personal__card h4 { margin: 0; overflow-wrap: anywhere; font-size: var(--bcsp-text-subtitle); font-weight: 600; line-height: var(--bcsp-lh-subtitle); }
.local-personal__card h4:focus-visible { outline: 2px solid var(--bcsp-focus); outline-offset: 1px; border-radius: var(--bcsp-radius-1); }
.local-personal__card > p { margin: 0; color: var(--bcsp-ink-muted); font-size: var(--bcsp-text-body); line-height: var(--bcsp-lh-body); }
.local-personal__identity { display: flex; flex-wrap: wrap; align-items: flex-start; justify-content: space-between; gap: var(--bcsp-space-2); }
.local-personal__identity > div { min-width: 0; }
.local-personal__actions { display: flex; flex-wrap: wrap; gap: var(--bcsp-space-1); align-items: center; }

/* ---- Badges: one tone map (spec 4.7) ---- */
.local-personal__badge {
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
.local-personal__badge::before {
  content: '';
  flex: none;
  width: 0.5rem;
  height: 0.5rem;
  border: 1px solid var(--bcsp-mark, var(--bcsp-line-strong));
  border-radius: var(--bcsp-radius-1);
  background: var(--bcsp-mark, transparent);
}
.local-personal__badge[data-state='CLEAN'], .local-personal__badge[data-state='READY'] { --bcsp-mark: var(--bcsp-ok-mark); color: var(--bcsp-ok); }
.local-personal__badge[data-state='MODIFIED'], .local-personal__badge[data-state='REVIEW_REQUIRED'] { --bcsp-mark: var(--bcsp-warn); color: var(--bcsp-warn); }
.local-personal__badge[data-state='DANGER'], .local-personal__badge[data-state='INCOMPATIBLE'] { --bcsp-mark: var(--bcsp-danger-mark); color: var(--bcsp-danger); }
.local-personal__badge[data-state='CLOSED'] { --bcsp-mark: var(--bcsp-danger-mark); color: var(--bcsp-ink-2); }
.local-personal__tag {
  display: inline-flex;
  align-items: center;
  gap: 0.25rem;
  height: 1.125rem;
  padding: 0 0.375rem;
  border: 1px solid var(--bcsp-line);
  border-radius: var(--bcsp-radius-1);
  color: var(--bcsp-ink-2);
  background: transparent;
  font-size: var(--bcsp-text-micro);
  font-weight: 400;
}

/* ---- Notes and banners (spec 4.9) ---- */
.local-personal__notice { margin: 0; color: var(--bcsp-ink-muted); font-size: var(--bcsp-text-body); line-height: var(--bcsp-lh-body); }
.local-personal__notice p { margin: 0; }
.local-personal__notice ul { margin: var(--bcsp-space-1) 0 0; padding-left: 1.25rem; }
.local-personal__notice[role='alert'], .local-personal__notice[role='status'], .local-personal__notice[role='group'], .local-personal__notice--review { display: grid; gap: var(--bcsp-space-1); padding: 0.5rem 0.75rem 0.5rem 1.875rem; border: 1px solid var(--bcsp-info-line); border-radius: var(--bcsp-radius-2); color: var(--bcsp-ink); background: var(--bcsp-info-tint); position: relative; font-size: var(--bcsp-text-meta); line-height: 1.6; --bcsp-ink-muted: var(--bcsp-ink-2); --bcsp-mark: var(--bcsp-info); }
.local-personal__notice.local-personal__notice--review { border-color: var(--bcsp-warn-line); background: var(--bcsp-warn-tint); --bcsp-mark: var(--bcsp-warn); --bcsp-focus: var(--bcsp-accent-text); }
.local-personal__notice[role='alert'], .local-personal__notice[role='group'] { border-color: var(--bcsp-danger-line); background: var(--bcsp-danger-tint); --bcsp-mark: var(--bcsp-danger-mark); color: var(--bcsp-danger); }
.local-personal__notice:is([role='alert'], [role='status'], [role='group'], .local-personal__notice--review)::before {
  content: '';
  position: absolute;
  top: 0.875rem;
  left: 0.75rem;
  width: 0.5rem;
  height: 0.5rem;
  border-radius: var(--bcsp-radius-1);
  background: var(--bcsp-mark);
}
.local-personal__notice[role='group'] .local-personal__actions { margin-top: var(--bcsp-space-1); }

/* ---- Settings form: explicit two-column grid, never an empty track (spec 5.8, 11.1) ---- */
.local-personal__settings { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: var(--bcsp-space-4) var(--bcsp-space-5); }
.local-personal__settings > .local-personal__field:last-child:nth-child(odd) { grid-column: 1 / -1; }
.local-personal__reset-grid { display: flex; flex-wrap: wrap; gap: var(--bcsp-space-3); }
.local-personal__reset-grid > * { flex: 1 1 16rem; min-width: 0; }
.local-personal__history a {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  min-inline-size: var(--bcsp-control-h-sm);
  min-block-size: var(--bcsp-control-h-sm);
  vertical-align: middle;
}
.local-personal__history { display: flex; flex-wrap: wrap; gap: var(--bcsp-space-3); }

/* ---- Fact grids: explicit two columns, odd last item spans (spec 4.10, 11.1) ---- */
.local-personal__facts { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: var(--bcsp-space-2) var(--bcsp-space-4); margin: 0; }
.local-personal__facts > div { min-width: 0; }
.local-personal__facts > div:last-child:nth-child(odd) { grid-column: 1 / -1; }
.local-personal__facts dt { color: var(--bcsp-ink-muted); font-family: var(--bcsp-font-sans); font-size: var(--bcsp-text-meta); line-height: var(--bcsp-lh-meta); }
.local-personal__facts dd { margin: 0.125rem 0 0; overflow-wrap: anywhere; color: var(--bcsp-ink); font-feature-settings: "tnum" 1; font-size: var(--bcsp-text-body); font-variant-numeric: tabular-nums; line-height: var(--bcsp-lh-body); }

.local-personal input[aria-invalid='true'] + .local-personal__meta { color: var(--bcsp-danger); }

/* Synchronization notices remain available above the rail footer. */
.local-personal-sync { position: fixed; z-index: var(--bcsp-z-sync); left: 0.75rem; bottom: calc(0.75rem + env(safe-area-inset-bottom)); display: flex; flex-wrap: wrap; align-items: center; gap: var(--bcsp-space-1); max-width: min(22rem, calc(100vw - 2rem)); padding: 0.5rem 0.75rem; border-radius: var(--bcsp-radius-2); color: var(--bcsp-ink); background: var(--bcsp-paper-raised); box-shadow: var(--bcsp-elev-2); font-family: var(--bcsp-font-sans); font-size: var(--bcsp-text-data); font-weight: 400; line-height: var(--bcsp-lh-data); border: 1px solid var(--bcsp-line-control); }
.local-personal-sync:empty, .local-personal-sync:not([data-attention]) { display: none; }
.local-personal-sync[data-error='true'] { color: var(--bcsp-danger); background: var(--bcsp-danger-tint); border-color: var(--bcsp-danger-line); --bcsp-ink-muted: var(--bcsp-ink-2); }
.local-personal-sync .bcsp-action { color: inherit; border-color: currentColor; border-radius: var(--bcsp-radius-2); background: transparent; }

@media (hover: hover) and (pointer: fine) {
  .local-personal input:hover:enabled:not(:focus-visible):not([aria-invalid='true']):valid, .local-personal select:hover:not(:disabled):not(:focus-visible) { border-color: var(--bcsp-ink-muted); }
  .local-personal-sync .bcsp-action:hover:not(:disabled) { color: inherit; border-color: currentColor; background: var(--bcsp-hover); }
}
.local-personal-sync-position { display: contents; }
@media (min-width: 48rem) {
  .local-personal-sync-position {
    position: fixed;
    inset-inline: var(--bcsp-gutter);
    bottom: calc(0.75rem + env(safe-area-inset-bottom));
    z-index: var(--bcsp-z-sync);
    display: grid;
    grid-template-columns: minmax(var(--sync-rail-clearance, 0px), 1fr) fit-content(22rem) minmax(0, 1fr);
    pointer-events: none;
  }
  body:has(.bcsp-workspace[data-courses]) .local-personal-sync-position {
    --sync-rail-clearance: calc(clamp(26rem, 28vw, 34rem) + 0.75rem);
  }
  .local-personal-sync {
    position: static;
    grid-column: 2;
    width: fit-content;
    min-width: 0;
    max-width: 100%;
    margin-inline: auto;
    pointer-events: auto;
  }
  .local-personal-sync-position:not(:has([data-attention])) { display: none; }
}
@media (48rem <= width < 78rem) {
  .watch-toast-region { anchor-name: --bcsp-toast-region; }
  body:has(.watch-toast) .local-personal-sync-position {
    bottom: max(0.75rem, calc(anchor(--bcsp-toast-region top, 0px) + 0.5rem));
  }
}
@media (max-width: 47.999rem) {
  /* A visible sync notice uses part of the phone's fixed-height budget.
     The masthead scrolls away while the route navigation and section heading stay available. */
  body:has(.bcsp-workspace[data-courses]):has(.local-personal-sync[data-attention]) .bcsp-masthead { position: relative; }
  body:has(.bcsp-workspace[data-courses]):has(.local-personal-sync[data-attention]) .bcsp-navigation { top: 0; }
  body:has(.local-personal-sync[data-attention]) .bcsp-workspace[data-courses] :is(.search-results__header, .filter-panel__group-head) {
    top: calc(2.75rem + var(--bcsp-readiness-height, 0px));
  }
  body:has(.bcsp-workspace[data-courses]) .local-personal-sync:has(button) {
    display: grid;
    grid-template-columns: minmax(0, 1fr) minmax(3.5rem, 5rem);
    width: calc(100vw - 1.5rem);
    gap: 0.5rem;
  }
  body:has(.bcsp-workspace[data-courses]) .local-personal-sync button {
    min-width: 0;
    padding-inline: 0.25rem;
    white-space: normal;
    line-height: var(--bcsp-lh-meta);
  }
  body:has(.bcsp-workspace[data-courses]):has(.local-personal-sync[data-attention]:not([data-phase='SAVING'],[data-phase='RECOVERED'])) .bcsp-navigation {
    position: relative;
    top: auto;
  }
  body:has(.local-personal-sync[data-attention]:not([data-phase='SAVING'],[data-phase='RECOVERED'])) .bcsp-workspace[data-courses] :is(.search-results__header, .filter-panel__group-head) {
    top: var(--bcsp-readiness-height, 0px);
  }
  .local-personal__settings { grid-template-columns: minmax(0, 1fr); }
  .local-personal__settings > .local-personal__field:last-child:nth-child(odd) { grid-column: auto; }
}
@media (max-width: 31.999rem) {
  .local-personal__form { grid-template-columns: minmax(0, 1fr); }
  .local-personal__facts { grid-template-columns: minmax(0, 1fr); }
  .local-personal__facts > div:last-child:nth-child(odd) { grid-column: auto; }
}
@media (prefers-reduced-motion: reduce) { .local-personal *, .local-personal *::before, .local-personal *::after { scroll-behavior: auto !important; transition-duration: 0.01ms !important; } }
@media (forced-colors: active) {
  .local-personal__badge, .local-personal__tag, .local-personal__card, .local-personal__notice[role='alert'], .local-personal__notice[role='group'], .local-personal-sync { border: 1px solid CanvasText; }
}
`;

export function LocalPersonalStyles() {
  return <style data-bcsp-local-personal="" href="bcsp-local-personal" precedence="bcsp">{LOCAL_PERSONAL_CSS}</style>;
}
