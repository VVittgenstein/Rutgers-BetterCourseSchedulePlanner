import type { CourseGroupKey, SectionKey } from '../product/contracts/common';

export {
  AppRouterProvider,
  RouterLink,
  useAppRouter,
  type AppRouterProviderProps,
  type AppRouterRuntime,
  type RouterLinkProps,
} from './AppRouter';

export function sectionHref(key: SectionKey): string {
  return `/sections/${encodeURIComponent(key.term)}/${encodeURIComponent(key.campus)}/${encodeURIComponent(key.index)}`;
}

export function courseGroupIdentity(key: CourseGroupKey): string {
  return JSON.stringify([key.term, key.campus, key.courseString]);
}
