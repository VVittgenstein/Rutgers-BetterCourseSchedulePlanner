import type { CourseGroupKey } from '../product/contracts/common';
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

const documentBootId = Array.from(globalThis.crypto.getRandomValues(new Uint32Array(4))).join('-');
let nextEntryId = 0;

function stateId(state: unknown): number | null {
  return state && typeof state === 'object' && 'documentBootId' in state && state.documentBootId === documentBootId
    && 'entryId' in state && typeof state.entryId === 'number' ? state.entryId : null;
}

interface CourseEntry {
  readonly documentBootId: string;
  readonly entryId: number;
  readonly restoreScroll: number | null;
  readonly courseDetailEntry: true;
  readonly key: CourseGroupKey;
  readonly listScroll: number;
}

function readCourseEntry(value: unknown): CourseEntry | null {
  if (!value || typeof value !== 'object' || !('courseDetailEntry' in value) || value.courseDetailEntry !== true
    || !('listScroll' in value) || typeof value.listScroll !== 'number' || !Number.isFinite(value.listScroll)
    || !('key' in value) || !value.key || typeof value.key !== 'object') return null;
  const entryId = stateId(value);
  if (entryId === null) return null;
  const key = value.key;
  if (!('courseString' in key) || typeof key.courseString !== 'string'
    || !('term' in key) || typeof key.term !== 'string' || !('campus' in key) || typeof key.campus !== 'string') return null;
  return { documentBootId, entryId, restoreScroll: null, courseDetailEntry: true, listScroll: value.listScroll, key: { term: key.term, campus: key.campus, courseString: key.courseString } };
}

export interface AppRouterRuntime {
  readonly courseEntry: CourseEntry | null;
  readonly isCurrentCourse: (entry: CourseEntry) => boolean;
  readonly openCourseEntry: (key: CourseGroupKey) => void;
  readonly closeCourseEntry: () => void;
  readonly clearCourseEntry: () => void;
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
  const [courseEntry, setCourseEntry] = useState(() => initialPath === undefined ? readCourseEntry(globalThis.history.state) : null);
  const entryRef = useRef(courseEntry);
  const memory = useRef<{ path: string; state: unknown }[]>([{ path: pathname, state: null }]);
  const positionByEntry = useRef(new Map<number, number>());
  const currentId = useRef(initialPath === undefined ? stateId(globalThis.history.state) : null);
  const editBack = useRef(false);
  const isCurrentCourse = useCallback((entry: CourseEntry) => {
    const active = entryRef.current;
    return active?.entryId === entry.entryId && active.key.term === entry.key.term
      && active.key.campus === entry.key.campus && active.key.courseString === entry.key.courseString;
  }, []);
  const publishEntry = useCallback((entry: CourseEntry | null) => {
    entryRef.current = entry;
    setCourseEntry(entry);
  }, []);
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

  const rememberPosition = useCallback(() => {
    const top = globalThis.scrollY ?? 0;
    if (currentId.current !== null) positionByEntry.current.set(currentId.current, top);
    if (!entryRef.current) scrollPositions.current.set(currentPathname.current, top);
  }, []);

  const traverse = useCallback((nextPath: string, state: unknown) => {
    cancelStepBackTimer();
    stepBackPending.current = false;
    const editing = editBack.current;
    editBack.current = false;
    const previous = entryRef.current;
    if (!editing) rememberPosition();
    const samePath = nextPath === currentPathname.current;
    const id = stateId(state);
    const top = id === null ? undefined : positionByEntry.current.get(id);
    currentId.current = id;
    const detail = readCourseEntry(state);
    publishEntry(detail ? { ...detail, restoreScroll: top ?? 0 } : null);
    currentPathname.current = nextPath;
    setPathname(nextPath);
    // Course content restores its own scroll after rendering. Edits retain form focus.
    if (detail || (samePath && (previous || editing))) return;
    pendingScroll.current = top ?? scrollPositions.current.get(nextPath) ?? null;
    setWorkspaceFocusRequest((request) => request + 1);
  }, [cancelStepBackTimer, publishEntry, rememberPosition]);

  useEffect(() => {
    if (initialPath !== undefined) return undefined;
    const state: unknown = globalThis.history.state;
    if (state && typeof state === 'object' && 'courseDetailEntry' in state && state.courseDetailEntry === true && !readCourseEntry(state)) {
      globalThis.history.replaceState(null, '', '/');
      currentPathname.current = '/';
      setPathname('/');
    }
    const previousScrollRestoration = globalThis.history.scrollRestoration;
    globalThis.history.scrollRestoration = 'manual';
    const syncFromBrowser = () => traverse(pathnameFrom(globalThis.location.pathname), globalThis.history.state);
    // A page shown again from the back-forward cache has no step back on its way.
    const clearStepBack = () => {
      editBack.current = false;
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
  }, [cancelStepBackTimer, initialPath, traverse]);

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
    rememberPosition();
    pendingScroll.current = scrollPositions.current.get(nextPathname) ?? null;
    cancelStepBackTimer();
    stepBackPending.current = false;
    editBack.current = false;
    const stack = memory.current;
    const previousState = initialPath === undefined ? globalThis.history.state : stack.at(-1)?.state;
    const entry = {
      ...(options?.replace ? routerEntry(previousState) : { bcspOpenedFrom: pathname }),
      documentBootId, entryId: ++nextEntryId,
    };
    if (initialPath === undefined) {
      if (options?.replace) globalThis.history.replaceState(entry, '', to);
      else globalThis.history.pushState(entry, '', to);
    } else if (options?.replace) stack[stack.length - 1] = { path: nextPathname, state: entry };
    else stack.push({ path: nextPathname, state: entry });
    currentId.current = entry.entryId;
    publishEntry(null);
    setPathname(nextPathname);
    currentPathname.current = nextPathname;
    setWorkspaceFocusRequest((request) => request + 1);
  }, [cancelStepBackTimer, initialPath, pathname, publishEntry, rememberPosition]);

  const stepBack = useCallback((fallback: () => void) => {
    if (stepBackPending.current) return;
    const earlier = reportedEarlierEntry();
    if (earlier === false) { fallback(); return; }
    stepBackPending.current = true;
    cancelStepBackTimer();
    stepBackTimer.current = globalThis.setTimeout(() => {
      stepBackTimer.current = null;
      stepBackPending.current = false;
      fallback();
    }, earlier ? REPORTED_STEP_BACK_TIMEOUT_MS : STEP_BACK_TIMEOUT_MS);
    globalThis.history.back();
  }, [cancelStepBackTimer]);

  const memoryBack = useCallback(() => {
    const stack = memory.current;
    if (stack.length > 1) stack.pop();
    const destination = stack[stack.length - 1]!;
    traverse(destination.path, destination.state);
  }, [traverse]);

  const returnTo = useCallback((to: string) => {
    const state = initialPath === undefined ? globalThis.history.state : memory.current.at(-1)?.state;
    if (routerEntry(state)?.bcspOpenedFrom === pathnameFrom(to)) {
      if (initialPath === undefined) stepBack(() => navigate(to));
      else memoryBack();
    } else navigate(to);
  }, [initialPath, memoryBack, navigate, stepBack]);

  const openCourseEntry = useCallback((key: CourseGroupKey) => {
    if (entryRef.current || stepBackPending.current) return;
    rememberPosition();
    const entry: CourseEntry = { documentBootId, entryId: ++nextEntryId, courseDetailEntry: true, restoreScroll: null, listScroll: globalThis.scrollY ?? 0, key };
    if (initialPath === undefined) globalThis.history.pushState({ ...routerEntry(globalThis.history.state), ...entry }, '');
    else memory.current.push({ path: currentPathname.current, state: entry });
    currentId.current = entry.entryId;
    publishEntry(entry);
  }, [initialPath, publishEntry, rememberPosition]);

  const leaveCourse = useCallback((editing: boolean) => {
    const entry = entryRef.current;
    if (!entry || stepBackPending.current) return;
    editBack.current = editing;
    if (editing) publishEntry(null);
    if (initialPath !== undefined) { memoryBack(); return; }
    stepBack(() => {
      editBack.current = false;
      if (readCourseEntry(globalThis.history.state)?.entryId !== entry.entryId) return;
      globalThis.history.replaceState(routerEntry(globalThis.history.state), '');
      currentId.current = null;
      publishEntry(null);
    });
  }, [initialPath, memoryBack, publishEntry, stepBack]);
  const clearCourseEntry = useCallback(() => leaveCourse(true), [leaveCourse]);
  const closeCourseEntry = useCallback(() => leaveCourse(false), [leaveCourse]);

  const value = useMemo<AppRouterRuntime>(
    () => ({ navigate, pathname, returnTo, courseEntry, isCurrentCourse, openCourseEntry, closeCourseEntry, clearCourseEntry }),
    [navigate, pathname, returnTo, courseEntry, isCurrentCourse, openCourseEntry, closeCourseEntry, clearCourseEntry],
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
