//! Capacity and discovery checks for the public prepared registry. The route
//! and publication barrier tests in mod.rs run as part of product_routes.
#[path = "../support/term_window_fixture.rs"]
mod term_window_fixture;

use bcsp_application::{
    FixedRefreshPolicyProvider, OpenRuntimeSnapshotRegistry, PreparedServingRegistry,
    PreparedServingSnapshot, RefreshPolicy, SharedProductStorage, SharedRuntimeContext,
    rebuild_prepared_serving_from_access,
};
use bcsp_catalog::to_catalog_discovery_response_v1;
use bcsp_contracts::{ServiceRuntimeV1, TermCampusKey};
use bcsp_open::{GeneralOpenInterval, OpenCounterAudience};
use bcsp_operational_storage::OperationalStorage;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use term_window_fixture::*;

fn public_snapshot(
    storage: &SharedProductStorage,
    registry: &PreparedServingRegistry,
) -> Arc<PreparedServingSnapshot> {
    let runtime = SharedRuntimeContext::new(
        OpenCounterAudience::Public,
        fixture_now as fn() -> time::OffsetDateTime,
        FixedRefreshPolicyProvider::new(
            RefreshPolicy::try_new(Duration::from_secs(600), GeneralOpenInterval::public())
                .unwrap(),
        ),
    );
    rebuild_prepared_serving_from_access(
        storage,
        &runtime,
        &OpenRuntimeSnapshotRegistry::default(),
        ServiceRuntimeV1::Public,
        registry,
    )
    .unwrap()
}

#[test]
fn public_residency_charges_one_byte_per_added_ascii_note_byte() {
    let measure = |notes| {
        let mut db = OperationalStorage::open_in_memory().unwrap();
        let keys = seed_full_window(&mut db, fixture_now(), &nine_target_terms()[..1], notes);
        let registry = PreparedServingRegistry::for_runtime(ServiceRuntimeV1::Public);
        let snapshot = public_snapshot(&Arc::new(Mutex::new(db)), &registry);
        assert!(keys.iter().all(|k| snapshot.is_resident(k)));
        registry
            .residency_metrics()
            .unwrap()
            .resident_estimated_bytes
    };
    let notes = 65_537;
    assert_eq!(measure(notes) - measure(0), 3 * notes as u64);
}

fn assert_discovery(
    db: &mut OperationalStorage,
    keys: &[TermCampusKey],
    snapshot: &PreparedServingSnapshot,
) {
    let selector = db.published_discovery_snapshot().unwrap();
    let catalogs = keys
        .iter()
        .map(|k| db.published_catalog_snapshot(k).unwrap().unwrap())
        .collect::<Vec<_>>();
    let full = to_catalog_discovery_response_v1(&selector, &catalogs, fixture_now()).unwrap();
    assert_eq!(snapshot.discovery(), &full);
}

#[test]
fn per_target_discovery_matches_full_projection_on_startup_and_replacement() {
    let mut db = OperationalStorage::open_in_memory().unwrap();
    let keys = seed_full_window(&mut db, fixture_now(), &nine_target_terms()[..2], 0);
    let storage = Arc::new(Mutex::new(db));
    let registry = PreparedServingRegistry::for_runtime(ServiceRuntimeV1::Public);
    let before = public_snapshot(&storage, &registry);
    {
        let mut db = storage.lock().unwrap();
        assert_discovery(&mut db, &keys, &before);
        publish_target_catalog(&mut db, fixture_now(), &keys[1], 4097, &[]);
        publish_target_open_lkg(&mut db, fixture_now(), &keys[1], None);
    }
    let after = public_snapshot(&storage, &registry);
    assert_discovery(&mut storage.lock().unwrap(), &keys, &after);
    for (i, (old, new)) in before
        .catalogs(&keys)
        .unwrap()
        .into_iter()
        .zip(after.catalogs(&keys).unwrap())
        .enumerate()
    {
        assert_eq!(std::ptr::eq(old, new), i != 1);
    }
}
