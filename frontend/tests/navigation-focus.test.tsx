// @vitest-environment jsdom

import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';

import { SharedApplication } from '../src/ui/shared/SharedApplication';
import { BcspI18nProvider } from '../src/ui/shared/i18n/runtime';
import { ProductRuntimeProvider } from '../src/ui/shared/product';
import { AppRouterProvider, RouterLink, useAppRouter } from '../src/ui/shared/routing';

afterEach(() => {
  cleanup();
  window.history.replaceState(null, '', '/');
  document.body.replaceChildren();
  vi.restoreAllMocks();
});

function RouterProbe() {
  const { pathname } = useAppRouter();
  return (
    <>
      <nav className="bcsp-navigation"><RouterLink to="/watch">Forward</RouterLink></nav>
      <button type="button">Keep focus</button>
      <main id="bcsp-workspace" tabIndex={-1}>{pathname}</main>
    </>
  );
}

describe('workspace navigation focus', () => {
  it('marks only the active destination and focuses the workspace after an in-app route', async () => {
    window.history.replaceState(null, '', '/watch');
    render(
      <BcspI18nProvider initialLocale="en-US">
        <ProductRuntimeProvider state={{ status: 'LOADING' }}>
          <SharedApplication />
        </ProductRuntimeProvider>
      </BcspI18nProvider>,
    );

    const workspace = document.getElementById('bcsp-workspace') as HTMLElement;
    expect(document.activeElement).not.toBe(workspace);
    expect(screen.getByRole('link', { name: /Watch desk/u }).getAttribute('aria-current')).toBe('page');
    expect(screen.queryByRole('link', { name: /Sections/u })).toBeNull();
    expect(screen.getByText(/Select up to 9 Sections/u)).toBeTruthy();
    expect(screen.getAllByText('Copyright (c) 2026 VVittgenstein')).toHaveLength(1);

    fireEvent.click(screen.getByRole('link', { name: /Courses/u }));

    await waitFor(() => expect(document.activeElement).toBe(workspace));
    expect(screen.getByRole('link', { name: /Courses/u }).getAttribute('aria-current')).toBe('page');
    expect(screen.getByRole('link', { name: /Watch desk/u }).hasAttribute('aria-current')).toBe(false);
  });

  it('scrolls the current narrow navigation link into view when routes change', async () => {
    vi.stubGlobal('matchMedia', (query: string) => ({ matches: query === '(max-width: 47.999rem)' }));
    try {
      renderLoadingShell();
      const watch = screen.getByRole('link', { name: /Watch desk/u });
      const scroll = vi.fn();
      watch.scrollIntoView = scroll;
      fireEvent.click(watch);
      await waitFor(() => expect(watch.getAttribute('aria-current')).toBe('page'));
      expect(scroll).toHaveBeenCalledWith({ behavior: 'auto', block: 'nearest', inline: 'nearest' });
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it('leaves initial focus alone, then focuses the workspace and restores per-page scroll', async () => {
    window.history.replaceState(null, '', '/');
    const view = render(
      <AppRouterProvider>
        <RouterProbe />
      </AppRouterProvider>,
    );
    const workspace = view.container.querySelector<HTMLElement>('#bcsp-workspace')!;
    const navigation = view.container.querySelector<HTMLElement>('.bcsp-navigation')!;
    const scrollIntoView = vi.fn();
    Object.defineProperty(navigation, 'scrollIntoView', { configurable: true, value: scrollIntoView });
    const scrollTo = vi.fn();
    Object.defineProperty(window, 'scrollTo', { configurable: true, value: scrollTo });
    Object.defineProperty(window, 'scrollY', { configurable: true, value: 320 });
    const focusKeeper = screen.getByRole('button', { name: 'Keep focus' });
    focusKeeper.focus();

    expect(document.activeElement).toBe(focusKeeper);
    expect(scrollIntoView).not.toHaveBeenCalled();

    window.history.pushState(null, '', '/watch');
    window.dispatchEvent(new PopStateEvent('popstate'));

    await screen.findByText('/watch');
    await waitFor(() => expect(document.activeElement).toBe(workspace));
    expect(scrollIntoView).toHaveBeenCalledWith({ behavior: 'auto', block: 'start' });

    Object.defineProperty(window, 'scrollY', { configurable: true, value: 44 });
    window.history.pushState(null, '', '/');
    window.dispatchEvent(new PopStateEvent('popstate'));
    await screen.findByText('/');
    await waitFor(() => expect(scrollTo).toHaveBeenCalledWith({
      behavior: 'auto',
      left: 0,
      top: 320,
    }));
  });

  it('keeps an independent window scroll position for every top-level workspace', async () => {
    window.history.replaceState(null, '', '/');
    render(<AppRouterProvider><RouterProbe /></AppRouterProvider>);
    const navigation = document.querySelector<HTMLElement>('.bcsp-navigation');
    if (navigation === null) throw new Error('navigation is required');
    Object.defineProperty(navigation, 'scrollIntoView', {
      configurable: true,
      value: vi.fn(),
    });
    const scrollTo = vi.fn();
    Object.defineProperty(window, 'scrollTo', { configurable: true, value: scrollTo });
    let currentScroll = 111;
    Object.defineProperty(window, 'scrollY', {
      configurable: true,
      get: () => currentScroll,
    });
    const pages = [
      ['/', 111],
      ['/watch', 222],
      ['/saved-views', 333],
      ['/history', 444],
      ['/settings', 555],
    ] as const;

    for (const [path, position] of pages.slice(1)) {
      window.history.pushState(null, '', path);
      window.dispatchEvent(new PopStateEvent('popstate'));
      await screen.findByText(path);
      currentScroll = position;
    }

    scrollTo.mockClear();
    for (const [path, position] of pages.slice(0, -1)) {
      window.history.pushState(null, '', path);
      window.dispatchEvent(new PopStateEvent('popstate'));
      await screen.findByText(path);
      await waitFor(() => expect(scrollTo).toHaveBeenLastCalledWith({
        behavior: 'auto',
        left: 0,
        top: position,
      }));
      currentScroll = position;
    }
  });

  function renderLoadingShell() {
    render(
      <BcspI18nProvider initialLocale="en-US">
        <ProductRuntimeProvider state={{ status: 'LOADING' }}>
          <SharedApplication />
        </ProductRuntimeProvider>
      </BcspI18nProvider>,
    );
    const workspace = document.getElementById('bcsp-workspace') as HTMLElement;
    const scrollIntoView = vi.fn();
    Object.defineProperty(workspace, 'scrollIntoView', { configurable: true, value: scrollIntoView });
    return {
      scrollIntoView,
      skipLink: screen.getByRole('link', { name: 'Skip to course workspace' }),
      workspace,
    };
  }

  it('moves focus to the workspace from the skip link without changing the address or adding an entry', () => {
    window.history.replaceState(null, '', '/');
    const { scrollIntoView, skipLink, workspace } = renderLoadingShell();
    const entries = window.history.length;
    expect(skipLink.getAttribute('href')).toBe('#bcsp-workspace');
    skipLink.focus();

    // A primary click: Enter on the focused link dispatches the same event.
    expect(fireEvent.click(skipLink)).toBe(false);
    expect(document.activeElement).toBe(workspace);
    expect(scrollIntoView).toHaveBeenCalledTimes(1);
    expect(scrollIntoView).toHaveBeenCalledWith({ behavior: 'auto', block: 'start' });
    expect(window.location.pathname).toBe('/');
    expect(window.location.hash).toBe('');
    expect(window.history.length).toBe(entries);
  });

  it('leaves modified, middle-button, and context-menu activations of the skip link to the browser', () => {
    window.history.replaceState(null, '', '/');
    const { scrollIntoView, skipLink, workspace } = renderLoadingShell();
    const cancelledByPage: boolean[] = [];
    // Runs after the page's own handler: records whether it cancelled the click, then
    // keeps jsdom from following the link.
    const observe = (event: Event) => {
      cancelledByPage.push(event.defaultPrevented);
      event.preventDefault();
    };
    document.addEventListener('click', observe);
    try {
      for (const init of [{ ctrlKey: true }, { metaKey: true }, { shiftKey: true }, { altKey: true }, { button: 1 }]) {
        fireEvent.click(skipLink, init);
      }
    } finally {
      document.removeEventListener('click', observe);
    }
    expect(cancelledByPage).toEqual([false, false, false, false, false]);
    expect(fireEvent.contextMenu(skipLink)).toBe(true);
    expect(document.activeElement).not.toBe(workspace);
    expect(scrollIntoView).not.toHaveBeenCalled();
  });
});

it.each([[false, 1500], [true, 5000]] as const)('unlocks a course Back when the browser does not traverse (reported=%s)', (reported, timeout) => {
  function Probe() {
    const { openCourseEntry, closeCourseEntry, courseEntry } = useAppRouter();
    return <button onClick={() => courseEntry ? closeCourseEntry() : openCourseEntry({ term: '92026', campus: 'NB', courseString: 'A' })}>
      {courseEntry ? 'Close course' : 'Open course'}</button>;
  }
  vi.useFakeTimers();
  const before = Object.getOwnPropertyDescriptor(window, 'navigation');
  Object.defineProperty(window, 'navigation', { configurable: true, value: reported ? { canGoBack: true } : undefined });
  const back = vi.spyOn(history, 'back').mockImplementation(() => {});
  try {
    render(<AppRouterProvider><Probe /></AppRouterProvider>);
    fireEvent.click(screen.getByText('Open course')); fireEvent.click(screen.getByText('Close course')); fireEvent.click(screen.getByText('Close course'));
    expect(back).toHaveBeenCalledTimes(1);
    act(() => vi.advanceTimersByTime(timeout));
    fireEvent.click(screen.getByText('Open course')); fireEvent.click(screen.getByText('Close course'));
    expect(back).toHaveBeenCalledTimes(2);
  } finally {
    vi.useRealTimers(); if (before) Object.defineProperty(window, 'navigation', before); else Reflect.deleteProperty(window, 'navigation');
  }
});
