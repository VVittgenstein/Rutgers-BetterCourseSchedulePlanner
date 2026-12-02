import type { CatalogDiscoveryResponseV1 } from '../../src/ui/shared/product/contracts/catalog';
import type { CourseGroupKey, CourseVariantKey, MatchExplanation, SectionKey, WsClientEnvelope, WsServerEnvelope } from '../../src/ui/shared/product/contracts/common';
import type { OpenObservationV1, OpenPullAttemptV1, OpenRefreshObservationV1, OpenRefreshStatusV1 } from '../../src/ui/shared/product/contracts/open';
import type { CourseQueryRequestV1, CourseQueryResponseV1, FilterSchemaV1 } from '../../src/ui/shared/product/contracts/query';
import type { ServiceStatusV2 } from '../../src/ui/shared/product/contracts/service';
import type { WatchClientCommandV1, WatchServerEventV1 } from '../../src/ui/shared/product/contracts/watch';

interface IdentityExample { readonly kind: 'START'; readonly sectionKeys: readonly SectionKey[] }
interface ManifestField { readonly name: string; readonly typeRef: string; readonly required: boolean }
interface Manifest {
  readonly schemaVersion: number;
  readonly apiProtocolVersion: number;
  readonly wsProtocolVersion: number;
  readonly schemas: readonly {
    readonly id: string;
    readonly direction: string;
    readonly unknownFields: string;
    readonly fields: readonly ManifestField[];
    readonly discriminator?: string;
    readonly variants?: readonly { readonly tagValue: string; readonly fields: readonly ManifestField[] }[];
    readonly enumValues?: readonly string[];
  }[];
  readonly scalarConstraints: readonly {
    readonly id: string; readonly wireType: string; readonly semantic: string; readonly pattern?: string; readonly exactBytes?: number; readonly maxBytes?: number;
  }[];
}

export interface ProductGoldens {
  readonly 'filter-schema-v1.json': FilterSchemaV1;
  readonly 'course-query-request-v1.json': CourseQueryRequestV1;
  readonly 'course-query-response-v1.json': CourseQueryResponseV1;
  readonly 'catalog-discovery-v1.json': CatalogDiscoveryResponseV1;
  readonly 'open-refresh-status-v1.json': OpenRefreshStatusV1;
  readonly 'open-observation-v1.json': OpenObservationV1;
  readonly 'watch-client-start-v1.json': WatchClientCommandV1;
  readonly 'watch-server-start-result-v1.json': WatchServerEventV1;
  readonly 'service-status-v2.json': ServiceStatusV2;
  readonly 'section-key-v1.json': SectionKey;
  readonly 'identity-payload-v1.json': { readonly sectionKey: SectionKey; readonly courseGroupKey: CourseGroupKey; readonly courseVariantKey: CourseVariantKey };
  readonly 'match-explanation-v1.json': MatchExplanation;
  readonly 'open-pull-attempt-v1.json': OpenPullAttemptV1;
  readonly 'open-refresh-observation-v1.json': OpenRefreshObservationV1;
  readonly 'ws-client-envelope-v1.json': WsClientEnvelope<IdentityExample>;
  readonly 'ws-server-envelope-v1.json': WsServerEnvelope<IdentityExample>;
  readonly 'contract-manifest-v1.json': Manifest;
}
