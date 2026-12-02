/**
 * Shell chrome (spec 5.1 / 5.2): one 48px sticky app bar, the workspace heading and the
 * service-status card. Consumes only --bcsp-* tokens; the only runtime token it reads is
 * --bcsp-navigation-height, which SharedApplication publishes from the measured nav.
 *
 * Layout note: masthead and navigation share the same 48px band. The shell is a flex column
 * (sticky children of a flex container may travel the whole column; sticky grid items are
 * clamped to their own grid area, so the spec's fixed-row grid cannot stick). The nav sits on
 * top of the masthead through a negative top margin and lets pointer events fall through
 * everywhere except on the links; below 48rem it becomes its own 44px row under the masthead.
 */
export const BCSP_SHELL_CSS = String.raw`
.bcsp-shell {
  --bcsp-brand-w: 5rem;
  --bcsp-lang-w: 6.5rem;
  display: flex;
  flex-direction: column;
  width: 100%;
  min-height: 100dvh;
  color: var(--bcsp-ink);
  background: var(--bcsp-paper);
}

.bcsp-skip-link {
  position: fixed;
  top: 0.75rem;
  left: 0.75rem;
  z-index: var(--bcsp-z-skip);
  padding: 0.75rem 1rem;
  border-radius: var(--bcsp-radius-2);
  color: var(--bcsp-accent-ink);
  background: var(--bcsp-accent);
  box-shadow: var(--bcsp-elev-2);
  font-family: var(--bcsp-font-sans);
  font-size: var(--bcsp-text-body);
  font-weight: 600;
  line-height: 1.25rem;
  text-decoration: none;
  transform: translateY(-200%);
}

.bcsp-skip-link:focus {
  transform: translateY(0);
}

/* ---- App bar: masthead (brand + language) ---- */
.bcsp-masthead {
  position: sticky;
  top: 0;
  z-index: var(--bcsp-z-nav);
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: var(--bcsp-space-3);
  height: var(--bcsp-nav-h);
  padding: 0 var(--bcsp-gutter);
  border-bottom: 1px solid var(--bcsp-line);
  background: var(--bcsp-paper);
}

.bcsp-masthead__identity {
  display: flex;
  align-items: center;
  width: var(--bcsp-brand-w);
  min-width: 0;
  flex: 0 0 var(--bcsp-brand-w);
  height: 100%;
  padding: 0;
}

.bcsp-masthead__title {
  display: flex;
  align-items: baseline;
  gap: var(--bcsp-space-1);
  min-width: 0;
  margin: 0;
  overflow: hidden;
  white-space: nowrap;
  font-weight: 400;
  line-height: 1.25rem;
}

.bcsp-masthead__mark {
  flex: none;
  color: var(--bcsp-ink);
  font-size: var(--bcsp-text-title);
  font-weight: 600;
  line-height: 1.25rem;
}

.bcsp-masthead__name {
  display: none;
  min-width: 0;
  overflow: hidden;
  color: var(--bcsp-ink-muted);
  font-size: var(--bcsp-text-meta);
  font-weight: 400;
  line-height: 1.125rem;
  text-overflow: ellipsis;
}

.bcsp-masthead__utility {
  display: flex;
  justify-content: flex-end;
  align-items: center;
  min-width: 0;
  flex: 0 0 auto;
  height: 100%;
}

.bcsp-language {
  display: inline-flex;
  align-items: center;
  min-width: 0;
  min-inline-size: 0;
  margin: 0;
  padding: 0;
  border: 1px solid var(--bcsp-line);
  border-radius: var(--bcsp-radius-2);
  background: transparent;
}

.bcsp-language__button {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  min-width: 2.75rem;
  min-height: var(--bcsp-control-h-sm);
  padding: 0 0.625rem;
  border: 0;
  border-radius: var(--bcsp-radius-1);
  color: var(--bcsp-ink-muted);
  background: transparent;
  font-family: var(--bcsp-font-sans);
  font-size: var(--bcsp-text-meta);
  font-weight: 600;
  line-height: 1.125rem;
  white-space: nowrap;
  cursor: pointer;
  transition:
    background-color var(--bcsp-dur-1) var(--bcsp-ease-out),
    color var(--bcsp-dur-1) var(--bcsp-ease-out);
}

.bcsp-language__button[aria-pressed='true'] {
  color: var(--bcsp-ink);
  background: var(--bcsp-surface-2);
}


/* ---- App bar: navigation overlaid on the free middle of the masthead ---- */
.bcsp-navigation {
  position: sticky;
  top: 0;
  z-index: calc(var(--bcsp-z-nav) + 1);
  /* The router scrolls this element into view after a route change. On phones the
     nav is a second row that starts one masthead down, so without this margin the
     browser lands the document 48px in and buries the page title under the bar. */
  scroll-margin-top: var(--bcsp-nav-h);
  display: flex;
  align-items: center;
  height: var(--bcsp-nav-h);
  margin-top: calc(-1 * var(--bcsp-nav-h));
  padding: 0 calc(var(--bcsp-gutter) + var(--bcsp-lang-w)) 0 calc(var(--bcsp-gutter) + var(--bcsp-brand-w));
  background: transparent;
  pointer-events: none;
  font-family: var(--bcsp-font-sans);
}

.bcsp-navigation__link {
  display: inline-flex;
  align-items: center;
  min-width: 0;
  height: var(--bcsp-nav-h);
  margin-right: var(--bcsp-space-4);
  padding: 0 0.25rem;
  border-bottom: 2px solid transparent;
  color: var(--bcsp-ink-2);
  font-size: var(--bcsp-text-body);
  font-weight: 400;
  line-height: 1.25rem;
  text-decoration: none;
  white-space: nowrap;
  pointer-events: auto;
  transition:
    color var(--bcsp-dur-1) var(--bcsp-ease-out),
    border-color var(--bcsp-dur-2) var(--bcsp-ease-out);
}

.bcsp-navigation__count { text-align: start; margin-inline-start: 0.3125rem; font-variant-numeric: tabular-nums; }

.bcsp-navigation__link:last-child {
  margin-right: 0;
}

.bcsp-navigation__link span {
  display: none;
}

.bcsp-navigation__link[data-active='true'] {
  color: var(--bcsp-ink);
  border-bottom-color: var(--bcsp-accent-text);
  font-weight: 600;
}


/* ---- Workspace ---- */
/* #bcsp-workspace is the element the skip link and the router's post-navigation
   focus actually scroll to, so it -- not only the section inside it -- has to
   clear the sticky app bar, which is two rows tall on phones. Without this the
   page title lands behind the navigation after every route change. */
.bcsp-main {
  display: block;
  flex: 1 0 auto;
  min-height: 32rem;
  scroll-margin-top: var(--bcsp-navigation-height, 3rem);
}

.bcsp-workspace {
  max-width: var(--bcsp-content-max);
  min-width: 0;
  margin: 0 auto;
  padding: var(--bcsp-space-4) var(--bcsp-gutter) var(--bcsp-space-6);
  scroll-margin-top: var(--bcsp-navigation-height, 3rem);
}

.bcsp-workspace__heading {
  display: grid;
  grid-template-columns: minmax(0, 1fr) minmax(23rem, 1.1fr);
  align-items: start;
  gap: var(--bcsp-space-4);
  padding-bottom: var(--bcsp-space-2);
}

.bcsp-workspace__identity {
  min-width: 0;
}

.bcsp-workspace__title {
  margin: 0;
  color: var(--bcsp-ink);
  font-size: var(--bcsp-text-display);
  font-weight: 600;
  line-height: var(--bcsp-lh-display);
  text-wrap: balance;
}

.bcsp-workspace__intro {
  margin: var(--bcsp-space-1) 0 0;
  color: var(--bcsp-ink-muted);
  font-size: var(--bcsp-text-meta);
  line-height: var(--bcsp-lh-meta);
}

.bcsp-workspace__status-slot {
  display: grid;
  min-width: 0;
  gap: var(--bcsp-space-2);
}

.bcsp-state-wrap {
  margin-top: var(--bcsp-space-5);
}

/* ---- Service status card (spec 5.2; DOM unchanged) ---- */
.bcsp-service-status {
  display: grid;
  gap: 0;
  min-width: 0;
  margin: 0;
  padding: 0.5rem 0.75rem;
  border: 1px solid var(--bcsp-line);
  border-radius: var(--bcsp-radius-3);
  background: var(--bcsp-paper-raised);
  --bcsp-mark: var(--bcsp-warn);
  --bcsp-progress: var(--bcsp-info);
}

.bcsp-service-status:not([data-expanded]) {
  grid-template-columns: minmax(0, 1.2fr) minmax(0, 0.6fr) minmax(0, 0.65fr) minmax(3rem, 0.6fr);
  grid-template-areas: "headline operation operation progress" "counts counts diagnostics diagnostics";
  column-gap: 0.5rem;
  align-items: center;
}

.bcsp-service-status:not([data-expanded]) .bcsp-service-status__lead { grid-area: headline; }
.bcsp-service-status:not([data-expanded]) .bcsp-service-status__operation { grid-area: operation; }
.bcsp-service-status:not([data-expanded]) .bcsp-service-status__progress { grid-area: progress; }
.bcsp-service-status:not([data-expanded]) .bcsp-service-status__counts { grid-area: counts; }
.bcsp-service-status:not([data-expanded]) .bcsp-service-status__detail {
  grid-column: 1 / -1;
  grid-row: 2;
  display: grid;
  grid-template-columns: subgrid;
  pointer-events: none;
}
.bcsp-service-status:not([data-expanded]) .bcsp-service-status__detail > summary {
  grid-column: 3 / -1;
  justify-content: flex-end;
  gap: 0.375rem;
  text-decoration: none;
  pointer-events: auto;
}
.bcsp-service-status__detail::details-content { grid-column: 1 / -1; pointer-events: auto; }
.bcsp-service-status:not([data-expanded]) .bcsp-service-status__counts {
  align-self: start;
  align-items: center;
  min-height: var(--bcsp-control-h-sm);
}
.bcsp-service-status:not([data-expanded]) .bcsp-service-status__kicker,
.bcsp-service-status:not([data-expanded]) .bcsp-service-status__label { display: none; }

.bcsp-service-status[data-expanded] {
  --bcsp-ink-muted: var(--bcsp-ink-2);
  border-color: var(--bcsp-danger-line);
  background: var(--bcsp-danger-tint);
}

.bcsp-service-status__lead {
  display: flex;
  align-items: center;
  gap: 0.375rem;
  min-width: 0;
}

.bcsp-service-status__lead > div {
  display: flex;
  flex-wrap: wrap;
  align-items: baseline;
  gap: 0 var(--bcsp-space-1);
  min-width: 0;
}

.bcsp-service-status__signal[data-loading='true']::before {
  width: 0.625rem;
  height: 0.625rem;
  border: 2px solid var(--bcsp-info);
  border-top-color: transparent;
  border-radius: var(--bcsp-radius-pill);
  background: transparent;
  animation: bcsp-status-turn 900ms steps(8, end) infinite;
}

@keyframes bcsp-status-turn {
  to { transform: rotate(1turn); }
}

.bcsp-service-status__kicker,
.bcsp-service-status__headline,
.bcsp-service-status__detail p {
  margin: 0;
}

.bcsp-service-status__kicker,
.bcsp-service-status__label {
  color: var(--bcsp-ink-muted);
  font-family: var(--bcsp-font-sans);
  font-size: var(--bcsp-text-meta);
  font-weight: 400;
  line-height: var(--bcsp-lh-meta);
}

.bcsp-service-status__headline {
  min-width: 0;
  color: var(--bcsp-ink);
  font-size: var(--bcsp-text-body);
  font-weight: 600;
  line-height: 1.25rem;
  overflow-wrap: anywhere;
}

.bcsp-service-status__operation {
  display: flex;
  flex-wrap: wrap;
  align-items: baseline;
  gap: 0 var(--bcsp-space-1);
  min-width: 0;
}

.bcsp-service-status__operation strong,
.bcsp-service-status__operation samp {
  overflow-wrap: anywhere;
}

.bcsp-service-status__operation strong {
  color: var(--bcsp-ink-2);
  font-size: 0.8125rem;
  font-weight: 400;
  line-height: 1.125rem;
}

.bcsp-service-status__operation samp {
  color: var(--bcsp-ink-muted);
  font-size: var(--bcsp-text-data);
}

.bcsp-service-status__progress {
  display: grid;
  grid-template-columns: minmax(0, 1fr) auto;
  align-items: center;
  gap: var(--bcsp-space-2);
  min-width: 3.5rem;
}

.bcsp-service-status__progress progress {
  display: block;
  width: 100%;
  height: 0.25rem;
  border: 0;
  border-radius: var(--bcsp-radius-1);
  color: var(--bcsp-progress);
  background: var(--bcsp-line);
  accent-color: var(--bcsp-accent-text);
  appearance: none;
  overflow: hidden;
}

.bcsp-service-status__progress progress::-webkit-progress-bar { background: var(--bcsp-line); }
.bcsp-service-status__progress progress::-webkit-progress-value { background: var(--bcsp-progress); }
.bcsp-service-status__progress progress::-moz-progress-bar { background: var(--bcsp-progress); }
.bcsp-service-status[data-level='ready'] { --bcsp-progress: var(--bcsp-ok-mark); --bcsp-mark: var(--bcsp-ok-mark); }
.bcsp-service-status[data-expanded] { --bcsp-progress: var(--bcsp-danger-mark); --bcsp-mark: var(--bcsp-danger-mark); }

.bcsp-service-status__progress span {
  min-inline-size: 4ch;
  text-align: end;
  color: var(--bcsp-ink-muted);
  font-family: var(--bcsp-font-mono);
  font-variant-ligatures: none;
  font-size: var(--bcsp-text-micro);
  font-weight: 400;
  font-variant-numeric: tabular-nums;
  line-height: var(--bcsp-lh-micro);
  white-space: nowrap;
}

/*
 * Counts read as one quiet line ("92026 3/3 - 02027 3/3", spec 5.2 row 4) rather than
 * as tiles: a tile grid here both cost a row of height and risked the empty trailing
 * cell of spec 11.1. With no cell chrome there is no track left to look empty.
 */
.bcsp-service-status__counts {
  display: flex;
  flex-wrap: wrap;
  gap: 0 var(--bcsp-space-2);
  min-width: 0;
  margin: 0;
}

.bcsp-service-status__counts div {
  display: flex;
  flex: 0 1 auto;
  align-items: baseline;
  gap: 0.375rem;
  min-width: 0;
}

.bcsp-service-status__counts dt {
  min-width: 0;
  overflow: hidden;
  color: var(--bcsp-ink-muted);
  font-family: var(--bcsp-font-sans);
  font-size: var(--bcsp-text-meta);
  font-weight: 400;
  line-height: var(--bcsp-lh-meta);
  text-overflow: ellipsis;
  white-space: nowrap;
}

.bcsp-service-status__counts dt samp {
  color: inherit;
  font-size: var(--bcsp-text-data);
}

.bcsp-service-status__counts dd {
  margin: 0;
  color: var(--bcsp-ink);
  font-family: var(--bcsp-font-mono);
  font-variant-ligatures: none;
  font-feature-settings: "tnum" 1;
  font-size: var(--bcsp-text-data);
  font-weight: 600;
  font-variant-numeric: tabular-nums;
  line-height: var(--bcsp-lh-data);
  white-space: nowrap;
}

.bcsp-service-status__detail {
  min-width: 0;
  margin: 0;
  color: var(--bcsp-ink-muted);
  font-size: var(--bcsp-text-meta);
  line-height: var(--bcsp-lh-meta);
}

.bcsp-service-status__detail summary {
  position: relative;
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: var(--bcsp-space-1);
  min-height: var(--bcsp-control-h-sm);
  padding: 0 0.125rem;
  border-radius: var(--bcsp-radius-2);
  color: var(--bcsp-ink-2);
  font-family: var(--bcsp-font-sans);
  font-size: var(--bcsp-text-meta);
  font-weight: 400;
  line-height: var(--bcsp-lh-meta);
  text-decoration: underline;
  text-decoration-color: var(--bcsp-line-strong);
  text-underline-offset: 0.15em;
  list-style: none;
  cursor: pointer;
}

.bcsp-service-status__detail summary::-webkit-details-marker {
  display: none;
}

.bcsp-service-status__detail summary::after {
  content: '';
  flex: none;
  width: 0.375rem;
  height: 0.375rem;
  margin-right: 0.25rem;
  border-right: 1.5px solid currentColor;
  border-bottom: 1.5px solid currentColor;
  transform: rotate(-45deg);
  transition: transform var(--bcsp-dur-2) var(--bcsp-ease-out);
}

.bcsp-service-status__detail[open] summary::after {
  transform: rotate(45deg);
}

.bcsp-service-status__diagnostics {
  display: grid;
  gap: 0.375rem;
  margin: 0.25rem 0.375rem 0.375rem;
  padding: var(--bcsp-space-2);
  border-radius: var(--bcsp-radius-2);
  background: var(--bcsp-surface-2);
  color: var(--bcsp-ink-muted);
  font-size: var(--bcsp-text-meta);
  line-height: var(--bcsp-lh-meta);
}

.bcsp-service-status[data-level='degraded'] .bcsp-service-status__diagnostics,
.bcsp-service-status[data-level='error'] .bcsp-service-status__diagnostics,
.bcsp-service-status[data-connection='interrupted'] .bcsp-service-status__diagnostics {
  background: var(--bcsp-paper-raised);
}

.bcsp-service-status__diagnostics p {
  color: var(--bcsp-ink-2);
}

.bcsp-service-status__diagnostics samp {
  font-size: var(--bcsp-text-data);
  line-height: var(--bcsp-lh-data);
  overflow-wrap: anywhere;
}

.bcsp-service-status__lead .bcsp-service-status__retry {
  flex: none;
  margin-top: 0;
  margin-left: auto;
}

/* ---- Footer ---- */
.bcsp-footer {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: var(--bcsp-space-3);
  min-height: 2.75rem;
  padding: var(--bcsp-space-4) var(--bcsp-gutter);
  border-top: 1px solid var(--bcsp-line);
  color: var(--bcsp-ink-muted);
  font-family: var(--bcsp-font-sans);
  font-size: var(--bcsp-text-meta);
  line-height: var(--bcsp-lh-meta);
}

.bcsp-footer__copyright {
  min-width: 0;
  overflow-wrap: anywhere;
}

/* ---- Hover (fine pointers only) ---- */
@media (hover: hover) and (pointer: fine) {
  .bcsp-language__button:hover {
    color: var(--bcsp-ink);
  }

  .bcsp-navigation__link:hover {
    color: var(--bcsp-ink);
  }

  .bcsp-service-status__detail summary:hover {
    background: var(--bcsp-hover);
    color: var(--bcsp-ink);
  }
}

/* ---- Responsive ---- */
@media (min-width: 75rem) {
  .bcsp-shell {
    --bcsp-brand-w: 18rem;
  }

  .bcsp-masthead__name {
    display: block;
  }
}

@media (max-width: 63.999rem) {
  .bcsp-navigation__link {
    margin-right: var(--bcsp-space-3);
  }
}

@media (max-width: 47.999rem) {
  /* The overlay is dropped: the nav becomes a 44px row under the 48px masthead and both stick. */
  .bcsp-navigation {
    top: var(--bcsp-nav-h);
    display: flex;
    flex-wrap: nowrap;
    height: 2.75rem;
    overflow-x: auto;
    overflow-y: hidden;
    scrollbar-width: none;
    margin-top: 0;
    padding: 0 var(--bcsp-gutter);
    background: var(--bcsp-paper);
    pointer-events: auto;
  }

  .bcsp-navigation::after {
    content: '';
    position: absolute;
    inset: auto 0 0;
    border-bottom: 1px solid var(--bcsp-line);
    pointer-events: none;
  }
  .bcsp-navigation::-webkit-scrollbar { display: none; }
  .bcsp-navigation__link:focus-visible { outline-offset: -2px; }

  .bcsp-navigation__link,
  .bcsp-navigation__link:last-child {
    flex: none;
    justify-content: center;
    min-inline-size: 2.75rem;
    height: 100%;
    margin-right: 0;
    padding: 0 0.5rem;
  }

  .bcsp-workspace {
    padding: var(--bcsp-space-1) var(--bcsp-gutter) var(--bcsp-space-5);
  }

  .bcsp-service-status:not([data-expanded]) {
    grid-template-columns: minmax(0, 1fr) minmax(0, 0.55fr) minmax(0, 0.55fr) auto;
    column-gap: 0.25rem;
    padding-block: 0.25rem;
  }
  .bcsp-service-status__progress {
    grid-template-columns: minmax(3.5rem, 1fr) auto;
    gap: 0.25rem;
  }
  .bcsp-workspace__heading {
    grid-template-columns: minmax(0, 1fr);
    gap: var(--bcsp-space-0);
    padding-bottom: var(--bcsp-space-0);
  }

  .bcsp-workspace[data-courses]:has(.bcsp-search-workspace[data-has-results]) .bcsp-workspace__intro {
    position: absolute;
    width: 1px;
    height: 1px;
    overflow: hidden;
    clip-path: inset(50%);
  }
  .bcsp-workspace__intro { margin-top: var(--bcsp-space-0); }

  .bcsp-footer {
    flex-wrap: wrap;
    padding: var(--bcsp-space-3) var(--bcsp-gutter);
    padding-bottom: max(var(--bcsp-space-3), env(safe-area-inset-bottom));
  }
}

@media (max-width: 47.999rem) and (pointer: coarse) {
  .bcsp-language { height: 2rem; }
  .bcsp-language__button {
    position: relative;
    height: 100%;
    min-height: 0;
  }
  .bcsp-language__button::before {
    content: '';
    position: absolute;
    inset: -7px 0;
  }
}

@media (max-width: 20.999rem) {

  .bcsp-language__button {
    padding: 0 0.5rem;
  }
}

/* ---- Forced colours ---- */
@media (forced-colors: active) {
  .bcsp-navigation__link[data-active='true'] {
    border-bottom-color: Highlight;
  }

  .bcsp-language__button[aria-pressed='true'],
  .bcsp-service-status__retry {
    border: 1px solid ButtonText;
  }

  .bcsp-service-status__signal {
    border-color: CanvasText;
  }
}

/* ---- Reduced motion (spec 9): no transitions, no transforms, no spin / pulse ---- */
@media (prefers-reduced-motion: reduce) {
  .bcsp-language__button,
  .bcsp-navigation__link,
  .bcsp-service-status__retry,
  .bcsp-service-status__detail summary::after {
    transition: none;
  }

  .bcsp-language__button:active:not(:focus-visible),
  .bcsp-navigation__link:active:not(:focus-visible),
  .bcsp-service-status__retry:active:not(:focus-visible) {
    transform: none;
  }

  .bcsp-service-status__signal[data-loading='true']::before {
    animation: none;
  }
}
`;

export function ShellStyles() {
  return <style data-bcsp-shell-styles="" href="bcsp-shell-styles" precedence="bcsp">{BCSP_SHELL_CSS}</style>;
}
