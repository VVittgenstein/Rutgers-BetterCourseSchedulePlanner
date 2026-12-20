import { PRODUCT_PROTOCOL_VERSION, ACTIVE_QUERY_CONTRACT_VERSION, searchDataProgress, isSearchDataReady } from '../src/ui/shared/product';
import { sectionHref } from '../src/ui/shared/routing';
import { resolveQueryScopeAction } from '../src/ui/shared/search/QueryScopeControl';
import { matchReasonMessageKeys, refreshClassificationMessageKeys } from '../src/ui/shared/i18n/presenter';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { spawnSync } from 'node:child_process';
import { join } from 'node:path';
import { tmpdir } from 'node:os';
import { fileURLToPath } from 'node:url';
import type { ProductGoldens } from './support/productGoldens';

import { describe, expect, it } from 'vitest';

import {
  FILTER_FIELD_IDS,
  FILTER_REQUEST_FIELDS,
  createCourseQueryRequestV1,
  createNeutralFilterState,
  serializeFilterRequestV1,
  toFilterValuesV1,
  type FilterStateV1,
} from '../src/ui/shared/product/filters';

function goldenSource(name: string): string {
  return readFileSync(new URL('../../crates/bcsp-contracts/tests/golden/' + name, import.meta.url), 'utf8');
}

function readGolden<K extends keyof ProductGoldens>(name: K): ProductGoldens[K] {
  return JSON.parse(goldenSource(name));
}

it('type-checks the actual Rust JSON literals against their named TypeScript contracts', () => {
  const names = [
    'filter-schema-v1.json',
    'course-query-request-v1.json',
    'course-query-response-v1.json',
    'catalog-discovery-v1.json',
    'open-refresh-status-v1.json',
    'open-observation-v1.json',
    'watch-client-start-v1.json',
    'watch-server-start-result-v1.json',
    'service-status-v2.json',
    'section-key-v1.json',
    'identity-payload-v1.json',
    'match-explanation-v1.json',
    'open-pull-attempt-v1.json',
    'open-refresh-observation-v1.json',
    'ws-client-envelope-v1.json',
    'ws-server-envelope-v1.json',
    'contract-manifest-v1.json',
  ] satisfies (keyof ProductGoldens)[];
  const members = names.map((name) => {
    const key = JSON.stringify(name);
    return key + ': (' + goldenSource(name).trimEnd() + ' as const satisfies ProductGoldens[' + key + '])';
  }).join(',\n');
  const root = fileURLToPath(new URL('../', import.meta.url));
  const dir = mkdtempSync(join(tmpdir(), 'rbcsp-golden-contracts-'));
  try {
    writeFileSync(join(dir, 'literals.ts'), "import type { ProductGoldens } from 'rust-product-goldens';\n"
      + 'export const fixtures = {\n' + members + '\n} as const satisfies ProductGoldens;');
    const config = join(dir, 'tsconfig.json');
    writeFileSync(config, JSON.stringify({
      extends: join(root, 'tsconfig.base.json'),
      compilerOptions: { noEmit: true, types: [], paths: { 'rust-product-goldens': [join(root, 'tests/support/productGoldens.ts')] } },
      files: ['literals.ts'],
    }));
    const check = spawnSync(process.execPath, [
      join(root, 'node_modules', 'typescript', 'bin', 'tsc'), '--project', config, '--pretty', 'false',
    ], { cwd: root, encoding: 'utf8', timeout: 30_000 });
    expect(check.status, check.error?.message ?? check.stdout + check.stderr).toBe(0);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

describe('Rust query product contracts', () => {
  it('binds the 18-field V3 contract plus additive uncertainty flags to the Rust schema', () => {
    const schema = readGolden('filter-schema-v1.json');
    expect(schema.contractVersion).toBe(3);
    expect(schema.fields.map(({ stableId }) => stableId)).toEqual(FILTER_FIELD_IDS);
    expect(schema.fields.map(({ requestField }) => requestField)).toEqual(
      FILTER_REQUEST_FIELDS.filter((field) => field !== 'includeIncomplete'),
    );
    expect(schema.fields.map(({ chipOrder }) => chipOrder)).toEqual(
      Array.from({ length: 18 }, (_, index) => index),
    );
    expect(FILTER_FIELD_IDS).toHaveLength(18);
    expect(FILTER_FIELD_IDS).not.toEqual(expect.arrayContaining([
      'FLT-C10', 'FLT-S02', 'FLT-S08', 'FLT-S11',
    ]));
    expect(FILTER_REQUEST_FIELDS).not.toEqual(expect.arrayContaining([
      'courseLocations', 'sectionNumbers', 'buildingRoom', 'eligibility', 'text',
    ]));

    const neutral = createNeutralFilterState('T2026F');
    const values = toFilterValuesV1(neutral);
    expect(Object.keys(values)).toEqual(FILTER_REQUEST_FIELDS);
    for (const field of schema.fields) {
      if (field.canonicalNeutral.kind === 'JSON') {
        expect(values[field.requestField], field.stableId).toEqual(field.canonicalNeutral.value);
      } else {
        expect(field.requestField).toBe('term');
      }
    }
  });

  it('serializes the representative Rust course-query request byte-for-value', () => {
    const golden = readGolden('course-query-request-v1.json');
    const state = golden.filters.values as FilterStateV1;
    expect(createCourseQueryRequestV1(state, golden.page, golden.sort)).toEqual(golden);
    expect(JSON.parse(serializeFilterRequestV1(state))).toEqual(golden.filters);
  });

  it('normalizes tokens and enum order exactly once without inventing a term', () => {
    expect(() => toFilterValuesV1(createNeutralFilterState())).toThrow(/term is required/u);
    const state: FilterStateV1 = {
      ...createNeutralFilterState('T2026F'),
      keywords: [' structures ', 'data', 'data'],
      courseNumberBands: [400, 0, 100, 100],
      openStatuses: ['UNKNOWN', 'CLOSED', 'OPEN'],
      modalities: ['HYBRID', 'ONLINE', 'ON_CAMPUS_OR_IN_PERSON'],
      instructors: ['  Ada   Lovelace ', 'Ada Lovelace'],
      availability: [
        { weekday: 'FRIDAY', startMinute: 600, endMinute: 700 },
        { weekday: 'MONDAY', startMinute: 700, endMinute: 800 },
      ],
    };
    const values = toFilterValuesV1(state);
    expect(values.keywords).toEqual(['data', 'structures']);
    expect(values.courseNumberBands).toEqual([0, 100, 400]);
    expect(values.openStatuses).toEqual(['OPEN', 'CLOSED', 'UNKNOWN']);
    expect(values.modalities).toEqual([
      'ON_CAMPUS_OR_IN_PERSON', 'ONLINE', 'HYBRID',
    ]);
    expect(values.instructors).toEqual(['Ada Lovelace']);
    expect(values.availability.map(({ weekday }) => weekday)).toEqual(['MONDAY', 'FRIDAY']);
  });

  it('matches the Rust u32 course-number band boundary exactly', () => {
    const maximumValidBand = 4_294_967_100;
    expect(toFilterValuesV1({
      ...createNeutralFilterState('T2026F'),
      courseNumberBands: [maximumValidBand],
    }).courseNumberBands).toEqual([maximumValidBand]);

    for (const invalidBand of [4_294_967_200, 4_294_967_295, Number.MAX_SAFE_INTEGER]) {
      expect(() => toFilterValuesV1({
        ...createNeutralFilterState('T2026F'),
        courseNumberBands: [invalidBand],
      })).toThrow(/u32-safe nonnegative multiples of 100/u);
    }
  });

  it('reuses the Rust response, discovery, Open, and Watch goldens', () => {
    const response = readGolden('course-query-response-v1.json');
    const discovery = readGolden('catalog-discovery-v1.json');
    const status = readGolden('open-refresh-status-v1.json');
    const observation = readGolden('open-observation-v1.json');
    const start = readGolden('watch-client-start-v1.json');
    const startResult = readGolden('watch-server-start-result-v1.json');

    expect(response).toMatchObject({ contractVersion: 3, items: [] });
    expect(discovery.targets[0]?.key).toEqual(status.batch);
    expect(discovery.subjects[0]?.provenance.kind).toBe('DISCOVERY');
    expect(observation.sectionKey).toMatchObject(status.batch);
    expect(start.type).toBe('START_WATCH');
    expect(startResult.type).toBe('START_RESULT');
  });
});

describe('cross-language wire contracts', () => {
  it('uses the Rust protocol versions and closed envelope field sets', () => {
    const manifest = readGolden('contract-manifest-v1.json');
    expect(manifest.schemaVersion).toBe(1);
    expect(manifest.apiProtocolVersion).toBe(PRODUCT_PROTOCOL_VERSION);
    expect(manifest.wsProtocolVersion).toBe(PRODUCT_PROTOCOL_VERSION);
    for (const [schema, file] of [
      ['bcsp.ws.client-envelope.v1', 'ws-client-envelope-v1.json'],
      ['bcsp.ws.server-envelope.v1', 'ws-server-envelope-v1.json'],
      ['bcsp.service.status.v2', 'service-status-v2.json'],
      ['bcsp.open.pull-attempt.v1', 'open-pull-attempt-v1.json'],
      ['bcsp.open.refresh-observation.v1', 'open-refresh-observation-v1.json'],
    ] as const) {
      const fields = manifest.schemas.find(({ id }) => id === schema)?.fields.map(({ name }) => name).sort();
      expect(Object.keys(readGolden(file)).sort(), schema).toEqual(fields);
    }
    expect(manifest.scalarConstraints.find(({ id }) => id === 'query-contract-version')?.semantic)
      .toContain('active product requests require ' + ACTIVE_QUERY_CONTRACT_VERSION);
    for (const domain of ['open', 'watch']) {
      expect(manifest.scalarConstraints.find(({ id }) => id === domain + '-contract-version')?.semantic)
        .toBe('only integer 1 is accepted');
    }
  });

  it('projects the V2 term window, automatic counts, active work and target errors', () => {
    const status = readGolden('service-status-v2.json');
    const { currentTerm, nextTerm, visibleTerms } = status.termWindow;
    const automatic = visibleTerms.filter(({ autoManaged }) => autoManaged);
    expect(visibleTerms.find(({ relativeOffset }) => relativeOffset === -1))
      .toMatchObject({ term: '12026', watchable: false, manualPullAllowed: true });
    expect(automatic.map(({ term }) => term)).toEqual(status.automaticTermSummaries.map(({ term }) => term));
    expect(automatic.every(({ watchable, manualPullAllowed }) => watchable && !manualPullAllowed)).toBe(true);
    expect(searchDataProgress(status)).toMatchObject({ current: 1, total: 12 * automatic.length, ready: false });
    const term = visibleTerms.find(({ relativeOffset }) => relativeOffset === 0)!;
    expect(term.term).toBe(currentTerm);
    expect(visibleTerms.find(({ relativeOffset }) => relativeOffset === 1)?.term).toBe(nextTerm);
    const scope = { term: term.term, campuses: ['NB'] };
    expect(isSearchDataReady(status, scope)).toBe(true);
    expect(resolveQueryScopeAction({ actionPending: false, applied: null, candidate: scope, status, term }))
      .toMatchObject({ kind: 'APPLY', enabled: true, observation: { active: true, readyCount: 1 } });
    expect(status.operations[0]).toMatchObject({ target: { term: '92026', campus: 'NB' }, stage: 'CATALOG_FETCH' });
    expect(status.targets[0]?.error).toMatchObject({ code: 'OPEN_UPSTREAM_TRANSPORT', httpStatus: 503, traceId: '00000000-0000-4000-8000-000000000001' });
  });

  it('retains nested Course and Section identities and stable match reasons', () => {
    const key = readGolden('section-key-v1.json');
    const bundle = readGolden('identity-payload-v1.json');
    expect(bundle.sectionKey).toEqual(key);
    expect(sectionHref(key)).toBe('/sections/T2026F/CAMPUS_A/00001');
    expect(bundle.courseVariantKey.group).toEqual(bundle.courseGroupKey);
    expect(bundle.courseGroupKey).toMatchObject({ term: key.term, campus: key.campus, courseString: '00:000:001' });
    const match = readGolden('match-explanation-v1.json');
    expect(match.outcome).toBe('UNCERTAIN');
    expect(match.reasons.map(({ code, field }) => [matchReasonMessageKeys[code], field]))
      .toEqual([['match.reason.missing_reliable_data', 'meeting.location']]);
  });

  it('connects the Open attempt and applied observation to their telemetry projection', () => {
    const attempt = readGolden('open-pull-attempt-v1.json');
    const applied = readGolden('open-refresh-observation-v1.json');
    const status = readGolden('open-refresh-status-v1.json');
    expect(attempt.batch).toEqual(applied.batch);
    expect(attempt.http).toMatchObject({ statusCode: 503, retryAfter: '120', decodedBytes: 0 });
    expect(attempt.counts).toMatchObject({ catalogSections: 10, matchedOpenSections: 0 });
    expect(attempt.classification).toBe('FAILED');
    expect(attempt.failureClass).toBe(status.latestFailure?.failureClass);
    expect(applied.http).toMatchObject({ statusCode: 200, decodedBytes: 42 });
    expect(applied.counts).toMatchObject({ catalogSections: 10, matchedOpenSections: 2, closedSections: 8, orphanIndexes: 1 });
    expect(applied.classification).toBe(status.latestAttempt?.classification);
    expect(refreshClassificationMessageKeys[applied.classification]).toBe(refreshClassificationMessageKeys.VALID_APPLIED);
    expect(status.lastValidObservation).toMatchObject({ observationId: applied.observationId, stateHash: applied.stateHash, observedAt: applied.observedAt });
    expect(status.scheduler.schedulerLagMilliseconds).toBe(applied.schedule.schedulerLagMilliseconds);
  });
});

describe('Open record wire structure', () => {
  const manifest = readGolden('contract-manifest-v1.json');
  const schemas = new Map(manifest.schemas.map((schema) => [schema.id, schema]));
  const scalars = new Map(manifest.scalarConstraints.map((scalar) => [scalar.id, scalar]));
  function accepts(ref: string, value: unknown): boolean {
    if (ref.startsWith('$optional:')) return value === null || accepts(ref.slice(10), value);
    if (ref.startsWith('$schema:')) {
      const schema = schemas.get(ref.slice(8))!;
      if (schema.enumValues) return typeof value === 'string' && schema.enumValues.includes(value);
      if (value === null || typeof value !== 'object' || Array.isArray(value)) return false;
      return schema.fields.every((field) => Object.hasOwn(value, field.name)
        ? accepts(field.typeRef, Reflect.get(value, field.name)) : !field.required);
    }
    if (ref.startsWith('$scalar:')) {
      const name = ref.slice(8);
      const scalar = scalars.get(name)!;
      if (name === 'open-contract-version') return value === 1;
      if (name === 'open-http-status-code') return typeof value === 'number' && Number.isInteger(value) && value >= 100 && value <= 599;
      if (scalar.pattern && (typeof value !== 'string' || !new RegExp(scalar.pattern, 'u').test(value))) return false;
      return accepts('$primitive:' + scalar.wireType, value);
    }
    switch (ref) {
      case '$primitive:string': return typeof value === 'string';
      case '$primitive:bool': return typeof value === 'boolean';
      case '$primitive:rfc3339-timestamp': return typeof value === 'string' && Number.isFinite(Date.parse(value));
      case '$primitive:u16': case '$primitive:u32': case '$primitive:u64':
        return typeof value === 'number' && Number.isSafeInteger(value) && value >= 0;
      default: throw new Error('Unhandled golden field type ' + ref);
    }
  }
  it.each(['pull-attempt', 'refresh-observation'] as const)('checks required fields, nullability and closed enums of %s', (kind) => {
    const record: Record<string, unknown> = { ...readGolden(kind === 'pull-attempt' ? 'open-pull-attempt-v1.json' : 'open-refresh-observation-v1.json') };
    const schemaId = 'bcsp.open.' + kind + '.v1';
    const valid = (value: unknown) => accepts('$schema:' + schemaId, value);
    expect(valid(record)).toBe(true);
    function checkFields(nodeId: string, object: Record<string, unknown>) {
      for (const field of schemas.get(nodeId)!.fields) {
        const { [field.name]: original, ...without } = object;
        if (field.required) expect(accepts('$schema:' + nodeId, without), field.name).toBe(false);
        expect(accepts(field.typeRef, null), field.name).toBe(field.typeRef.startsWith('$optional:'));
        const ref = field.typeRef.replace('$optional:', '');
        if (!ref.startsWith('$schema:')) continue;
        const sub = schemas.get(ref.slice(8))!;
        if (sub.enumValues) expect(accepts(ref, 'FUTURE_ENUM'), field.name).toBe(false);
        else if (original && typeof original === 'object') checkFields(sub.id, original as Record<string, unknown>);
      }
    }
    checkFields(schemaId, record);
    expect(valid({ ...record, http: { ...(record.http as object), statusCode: 99 } })).toBe(false);
    expect(valid({ ...record, counts: { ...(record.counts as object), catalogSections: -1 } })).toBe(false);
    expect(valid({ ...record, classification: 'FAILED' })).toBe(kind === 'pull-attempt');
  });
});
