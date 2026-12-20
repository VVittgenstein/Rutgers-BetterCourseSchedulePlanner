// @vitest-environment jsdom

import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { useState } from 'react';

import { BcspI18nProvider } from '../src/ui/shared/i18n/runtime';
import {
  FILTER_FIELD_IDS,
  createNeutralFilterState,
  isSearchDataReady,
  searchDataProgress,
  type CatalogDiscoveryResponseV1,
  type FilterOptionsFieldV2,
  type FilterSchemaV1,
  type ServiceStatusV2,
} from '../src/ui/shared/product';
import { FilterPanel } from '../src/ui/shared/search/filters';
import { SEARCH_WORKSPACE_CSS } from '../src/ui/shared/search/searchStyles';

const rawSchema = JSON.parse(readFileSync(
  resolve(process.cwd(), '../crates/bcsp-contracts/tests/golden/filter-schema-v1.json'),
  'utf8',
)) as FilterSchemaV1;
const active = new Set(FILTER_FIELD_IDS);
const schema = {
  contractVersion: 2,
  fields: rawSchema.fields
    .filter(({ stableId }) => active.has(stableId as (typeof FILTER_FIELD_IDS)[number]))
    .map((field, chipOrder) => ({
      ...field,
      chipOrder,
      requestField: (field.requestField as string) === 'text' ? 'keywords' : field.requestField,
    })),
} as FilterSchemaV1;

const known = (value: string) => ({ knowledge: 'KNOWN', presence: { presence: 'PRESENT', value } } as const);
const discovery: CatalogDiscoveryResponseV1 = {
  contractVersion: 1,
  coreCodeDictionaries: [],
  observedAt: '2026-07-16T00:00:00Z',
  sources: [],
  status: {
    availability: 'CURRENT', error: null, isStale: false, lastSuccess: null, latestAttempt: null,
  },
  subjects: [],
  targets: [{
    campusLabel: known('New Brunswick'),
    key: { campus: 'NB', term: '92026' },
    provenance: {
      observationId: '10000000-0000-4000-8000-000000000001',
      observedAt: '2026-07-16T00:00:00Z',
      payloadDigest: 'a'.repeat(64),
      sourceId: 'selector',
      sourceKind: 'SELECTOR',
    },
    termLabel: known('Fall 2026'),
  }],
};

afterEach(cleanup);

describe('RC3 course workspace contract', () => {
  it('renders exactly 16 search filters after the two scope controls and disables only 03–18', () => {
    const view = render(
      <BcspI18nProvider initialLocale="en-US">
        <FilterPanel
          disabled
          discovery={discovery}
          onChange={vi.fn()}
          onSubmit={vi.fn()}
          schema={schema}
          searchAvailable={false}
          value={{ ...createNeutralFilterState('92026'), campuses: ['NB'] }}
        />
      </BcspI18nProvider>,
    );
    expect(view.container.querySelectorAll('[data-filter-row]')).toHaveLength(16);
    expect(screen.queryByRole('combobox', { name: 'Term' })).toBeNull();
    expect(screen.queryByRole('group', { name: 'Campus' })).toBeNull();
    expect(screen.getByRole('combobox', { name: 'Keyword match' }).matches(':disabled')).toBe(true);
    expect(screen.getAllByText('Apply a ready query range').length).toBeGreaterThan(0);
    expect(view.container.querySelector('[data-filter-row="FLT-C10"]')).toBeNull();
    expect(view.container.querySelector('[data-filter-row="FLT-S02"]')).toBeNull();
    expect(view.container.querySelector('[data-filter-row="FLT-S08"]')).toBeNull();
    expect(view.container.querySelector('[data-filter-row="FLT-S11"]')).toBeNull();
  });

  it('uses a case-insensitive searchable dictionary and keyboard selection for instructors', async () => {
    const loadOptions = vi.fn(async (field: FilterOptionsFieldV2, query?: string) => ({
      contractVersion: 3 as const,
      field,
      options: field === 'INSTRUCTOR' && query?.toLocaleLowerCase() === 'smi'
        ? [{ value: 'Smith, Jane', label: 'Smith, Jane' }]
        : [],
      targetVersions: [],
      truncated: false,
    }));
    const submit = vi.fn();
    function Controlled() {
      const [value, setValue] = useState<ReturnType<typeof createNeutralFilterState>>({ ...createNeutralFilterState('92026'), campuses: ['NB'] });
      return <FilterPanel discovery={discovery} loadOptions={loadOptions} onChange={setValue}
        onSubmit={submit} schema={schema} value={value} />;
    }
    render(<BcspI18nProvider initialLocale="en-US"><Controlled /></BcspI18nProvider>);
    const instructor = screen.getByRole('combobox', { name: 'Instructor' });
    fireEvent.change(instructor, { target: { value: 'SMI' } });
    await screen.findByRole('option', { name: /Smith, Jane/u });
    expect(loadOptions).toHaveBeenCalledWith('INSTRUCTOR', 'SMI', expect.any(AbortSignal));
    const active = document.getElementById(instructor.getAttribute('aria-activedescendant')!);
    expect(active?.getAttribute('data-active')).toBe('true');
    expect(active?.getAttribute('aria-selected')).toBe('false');
    fireEvent.keyDown(instructor, { key: 'Enter' });
    await waitFor(() => expect(screen.getAllByText('Smith, Jane').length).toBeGreaterThan(0));
    expect(submit).not.toHaveBeenCalled();
    fireEvent.keyDown(screen.getAllByRole('spinbutton')[0]!, { key: 'Enter' });
    expect(submit).toHaveBeenCalledTimes(1);
  });

  it('localizes published U/G course-level values in the active interface language', async () => {
    const loadOptions = vi.fn(async (field: FilterOptionsFieldV2) => ({
      contractVersion: 3 as const,
      field,
      options: field === 'COURSE_LEVEL'
        ? [
            { value: 'U', label: 'U · Undergraduate' },
            { value: 'G', label: 'G · Graduate' },
          ]
        : [],
      targetVersions: [],
      truncated: false,
    }));
    render(
      <BcspI18nProvider initialLocale="zh-CN">
        <FilterPanel
          discovery={discovery}
          loadOptions={loadOptions}
          onChange={vi.fn()}
          onSubmit={vi.fn()}
          schema={schema}
          value={{ ...createNeutralFilterState('92026'), campuses: ['NB'] }}
        />
      </BcspI18nProvider>,
    );
    expect(await screen.findByText('U · 本科')).toBeTruthy();
    expect(await screen.findByText('G · 研究生')).toBeTruthy();
  });

  it('gates only the exact applied V2 targets and keeps READY plus retry usable', () => {
    const status: ServiceStatusV2 = {
      contractVersion: 2,
      runtime: 'PUBLIC',
      observedAt: discovery.observedAt,
      discovery: discovery.status,
      level: 'PARTIALLY_READY',
      termWindow: {
        currentTerm: '92026', nextTerm: '02027',
        visibleTerms: [
          { term: '92026', relativeOffset: 0, publication: 'PUBLISHED', autoManaged: true, manualPullAllowed: false, watchable: true },
          { term: '02027', relativeOffset: 1, publication: 'PUBLISHED', autoManaged: true, manualPullAllowed: false, watchable: true },
          { term: '12027', relativeOffset: 2, publication: 'PUBLISHED', autoManaged: true, manualPullAllowed: false, watchable: true },
        ],
      },
      automaticTermSummaries: [
        { term: '92026', readyTargetCount: 1, totalTargetCount: 2 },
        { term: '02027', readyTargetCount: 1, totalTargetCount: 1 },
        { term: '12027', readyTargetCount: 1, totalTargetCount: 1 },
      ],
      operations: [],
      targets: [
        { term: '92026', campus: 'NB' }, { term: '92026', campus: 'NK' },
        { term: '02027', campus: 'NB' }, { term: '12027', campus: 'NB' },
      ].map((target) => ({
        target, primary: target.campus === 'NB', usable: target.campus === 'NB',
        snapshotAvailability: target.campus === 'NB' ? 'READY' : 'NO_COMPLETE_SNAPSHOT',
        catalogContentVersion: target.campus === 'NB' ? 1 : null,
        lastCompleteAt: target.campus === 'NB' ? discovery.observedAt : null,
        workState: target.term === '92026' ? 'RETRY_WAIT' : 'IDLE',
        nextRetryAt: target.term === '92026' ? '2026-07-16T00:01:00Z' : null, stage: null, error: null,
      })),
      issues: [],
    };
    expect(searchDataProgress(status)).toMatchObject({ current: 3, total: 4, ready: false });
    expect(isSearchDataReady(undefined)).toBe(false);
    expect(isSearchDataReady(status)).toBe(false);
    expect(isSearchDataReady(status, { term: '92026', campuses: ['NB'] })).toBe(true);
    expect(isSearchDataReady(status, { term: '92026', campuses: ['NB', 'NK'] })).toBe(false);
    expect(isSearchDataReady(status, { term: '12027', campuses: ['NB'] })).toBe(true);
    expect(SEARCH_WORKSPACE_CSS).toContain('clamp(26rem, 28vw, 34rem)');
  });
});

it('keeps the listbox ID through debounce, failure and retry; chooses only on a primary click', async () => {
  const onChange = vi.fn();
  const submit = vi.fn();
  let reject!: (error: Error) => void;
  const load = vi.fn(async (field: FilterOptionsFieldV2, query?: string) => {
    if (field === 'INSTRUCTOR' && query === 'bad') await new Promise<void>((_, fail) => { reject = fail; });
    return { contractVersion: 3 as const, field, options: [{ value: 'Smith', label: 'Smith' }], targetVersions: [], truncated: false };
  });
  render(<BcspI18nProvider initialLocale="en-US"><FilterPanel schema={schema} discovery={discovery}
    value={{ ...createNeutralFilterState('92026'), campuses: ['NB'] }} loadOptions={load} onChange={onChange} onSubmit={submit} /></BcspI18nProvider>);
  const input = screen.getByRole('combobox', { name: 'Instructor' });
  fireEvent.focus(input); fireEvent.change(input, { target: { value: 'bad' } });
  const list = document.getElementById(input.getAttribute('aria-controls')!)!;
  expect(input.getAttribute('aria-expanded')).toBe('true');
  expect(list.getAttribute('aria-busy')).toBe('true');
  await waitFor(() => expect(reject).toBeTypeOf('function'));
  await act(async () => reject(new Error('offline')));
  expect(document.getElementById(input.getAttribute('aria-controls')!)).toBe(list);
  expect(document.getElementById(input.getAttribute('aria-describedby')!)?.textContent).toBeTruthy();
  fireEvent.change(input, { target: { value: 'sm' } });
  const option = await screen.findByRole('option', { name: 'Smith' });
  for (const init of [{ isComposing: true }, { keyCode: 229 }]) {
    expect(fireEvent.keyDown(input, { key: 'Enter', ...init })).toBe(true);
  }
  expect(fireEvent.mouseDown(option, { button: 2 })).toBe(true);
  fireEvent.click(option, { button: 2 });
  expect(fireEvent.mouseDown(option, { button: 0 })).toBe(false);
  expect(onChange).not.toHaveBeenCalled();
  fireEvent.click(option);
  expect(onChange.mock.calls[0]?.[0].instructors).toEqual(['Smith']);
  const index = screen.getByLabelText('Section indexes');
  fireEvent.change(index, { target: { value: '12345' } });
  for (const init of [{ isComposing: true }, { keyCode: 229 }]) {
    expect(fireEvent.keyDown(index, { key: 'Enter', ...init })).toBe(true);
  }
  expect(onChange).toHaveBeenCalledTimes(1); expect(submit).not.toHaveBeenCalled();
  fireEvent.keyDown(index, { key: 'Enter' });
  expect(onChange.mock.calls[1]?.[0].sectionIndexes).toEqual(['12345']);
});
