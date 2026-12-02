import { ACTIVE_QUERY_CONTRACT_VERSION, PRODUCT_PROTOCOL_VERSION } from './contracts/common';
import type { FilterFieldSchemaV1, FilterSchemaV1 } from './contracts/query';

const CANONICAL_V4_UUID =
  /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/u;

export type ProductBootstrapFailureReason =
  | 'BOOTSTRAP_UNAVAILABLE'
  | 'BOOTSTRAP_INVALID'
  | 'BOOTSTRAP_REQUEST_FAILED'
  | 'RUNTIME_FAILED';

const fieldDefinitions = [
  { stableId: 'FLT-C01', requestField: 'term', valueKind: 'TERM_ID', neutral: 'REQUIRED',
    canonicalNeutral: {'kind': 'REQUIRED'}, queryEncoding: 'EXACT_ONE',
    normalization: ['CANONICAL_IDENTITY'], validation: ['REQUIRED', 'DYNAMIC_DICTIONARY'] },
  { stableId: 'FLT-C02', requestField: 'campuses', valueKind: 'CAMPUS_CODE_SET', neutral: 'EMPTY_SET',
    canonicalNeutral: {'kind': 'JSON', 'value': []}, queryEncoding: 'EXACT_ANY',
    normalization: ['CANONICAL_IDENTITY', 'SORT_DEDUPLICATE'], validation: ['DYNAMIC_DICTIONARY'] },
  { stableId: 'FLT-C03', requestField: 'subjects', valueKind: 'SUBJECT_CODE_SET', neutral: 'EMPTY_SET',
    canonicalNeutral: {'kind': 'JSON', 'value': []}, queryEncoding: 'EXACT_ANY',
    normalization: ['CANONICAL_IDENTITY', 'SORT_DEDUPLICATE'], validation: ['DYNAMIC_DICTIONARY'] },
  { stableId: 'FLT-C04', requestField: 'keywords', valueKind: 'KEYWORD_SET', neutral: 'EMPTY_SET',
    canonicalNeutral: {'kind': 'JSON', 'value': []}, queryEncoding: 'KEYWORD_TOKEN_AND_EXACT_IDENTIFIER_PRIORITY',
    normalization: ['TRIM_AND_COLLAPSE_WHITESPACE', 'SORT_DEDUPLICATE', 'TOKEN_AND'], validation: ['DYNAMIC_DICTIONARY', 'NONEMPTY_WHEN_ACTIVE', 'MAX32_TEXT_TOKENS', 'MAX128_TOKEN_BYTES', 'TOKEN_CONTAINS_ALPHANUMERIC'] },
  { stableId: 'FLT-C05', requestField: 'courseNumberBands', valueKind: 'COURSE_NUMBER_BAND', neutral: 'EMPTY_SET',
    canonicalNeutral: {'kind': 'JSON', 'value': []}, queryEncoding: 'EXACT_ANY',
    normalization: ['SORT_DEDUPLICATE'], validation: ['NONNEGATIVE_HUNDRED_BAND'] },
  { stableId: 'FLT-C06', requestField: 'levels', valueKind: 'LEVEL_SET', neutral: 'EMPTY_SET',
    canonicalNeutral: {'kind': 'JSON', 'value': []}, queryEncoding: 'EXACT_ANY',
    normalization: ['TRIM', 'ASCII_UPPERCASE', 'SORT_DEDUPLICATE'], validation: ['DYNAMIC_DICTIONARY'] },
  { stableId: 'FLT-C07', requestField: 'credits', valueKind: 'CREDIT_RANGE', neutral: 'UNBOUNDED_RANGE',
    canonicalNeutral: {'kind': 'JSON', 'value': null}, queryEncoding: 'INCLUSIVE_RANGE',
    normalization: ['CREDIT_HUNDREDTHS'], validation: ['ORDERED_INCLUSIVE_RANGE'] },
  { stableId: 'FLT-C08', requestField: 'core', valueKind: 'CORE_CODE_SET', neutral: 'EMPTY_SET',
    canonicalNeutral: {'kind': 'JSON', 'value': {'codes': [], 'mode': 'ANY'}}, queryEncoding: 'EXPLICIT_ANY_ALL',
    normalization: ['TRIM', 'ASCII_UPPERCASE', 'SORT_DEDUPLICATE'], validation: ['DYNAMIC_DICTIONARY'] },
  { stableId: 'FLT-C09', requestField: 'prerequisite', valueKind: 'PREREQUISITE_PRESENCE', neutral: 'ANY',
    canonicalNeutral: {'kind': 'JSON', 'value': 'ANY'}, queryEncoding: 'TERNARY_PRESENCE',
    normalization: [], validation: [] },
  { stableId: 'FLT-S01', requestField: 'sectionIndexes', valueKind: 'SECTION_INDEX_SET', neutral: 'EMPTY_SET',
    canonicalNeutral: {'kind': 'JSON', 'value': []}, queryEncoding: 'SAME_SECTION_EXACT_ANY',
    normalization: ['CANONICAL_IDENTITY', 'SORT_DEDUPLICATE'], validation: ['SECTION_INDEX_IDENTITY'] },
  { stableId: 'FLT-S03', requestField: 'openStatuses', valueKind: 'OPEN_STATUS_SET', neutral: 'EMPTY_SET',
    canonicalNeutral: {'kind': 'JSON', 'value': []}, queryEncoding: 'SAME_SECTION_EXACT_ANY',
    normalization: ['SORT_DEDUPLICATE'], validation: [] },
  { stableId: 'FLT-S04a', requestField: 'modalities', valueKind: 'MODALITY_SET', neutral: 'EMPTY_SET',
    canonicalNeutral: {'kind': 'JSON', 'value': []}, queryEncoding: 'SAME_SECTION_EXACT_ANY',
    normalization: ['SORT_DEDUPLICATE'], validation: [] },
  { stableId: 'FLT-S04b', requestField: 'synchronicities', valueKind: 'SYNCHRONICITY_SET', neutral: 'EMPTY_SET',
    canonicalNeutral: {'kind': 'JSON', 'value': []}, queryEncoding: 'SAME_SECTION_EXACT_ANY',
    normalization: ['SORT_DEDUPLICATE'], validation: [] },
  { stableId: 'FLT-S05', requestField: 'instructors', valueKind: 'INSTRUCTOR_NAME_SET', neutral: 'EMPTY_SET',
    canonicalNeutral: {'kind': 'JSON', 'value': []}, queryEncoding: 'SAME_SECTION_EXACT_ANY',
    normalization: ['TRIM_AND_COLLAPSE_WHITESPACE', 'SORT_DEDUPLICATE'], validation: ['DYNAMIC_DICTIONARY'] },
  { stableId: 'FLT-S06', requestField: 'availability', valueKind: 'AVAILABILITY_WINDOWS', neutral: 'EMPTY_WINDOWS',
    canonicalNeutral: {'kind': 'JSON', 'value': []}, queryEncoding: 'SAME_SECTION_AVAILABILITY_ALL',
    normalization: ['MINUTE_OF_DAY', 'SORT_DEDUPLICATE'], validation: ['ORDERED_MINUTE_INTERVAL'] },
  { stableId: 'FLT-S07', requestField: 'meetingLocations', valueKind: 'MEETING_LOCATION_SET', neutral: 'EMPTY_COMPOSITE',
    canonicalNeutral: {'kind': 'JSON', 'value': {'locations': [], 'mode': 'ANY_MEETING'}}, queryEncoding: 'EXPLICIT_ANY_ALL',
    normalization: ['TRIM', 'ASCII_UPPERCASE', 'SORT_DEDUPLICATE'], validation: ['DYNAMIC_DICTIONARY'] },
  { stableId: 'FLT-S09', requestField: 'examCodes', valueKind: 'EXAM_CODE_SET', neutral: 'EMPTY_SET',
    canonicalNeutral: {'kind': 'JSON', 'value': []}, queryEncoding: 'SAME_SECTION_EXACT_ANY',
    normalization: ['TRIM', 'ASCII_UPPERCASE', 'SORT_DEDUPLICATE'], validation: ['DYNAMIC_DICTIONARY'] },
  { stableId: 'FLT-S10', requestField: 'permission', valueKind: 'PERMISSION_REQUIREMENT', neutral: 'ANY',
    canonicalNeutral: {'kind': 'JSON', 'value': 'ANY'}, queryEncoding: 'TERNARY_PRESENCE',
    normalization: [], validation: [] },
] as const satisfies readonly Omit<FilterFieldSchemaV1, 'default' | 'chipOrder' | 'scope' | 'i18nKey'>[];

function equalJson(left: unknown, right: unknown): boolean {
  if (left === right) return true;
  if (Array.isArray(right)) return Array.isArray(left) && left.length === right.length
    && right.every((value, index) => equalJson(left[index], value));
  if (!isRecord(left) || !isRecord(right)) return false;
  return Object.keys(left).length === Object.keys(right).length
    && Object.entries(right).every(([key, value]) => Object.hasOwn(left, key) && equalJson(left[key], value));
}

function validEmbeddedSchema(value: unknown): value is FilterSchemaV1 {
  if (!isRecord(value) || Object.keys(value).length !== 2 || value.contractVersion !== ACTIVE_QUERY_CONTRACT_VERSION
    || !Array.isArray(value.fields) || value.fields.length !== fieldDefinitions.length) return false;
  return value.fields.every((field: unknown, index) => {
    const expected = fieldDefinitions[index]!;
    return equalJson(field, {
      ...expected,
      default: expected.neutral,
      chipOrder: index,
      scope: expected.stableId.startsWith('FLT-C') ? 'COURSE' : 'SECTION',
      i18nKey: 'filter.' + expected.stableId.toLowerCase(),
    });
  });
}

export interface ProductSessionBootstrap {
  readonly filterSchema?: FilterSchemaV1;
  readonly sessionNonce: string;
}

export class ProductBootstrapError extends Error {
  readonly reason: ProductBootstrapFailureReason;

  constructor(reason: ProductBootstrapFailureReason) {
    super(reason);
    this.name = 'ProductBootstrapError';
    this.reason = reason;
  }
}

export function parseProductSessionBootstrap(value: unknown): ProductSessionBootstrap {
  if (
    !isRecord(value)
    || Object.keys(value).length !== 2
    || value.protocolVersion !== PRODUCT_PROTOCOL_VERSION
    || !Object.hasOwn(value, 'data')
    || !isRecord(value.data)
    || !Object.hasOwn(value.data, 'sessionNonce')
    || typeof value.data.sessionNonce !== 'string'
    || !CANONICAL_V4_UUID.test(value.data.sessionNonce)
  ) {
    throw new ProductBootstrapError('BOOTSTRAP_INVALID');
  }
  return {
    sessionNonce: value.data.sessionNonce,
    ...(validEmbeddedSchema(value.data.filterSchema) ? { filterSchema: value.data.filterSchema } : {}),
  };
}

export function readEmbeddedProductBootstrap(source: Document): unknown {
  const elements = source.querySelectorAll('[id="bcsp-bootstrap"]');
  if (elements.length !== 1) {
    throw new ProductBootstrapError('BOOTSTRAP_UNAVAILABLE');
  }
  const element = elements.item(0);
  if (
    element.tagName !== 'SCRIPT'
    || element.getAttribute('type') !== 'application/json'
    || element.textContent === null
    || element.textContent.trim().length === 0
  ) {
    throw new ProductBootstrapError('BOOTSTRAP_INVALID');
  }
  try {
    return JSON.parse(element.textContent) as unknown;
  } catch {
    throw new ProductBootstrapError('BOOTSTRAP_INVALID');
  }
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}
