import type { ReactNode } from 'react';

import { ActionButton } from '../../shared/design-system';
import { isMessageKey } from '../../shared/i18n/contract';
import { isLocalMessageKey } from '../i18n/catalog';
import { useBcspI18n } from '../../shared/i18n/runtime';
import { useLocalI18n } from '../i18n/runtime';
import { LocalPersonalStyles } from '../personal/styles';
import { localSyncMessageKey, type LocalSyncStatus } from '../personal/syncFailure';

/*
 * Page-level pieces shared by the three local pages (design spec v2: 4.2,
 * 4.9, 5.6-5.8). Tokens only; no uppercase, no tracking, weights 400/600.
 */
const LOCAL_PAGE_CSS = String.raw`
.local-page__system-state {
  display: grid;
  grid-template-columns: auto minmax(0, 1fr) auto;
  align-items: center;
  gap: var(--bcsp-space-2);
  padding: 0.5rem 0.75rem;
  border: 1px solid var(--bcsp-info-line);
  border-radius: var(--bcsp-radius-2);
  color: var(--bcsp-ink);
  background: var(--bcsp-info-tint);
  font-family: var(--bcsp-font-sans);
  font-size: var(--bcsp-text-meta);
  font-weight: 400;
  line-height: 1.6;
  --bcsp-ink-muted: var(--bcsp-ink-2);
}
.local-page__system-state::before {
  content: '';
  width: 0.5rem;
  height: 0.5rem;
  border-radius: var(--bcsp-radius-1);
  background: var(--bcsp-info);
}
.local-page__system-state[role='alert'] {
  border-color: var(--bcsp-danger-line);
  background: var(--bcsp-danger-tint);
  color: var(--bcsp-danger);
}
.local-page__system-state[role='alert']::before { background: var(--bcsp-danger-mark); }
.local-page__system-state p { margin: 0; }
.local-page__system-state > div { min-width: 0; }
.local-page__system-actions { display: flex; flex-wrap: wrap; justify-content: flex-end; gap: var(--bcsp-space-1); }
.local-page__inline-panel {
  display: grid;
  gap: var(--bcsp-space-2);
  padding: var(--bcsp-space-3);
  border-radius: var(--bcsp-radius-3);
  background: var(--bcsp-paper-raised);
  color: var(--bcsp-ink);
  font-size: var(--bcsp-text-body);
  line-height: var(--bcsp-lh-body);
}
.local-page__inline-panel--danger {
  border: 1px solid var(--bcsp-danger-line);
  background: var(--bcsp-danger-tint);
  --bcsp-ink-muted: var(--bcsp-ink-2);
}
.local-page__inline-panel p { margin: 0; }
.local-page__inline-form { display: grid; grid-template-columns: minmax(0, 1fr) auto; gap: var(--bcsp-space-2); align-items: end; }
.local-page__inline-actions { display: flex; flex-wrap: wrap; gap: var(--bcsp-space-1); }
.local-page__input {
  width: 100%;
  min-width: 0;
  height: var(--bcsp-control-h);
  min-height: var(--bcsp-control-h);
  padding: 0 0.5rem;
  border: 1px solid var(--bcsp-line-strong);
  border-radius: var(--bcsp-radius-2);
  color: var(--bcsp-ink);
  background: var(--bcsp-field);
  font: inherit;
  font-size: var(--bcsp-text-input);
}
.local-page__technical {
  display: block;
  margin-top: 0.125rem;
  overflow-wrap: anywhere;
  color: var(--bcsp-ink-muted);
  font-family: var(--bcsp-font-sans);
  font-size: var(--bcsp-text-meta);
  line-height: var(--bcsp-lh-meta);
}
.local-page__success {
  display: flex;
  align-items: center;
  gap: var(--bcsp-space-2);
  margin: 0;
  padding: 0.5rem 0.75rem;
  border: 1px solid var(--bcsp-ok-line);
  border-radius: var(--bcsp-radius-2);
  color: var(--bcsp-ink);
  background: var(--bcsp-ok-tint);
  font-family: var(--bcsp-font-sans);
  font-size: var(--bcsp-text-meta);
  font-weight: 400;
  --bcsp-ink-muted: var(--bcsp-ink-2);
  --bcsp-focus: var(--bcsp-accent-text);
  line-height: 1.6;
}
.local-page__success::before {
  content: '';
  flex: none;
  width: 0.5rem;
  height: 0.5rem;
  border-radius: var(--bcsp-radius-1);
  background: var(--bcsp-ok-mark);
}
.local-page__range-row { display: grid; grid-template-columns: minmax(0, 1fr) auto; align-items: center; gap: var(--bcsp-space-3); min-height: var(--bcsp-control-h); }
.local-page__range-row output {
  min-width: 3rem;
  font-feature-settings: "tnum" 1;
  font-size: var(--bcsp-text-body);
  font-variant-numeric: tabular-nums;
  font-weight: 600;
  text-align: right;
}
.local-page__settings-actions {
  position: sticky;
  bottom: 0;
  z-index: var(--bcsp-z-sticky-sub);
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: var(--bcsp-space-3);
  margin: var(--bcsp-space-3) -1rem -1rem;
  padding: var(--bcsp-space-3) var(--bcsp-space-4);
  border-top: 1px solid var(--bcsp-line-soft);
  border-radius: 0 0 var(--bcsp-radius-3) var(--bcsp-radius-3);
  background: var(--bcsp-paper-raised);
}
.local-page__settings-actions .local-personal__meta { font-size: var(--bcsp-text-data); line-height: var(--bcsp-lh-data); }
.local-page__settings-actions .local-personal__meta[data-state='SAVED'] { color: var(--bcsp-ok); }
.local-page__settings-actions .local-personal__meta[data-state='INVALID'],
.local-page__settings-actions .local-personal__meta[data-state='FAILED'] { color: var(--bcsp-danger); }
.local-page__reset-scope { padding: var(--bcsp-space-4) var(--bcsp-space-3); }
.local-page__reset-scope[data-scope='ALL'] { border: 1px solid var(--bcsp-danger-line); background: var(--bcsp-danger-tint); --bcsp-ink-muted: var(--bcsp-ink-2); }
.local-page__reset-scope h4 { max-width: 20rem; }
.local-page__reset-scope > .bcsp-action { width: 100%; margin-top: auto; }
.local-page__reset-scope .local-page__inline-panel { margin-top: auto; }
.local-page__reset-scope[data-scope='ALL'] .local-page__inline-panel { border-color: var(--bcsp-danger-line); background: var(--bcsp-paper-raised); }
.local-page__history-state { display: flex; flex-wrap: wrap; align-items: center; gap: var(--bcsp-space-1); }
@media (hover: hover) and (pointer: fine) {
  .local-page__input:hover:not(:disabled):not(:focus-visible) { border-color: var(--bcsp-ink-muted); }
}
@media (max-width: 47.999rem) {
  .local-page__system-state { grid-template-columns: auto minmax(0, 1fr); }
  .local-page__system-actions { grid-column: 1 / -1; justify-content: flex-start; }
}
@media (max-width: 31.999rem) {
  .local-page__inline-form { grid-template-columns: minmax(0, 1fr); }
  .local-page__inline-actions > .bcsp-action,
  .local-page__settings-actions > .bcsp-action { width: 100%; }
}
`;

export function LocalRevisionTag({ revision }: { readonly revision: number }) {
  const local = useLocalI18n();
  return (
    <span className="local-personal__tag" data-state="REVISION">
      {local.t('local.saved.revision_label')} <samp>{local.formatNumber(revision)}</samp>
    </span>
  );
}

export type MaybePromise<T> = T | Promise<T>;

export interface LocalPageAsyncState {
  readonly error?: Error | string | null | undefined;
  /** The provider's sync status; a FAILED notice selects a specific headline. */
  readonly notice?: LocalSyncStatus | undefined;
  readonly onClearError?: (() => void) | undefined;
  readonly onReload?: (() => MaybePromise<void>) | undefined;
  readonly pending?: boolean | undefined;
}

export interface LocalPageFrameProps extends LocalPageAsyncState {
  readonly children: ReactNode;
  readonly intro: string;
  /** Legacy heading eyebrow; the shell heading renders the page title, so nothing reads it. */
  readonly kicker?: string | undefined;
  readonly title: string;
}

export function localFailureMessageKey(notice: LocalSyncStatus | undefined) {
  return notice?.phase === 'FAILED'
    ? localSyncMessageKey(notice) ?? 'local.status.error'
    : 'local.status.error';
}

export function LocalPageFrame({
  children,
  error = null,
  notice,
  onClearError,
  onReload,
  pending = false,
}: LocalPageFrameProps) {
  const local = useLocalI18n();
  const shared = useBcspI18n();
  const errorHeadline = local.t(localFailureMessageKey(notice));
  const rawDetail = (error instanceof Error ? error.message : error)?.trim() ?? '';
  const translatedDetail = isMessageKey(rawDetail) ? shared.t(rawDetail)
    : isLocalMessageKey(rawDetail) ? local.t(rawDetail)
    : /^[a-z][\w-]*(?:\.[\w-]+)+$/iu.test(rawDetail) ? '' : rawDetail;
  const errorDetail = rawDetail === 'error.internal' || translatedDetail === errorHeadline
    || translatedDetail.includes('{{') ? '' : translatedDetail;
  const offersPageReload = notice?.phase === 'FAILED' && notice.reason === 'STATE_RESET';

  return (
    <div className="local-personal">
      <LocalPersonalStyles />
      <style data-bcsp-local-page="" href="bcsp-local-page" precedence="bcsp">{LOCAL_PAGE_CSS}</style>
      {pending ? (
        <div aria-live="polite" className="local-page__system-state" role="status">
          <p>{local.t('local.status.busy')}</p>
        </div>
      ) : null}
      {error === null ? null : (
        <div className="local-page__system-state" role="alert">
          <div>
            <p>{errorHeadline}</p>
            {errorDetail.length === 0 ? null : (
              <span className="local-page__technical">{errorDetail}</span>
            )}
          </div>
          <div className="local-page__system-actions">
            {offersPageReload ? (
              <ActionButton onClick={() => globalThis.location?.reload()}>
                {local.t('local.action.reload_page')}
              </ActionButton>
            ) : null}
            {onReload === undefined ? null : (
              <ActionButton onClick={() => void onReload()} tone="accent">
                {local.t('local.action.reload')}
              </ActionButton>
            )}
            {onClearError === undefined ? null : (
              <ActionButton onClick={onClearError} tone="quiet">
                {shared.t('action.close')}
              </ActionButton>
            )}
          </div>
        </div>
      )}
      {children}
    </div>
  );
}

export async function completeAction(action: () => MaybePromise<void>): Promise<boolean> {
  try {
    await action();
    return true;
  } catch {
    return false;
  }
}
