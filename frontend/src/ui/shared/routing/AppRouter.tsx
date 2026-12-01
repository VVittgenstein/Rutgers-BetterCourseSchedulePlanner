import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
  type AnchorHTMLAttributes,
  type MouseEvent,
  type ReactNode,
} from 'react';

export interface AppRouterRuntime {
  readonly navigate: (to: string, options?: { readonly replace?: boolean }) => void;
  readonly pathname: string;
  /**
   * Leaves the current route for `to`. When the current browser entry records that
   * this router opened it from `to`, the browser steps back one entry: no entry is
   * added and `to` gets its saved scroll position back. Otherwise (a directly opened
   * address, an entry without that record, a browser that reports no earlier entry,
   * or the in-memory router used by tests) this is `navigate(to)`.
   *
   * A step back that the browser has not reported (popstate) when its wait ends also
   * becomes `navigate(to)`, which adds an entry. Hiding the page, showing it again, a
   * router navigation, or unmounting the router before then cancels that navigation.
   */
  readonly returnTo: (to: string) => void;
}

const AppRouterContext = createContext<AppRouterRuntime | null>(null);

export interface AppRouterProviderProps {
  readonly children: ReactNode;
  readonly initialPath?: string;
}

/** The `history.state` this router writes on an entry it pushes: the route it was opened from. */
interface RouterEntryState {
  readonly bcspOpenedFrom: string;
}

/**
 * How long Back waits for the browser to report its step back (popstate) before it
 * navigates instead, when the Navigation API gives no report on an earlier entry. A
 * browser with no entry to return to does nothing at all. The wait cannot tell that
 * apart from a step back still under way (on a busy page, or to an entry that loads
 * another document): such a step back, if it ends after the wait, comes after that
 * navigation.
 */
const STEP_BACK_TIMEOUT_MS = 1_500;

/**
 * The wait when the Navigation API reports an earlier entry (canGoBack is true). The
 * browser then has an entry to step back to, so the wait only keeps Back from staying
 * unresponsive; being longer, it gives a slow step back more time to be reported
 * before Back navigates.
 */
const REPORTED_STEP_BACK_TIMEOUT_MS = 5_000;

function pathnameFrom(to: string): string {
  return new URL(to, globalThis.location?.href ?? 'http://localhost/').pathname;
}

/** The router state in a `history.state` value. Any other value (not an object, an array, a field of another type) has none. */
function routerEntry(state: unknown): RouterEntryState | null {
  if (typeof state !== 'object' || state === null || Array.isArray(state)) return null;
  const { bcspOpenedFrom } = state as { readonly bcspOpenedFrom?: unknown };
  return typeof bcspOpenedFrom === 'string' ? { bcspOpenedFrom } : null;
}

/**
 * What the Navigation API, where the browser has it, reports about an earlier entry:
 * true (there is one) or false (there is none). Null when there is no such report: no
 * Navigation API, or a canGoBack that is not a boolean.
 */
function reportedEarlierEntry(): boolean | null {
  const navigation: unknown = Reflect.get(globalThis, 'navigation');
  if (typeof navigation !== 'object' || navigation === null || !('canGoBack' in navigation)) return null;
  return typeof navigation.canGoBack === 'boolean' ? navigation.canGoBack : null;
}

export function AppRouterProvider({ children, initialPath }: AppRouterProviderProps) {
  const [pathname, setPathname] = useState(() =>
    pathnameFrom(initialPath ?? globalThis.location?.pathname ?? '/'));
  const [workspaceFocusRequest, setWorkspaceFocusRequest] = useState(0);
  const scrollPositions = useRef(new Map<string, number>());
  const pendingScroll = useRef<number | null | undefined>(undefined);
  const currentPathname = useRef(pathname);
  // Set from a step back until the browser reports it (popstate), the page is shown
  // again (pageshow), or the router navigates, so a second click in that gap cannot
  // step back past the entry being returned to.
  const stepBackPending = useRef(false);
  // Navigates instead when the step back's wait passes without that report.
  const stepBackTimer = useRef<ReturnType<typeof globalThis.setTimeout> | null>(null);

  const cancelStepBackTimer = useCallback(() => {
    if (stepBackTimer.current === null) return;
    globalThis.clearTimeout(stepBackTimer.current);
    stepBackTimer.current = null;
  }, []);

  useEffect(() => {
    if (initialPath !== undefined) return undefined;
    const previousScrollRestoration = globalThis.history.scrollRestoration;
    globalThis.history.scrollRestoration = 'manual';
    const syncFromBrowser = () => {
      cancelStepBackTimer();
      stepBackPending.current = false;
      const nextPathname = pathnameFrom(globalThis.location.pathname);
      scrollPositions.current.set(currentPathname.current, globalThis.scrollY ?? 0);
      pendingScroll.current = scrollPositions.current.get(nextPathname) ?? null;
      currentPathname.current = nextPathname;
      setPathname(nextPathname);
      setWorkspaceFocusRequest((request) => request + 1);
    };
    // A page shown again from the back-forward cache has no step back on its way.
    const clearStepBack = () => {
      cancelStepBackTimer();
      stepBackPending.current = false;
    };
    globalThis.addEventListener('popstate', syncFromBrowser);
    globalThis.addEventListener('pageshow', clearStepBack);
    // The page is being replaced or cached: a fallback must not navigate it any more.
    globalThis.addEventListener('pagehide', cancelStepBackTimer);
    return () => {
      cancelStepBackTimer();
      globalThis.history.scrollRestoration = previousScrollRestoration;
      globalThis.removeEventListener('popstate', syncFromBrowser);
      globalThis.removeEventListener('pageshow', clearStepBack);
      globalThis.removeEventListener('pagehide', cancelStepBackTimer);
    };
  }, [cancelStepBackTimer, initialPath]);

  useEffect(() => {
    if (workspaceFocusRequest === 0) return;
    const workspace = globalThis.document?.getElementById('bcsp-workspace');
    if (workspace === null || workspace === undefined) return;
    workspace.focus({ preventScroll: true });
    const restore = pendingScroll.current;
    pendingScroll.current = undefined;
    if (typeof restore === 'number') {
      globalThis.scrollTo?.({ behavior: 'auto', left: 0, top: restore });
      return;
    }
    globalThis.document?.querySelector<HTMLElement>('.bcsp-navigation')
      ?.scrollIntoView?.({ behavior: 'auto', block: 'start' });
  }, [workspaceFocusRequest]);

  const navigate = useCallback((to: string, options?: { readonly replace?: boolean }) => {
    const nextPathname = pathnameFrom(to);
    scrollPositions.current.set(pathname, globalThis.scrollY ?? 0);
    pendingScroll.current = scrollPositions.current.get(nextPathname) ?? null;
    if (initialPath === undefined) {
      cancelStepBackTimer();
      stepBackPending.current = false;
      if (options?.replace === true) {
        // The replaced entry is still preceded by the same entries, so it keeps its origin.
        globalThis.history.replaceState(routerEntry(globalThis.history.state), '', to);
      } else {
        const entry: RouterEntryState = { bcspOpenedFrom: pathname };
        globalThis.history.pushState(entry, '', to);
      }
    }
    setPathname(nextPathname);
    currentPathname.current = nextPathname;
    setWorkspaceFocusRequest((request) => request + 1);
  }, [cancelStepBackTimer, initialPath, pathname]);

  const returnTo = useCallback((to: string) => {
    // Read when Back is used, so an entry reached by traversal or a page shown again
    // from the back-forward cache is judged by the state it carries now.
    const entry = initialPath === undefined ? routerEntry(globalThis.history.state) : null;
    if (entry !== null && entry.bcspOpenedFrom === pathnameFrom(to)) {
      if (stepBackPending.current) return;
      const earlierEntry = reportedEarlierEntry();
      if (earlierEntry !== false) {
        stepBackPending.current = true;
        cancelStepBackTimer();
        // Started before history.back(), so a popstate that arrives at once still cancels it.
        stepBackTimer.current = globalThis.setTimeout(() => {
          // No popstate yet: the browser did not move (the entry to return to is gone, for
          // example) or has not finished moving, which this cannot tell apart. Navigating
          // keeps Back working; it adds an entry.
          stepBackTimer.current = null;
          stepBackPending.current = false;
          navigate(to);
        }, earlierEntry === true ? REPORTED_STEP_BACK_TIMEOUT_MS : STEP_BACK_TIMEOUT_MS);
        globalThis.history.back();
        return;
      }
    }
    navigate(to);
  }, [cancelStepBackTimer, initialPath, navigate]);

  const value = useMemo<AppRouterRuntime>(
    () => ({ navigate, pathname, returnTo }),
    [navigate, pathname, returnTo],
  );
  return <AppRouterContext.Provider value={value}>{children}</AppRouterContext.Provider>;
}

export function useAppRouter(): AppRouterRuntime {
  const runtime = useContext(AppRouterContext);
  if (runtime === null) throw new Error('AppRouterProvider is missing');
  return runtime;
}

export interface RouterLinkProps extends Omit<AnchorHTMLAttributes<HTMLAnchorElement>, 'href'> {
  /** Follow a plain click with `returnTo(to)` instead of `navigate(to)`. */
  readonly returning?: boolean | undefined;
  readonly to: string;
}

export function RouterLink({ children, onClick, returning = false, target, to, ...props }: RouterLinkProps) {
  const { navigate, returnTo } = useAppRouter();

  function follow(event: MouseEvent<HTMLAnchorElement>) {
    onClick?.(event);
    if (
      event.defaultPrevented
      || event.button !== 0
      || event.metaKey
      || event.ctrlKey
      || event.shiftKey
      || event.altKey
      || (target !== undefined && target !== '_self')
    ) return;
    event.preventDefault();
    if (returning) returnTo(to);
    else navigate(to);
  }

  return <a {...props} href={to} onClick={follow} target={target}>{children}</a>;
}
