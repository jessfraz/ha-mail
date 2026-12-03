mod support;
use ha_mail::{
    models::{Environment, ListQuery, MailItem, OperationState},
    stable::Stable,
    store::Store,
    sync::{sweep, worker},
};
use support::{Fixture, item};

#[tokio::test]
async fn automatic_sync_waits_for_a_location_then_repeats_without_a_manual_request() {
    use std::time::Duration;

    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(
        &directory.path().join("mail.sqlite3"),
        Environment::Sandbox,
        None,
    )
    .await
    .unwrap();
    let fixture = Fixture::new(vec![item("mail-a", "location-a", Some("processing"))]);
    let stable = Stable::with_origin("fixture-key", &fixture.origin).unwrap();
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(worker(store.clone(), stable, 300, stopped));

    tokio::time::sleep(Duration::from_millis(2200)).await;
    assert!(fixture.requests.lock().unwrap().is_empty());
    store
        .bind(Environment::Sandbox, "location-a")
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(4), async {
        while !store.sync_status().await.unwrap().initial_sync_complete {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(store.summary().await.unwrap().total, 1);
    assert_eq!(fixture.requests.lock().unwrap().len(), 2);
    let first_success = store.sync_status().await.unwrap().last_success_at;

    *fixture.items.lock().unwrap() = vec![
        item("mail-a", "location-a", Some("completed")),
        item("mail-b", "location-a", None),
    ];

    // Advance only while no provider request is in flight. Real HTTP/SQLite
    // work resumes on the ordinary clock, so fixture I/O cannot lose a race
    // against an automatically advanced request timeout.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(16)).await;
    tokio::time::resume();
    tokio::time::timeout(Duration::from_secs(4), async {
        while store.summary().await.unwrap().ready_scans != 1 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("pending scan was not discovered before the next full poll");
    assert_eq!(
        store.sync_status().await.unwrap().last_success_at,
        first_success
    );
    assert_eq!(store.summary().await.unwrap().total, 1);
    {
        let requests = fixture.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests.last().unwrap().contains("id=mail-a"));
    }

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(290)).await;
    tokio::time::resume();
    tokio::time::timeout(Duration::from_secs(4), async {
        while store.summary().await.unwrap().total != 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(fixture.requests.lock().unwrap().len(), 5);
    assert_eq!(store.summary().await.unwrap().total, 2);
    assert_eq!(store.summary().await.unwrap().ready_scans, 1);
    assert_eq!(
        store.binding().await.unwrap().unwrap().location_id,
        "location-a"
    );
    assert!(
        fixture
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|request| request.starts_with("GET ")
                && request.contains("locationId=location-a"))
    );
    stop.send(true).unwrap();
    task.await.unwrap().unwrap();
    store.close().await.unwrap();
}

#[tokio::test]
async fn provider_sqlite_restart_and_late_scan_updates_preserve_binding_and_events() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("mail.sqlite3");
    let fixture = Fixture::new(vec![item("mail-a", "location-a", None)]);
    let stable = Stable::with_origin("fixture-key", &fixture.origin).unwrap();
    let store = Store::open(&path, Environment::Sandbox, Some("location-a"))
        .await
        .unwrap();
    sweep(&store, &stable).await.unwrap();
    assert_eq!(store.summary().await.unwrap().unread, 1);
    assert!(store.sync_status().await.unwrap().initial_sync_complete);
    assert!(
        store.events(0, None).await.unwrap().items.is_empty(),
        "initial mail must not replay old notifications"
    );
    let first = store.item("mail-a").await.unwrap();
    let binding = store.binding().await.unwrap().unwrap();
    fixture.items.lock().unwrap()[0] = item("mail-a", "location-a", Some("completed"));
    sweep(&store, &stable).await.unwrap();
    let second = store.item("mail-a").await.unwrap();
    assert_eq!(second.first_seen_at, first.first_seen_at);
    assert_eq!(second.revision, first.revision + 1);
    assert_eq!(
        store.events(0, None).await.unwrap().items[0].kind,
        ha_mail::models::EventKind::ScanReady
    );
    sweep(&store, &stable).await.unwrap();
    let latest = store.item("mail-a").await.unwrap();
    // A repeated observation can advance the timestamp while the item stays unchanged.
    assert_eq!(
        latest,
        MailItem {
            observed_at: latest.observed_at,
            ..second
        }
    );
    assert_eq!(store.events(0, None).await.unwrap().items.len(), 1);
    store.close().await.unwrap();
    let reopened = Store::open(&path, Environment::Sandbox, Some("location-a"))
        .await
        .unwrap();
    assert_eq!(reopened.binding().await.unwrap().unwrap(), binding);
    assert_eq!(reopened.item("mail-a").await.unwrap(), latest);
    reopened.close().await.unwrap();
    assert!(
        Store::open(&path, Environment::Sandbox, Some("location-b"))
            .await
            .is_err()
    );
    assert!(
        Store::open(&path, Environment::Production, Some("location-a"))
            .await
            .is_err()
    );
    for request in fixture.requests.lock().unwrap().iter() {
        assert!(request.starts_with("GET "));
        assert!(request.contains("x-api-key: fixture-key"));
        if request.starts_with("GET /v1/mail-items?") {
            assert!(request.contains("locationId=location-a"));
            assert!(request.contains("archived="));
        }
    }
}

#[tokio::test]
async fn foreign_location_page_is_rejected_before_any_persistence() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(
        &directory.path().join("mail.sqlite3"),
        Environment::Sandbox,
        Some("location-a"),
    )
    .await
    .unwrap();
    let fixture = Fixture::new(vec![
        item("mail-a", "location-a", None),
        item("mail-b", "location-b", None),
    ]);
    let error = sweep(
        &store,
        &Stable::with_origin("fixture-key", &fixture.origin).unwrap(),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, "provider_location_mismatch");
    assert_eq!(store.summary().await.unwrap().total, 0);
    assert!(!store.sync_status().await.unwrap().initial_sync_complete);
}

#[tokio::test]
async fn failure_preserves_previous_data_and_rate_limit_hint() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(
        &directory.path().join("mail.sqlite3"),
        Environment::Sandbox,
        Some("location-a"),
    )
    .await
    .unwrap();
    let fixture = Fixture::new(vec![item("mail-a", "location-a", None)]);
    let stable = Stable::with_origin("fixture-key", &fixture.origin).unwrap();
    sweep(&store, &stable).await.unwrap();
    *fixture.fault.lock().unwrap() = Some((429, "private upstream text".into()));
    let error = sweep(&store, &stable).await.unwrap_err();
    assert_eq!(error.code, "provider_rate_limited");
    assert_eq!(error.retry_after, Some(1800));
    store.failed(error.code).await.unwrap();
    assert_eq!(store.summary().await.unwrap().total, 1);
    assert_eq!(
        store.sync_status().await.unwrap().error_code.as_deref(),
        Some("provider_rate_limited")
    );
}

#[tokio::test]
async fn manual_sync_waits_for_provider_retry_after_but_bypasses_normal_poll_delay() {
    use std::time::Duration;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(
        &directory.path().join("mail.sqlite3"),
        Environment::Sandbox,
        Some("location-a"),
    )
    .await
    .unwrap();
    let fixture = Fixture::new(vec![item("mail-a", "location-a", None)]);
    *fixture.fault.lock().unwrap() = Some((429, "{}".into()));
    *fixture.retry_after.lock().unwrap() = 60;
    let stable = Stable::with_origin("fixture-key", &fixture.origin).unwrap();
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(worker(store.clone(), stable, 3600, stopped));
    tokio::time::timeout(Duration::from_secs(5), async {
        while store.sync_status().await.unwrap().error_code.is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let operation = store.enqueue("manual-after-429").await.unwrap();
    *fixture.fault.lock().unwrap() = None;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let requests_during_backoff = fixture.requests.lock().unwrap().len();
    let queued_state = store.operation(operation.id).await.unwrap().state;
    if requests_during_backoff != 1 || queued_state != OperationState::Queued {
        stop.send(true).unwrap();
        task.await.unwrap().unwrap();
        panic!(
            "queued manual sync bypassed Retry-After: {requests_during_backoff} requests, {queued_state:?}"
        );
    }
    tokio::time::timeout(Duration::from_secs(62), async {
        while store.operation(operation.id).await.unwrap().state != OperationState::Completed {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(fixture.requests.lock().unwrap().len(), 3);
    {
        let times = fixture.request_times.lock().unwrap();
        assert!(times[1].duration_since(times[0]) >= Duration::from_secs(60));
    }
    assert!(store.sync_status().await.unwrap().initial_sync_complete);
    let next = store.enqueue("manual-after-success").await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while store.operation(next.id).await.unwrap().state != OperationState::Completed {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(fixture.requests.lock().unwrap().len(), 5);
    stop.send(true).unwrap();
    task.await.unwrap().unwrap();
    store.close().await.unwrap();
}

#[tokio::test]
async fn keyset_pages_filters_and_same_idempotency_key_survive_restart() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("mail.sqlite3");
    let store = Store::open(&path, Environment::Sandbox, Some("location-a"))
        .await
        .unwrap();
    let nodes = [
        item("mail-c", "location-a", None),
        item("mail-b", "location-a", Some("processing")),
        item("mail-a", "location-a", Some("completed")),
    ];
    let snapshots = nodes
        .iter()
        .map(|n| n.snapshot(100).unwrap())
        .collect::<Vec<_>>();
    store
        .ingest_page("location-a", &snapshots, true, None, true)
        .await
        .unwrap();
    let page = store
        .list(&ListQuery {
            limit: Some(2),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        page.items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(),
        vec!["mail-c", "mail-b"]
    );
    let last = store
        .list(&ListQuery {
            page_token: page.next_page_token,
            limit: Some(2),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(last.items[0].id, "mail-a");
    assert!(last.next_page_token.is_none());
    assert_eq!(
        store
            .list(&ListQuery {
                status: Some("processing".into()),
                query: Some("example".into()),
                ..Default::default()
            })
            .await
            .unwrap()
            .items
            .len(),
        1
    );
    assert!(
        store
            .list(&ListQuery {
                limit: Some(0),
                ..Default::default()
            })
            .await
            .is_err()
    );
    let operation = store.enqueue("one-request").await.unwrap();
    assert_eq!(store.enqueue("one-request").await.unwrap().id, operation.id);
    assert!(store.enqueue("another-request").await.is_err());
    let claimed = store.claim().await.unwrap().unwrap();
    assert_eq!(claimed.state, ha_mail::models::OperationState::Running);
    store.close().await.unwrap();
    let store = Store::open(&path, Environment::Sandbox, None)
        .await
        .unwrap();
    assert_eq!(store.claim().await.unwrap().unwrap().id, operation.id);
    store.finish(operation.id, None).await.unwrap();
    assert_eq!(
        store.enqueue("one-request").await.unwrap().state,
        ha_mail::models::OperationState::Completed
    );
}

#[tokio::test]
async fn cold_backup_restores_records_binding_and_page_checkpoint() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("mail.sqlite3");
    let store = Store::open(&path, Environment::Sandbox, Some("location-a"))
        .await
        .unwrap();
    let item = item("mail-a", "location-a", Some("completed"))
        .snapshot(100)
        .unwrap();
    store
        .ingest_page(
            "location-a",
            std::slice::from_ref(&item),
            false,
            Some("page-two"),
            false,
        )
        .await
        .unwrap();
    let binding = store.binding().await.unwrap();
    store.close().await.unwrap();
    let backup = directory.path().join("restored.sqlite3");
    std::fs::copy(&path, &backup).unwrap();
    let restored = Store::open(&backup, Environment::Sandbox, None)
        .await
        .unwrap();
    assert_eq!(restored.binding().await.unwrap(), binding);
    assert_eq!(restored.item("mail-a").await.unwrap(), item);
    assert_eq!(
        restored.checkpoint().await.unwrap(),
        (false, Some("page-two".into()))
    );
}

#[tokio::test]
async fn pagination_cycle_and_null_scan_are_handled_without_guessing_state() {
    let body = r#"{"id":"mail-a","from":"Example","location":{"id":"location-a","address":{"line1":"Example","line2":null,"city":"Example","state":"EX","postalCode":"00000"}},"scanDetails":null,"imageUrl":null,"clearAt":null,"newProviderField":"additive"}"#;
    let item: ha_mail::stable::ProviderItem = serde_json::from_str(body).unwrap();
    let snapshot = item.snapshot(100).unwrap();
    assert_eq!(snapshot.scan_status, "none");
    assert!(!snapshot.has_pdf);
    assert!(snapshot.clear_at.is_none());
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(
        &directory.path().join("mail.sqlite3"),
        Environment::Sandbox,
        Some("location-a"),
    )
    .await
    .unwrap();
    let fixture = Fixture::new(vec![]);
    *fixture.fault.lock().unwrap() = Some((
        200,
        serde_json::to_string(&support::connection::<ha_mail::stable::ProviderItem>(
            vec![],
            Some("cycle"),
        ))
        .unwrap(),
    ));
    assert_eq!(
        sweep(
            &store,
            &Stable::with_origin("fixture-key", &fixture.origin).unwrap()
        )
        .await
        .unwrap_err()
        .code,
        "repeated_provider_cursor"
    );
}

#[tokio::test]
async fn one_process_owns_database_and_clean_shutdown_releases_it() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("mail.sqlite3");
    let store = Store::open(&path, Environment::Sandbox, Some("location-a"))
        .await
        .unwrap();
    assert!(
        Store::open(&path, Environment::Sandbox, Some("location-a"))
            .await
            .is_err()
    );
    store.close().await.unwrap();
    let restarted = Store::open(&path, Environment::Sandbox, Some("location-a"))
        .await
        .unwrap();
    restarted.close().await.unwrap();
}

#[tokio::test]
async fn archived_mail_keeps_its_deadline_until_provider_confirms_shredding() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(
        &directory.path().join("mail.sqlite3"),
        Environment::Sandbox,
        Some("location-a"),
    )
    .await
    .unwrap();
    let mut source = item("mail-a", "location-a", Some("completed"));
    source.archived_at = Some("2026-01-01T12:00:00Z".into());
    source.clear_at = Some(
        (time::OffsetDateTime::now_utc() + std::time::Duration::from_secs(172800))
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap(),
    );
    let first = source.snapshot(100).unwrap();
    store
        .ingest_page("location-a", &[first], true, None, true)
        .await
        .unwrap();
    assert_eq!(store.summary().await.unwrap().total, 0);
    assert_eq!(store.summary().await.unwrap().storage_due, 1);
    source.shred_details = Some(ha_mail::stable::StatusDetail {
        status: "completed".into(),
    });
    store
        .ingest_page(
            "location-a",
            &[source.snapshot(101).unwrap()],
            true,
            None,
            true,
        )
        .await
        .unwrap();
    assert_eq!(store.summary().await.unwrap().storage_due, 0);
    assert_eq!(
        store.item("mail-a").await.unwrap().shred_status.as_deref(),
        Some("completed")
    );
}

#[tokio::test]
async fn provider_timestamps_preserve_validation_epoch_sorting_and_original_strings() {
    // These are the existing provider contract, including its permissive leap
    // seconds and Unicode minus offsets, not a broader ISO 8601 grammar.
    let accepted: [(&str, i64); 16] = [
        ("1969-12-31T23:59:59.999999999Z", -1),
        ("1970-01-01T00:00:00Z", 0),
        ("1970-01-01 00:00:00z", 0),
        ("1970-01-01t01:00:00.1234+01:00", 0),
        ("1969-12-31T23:00:00.9-01:00", 0),
        ("1970-01-01T00:30:00+00:30", 0),
        ("1969-12-31T23:30:00−00:30", 0),
        ("1970-01-01T23:59:00+23:59", 0),
        ("1969-12-31T00:01:00-23:59", 0),
        ("1969-12-31T23:59:60.5Z", -1),
        ("1970-01-01T00:00:60Z", 59),
        ("1970-01-01T01:00:60.1234+01:00", 59),
        ("2016-12-31T23:59:60Z", 1_483_228_799),
        ("2000-02-29T12:34:56.1234567890123Z", 951_827_696),
        ("0000-01-01T00:00:00+23:59", -62_167_305_540),
        ("9999-12-31T23:59:59-23:59", 253_402_387_139),
    ];
    let rejected = [
        "",
        "2026-01-01",
        "2026-01-01T12:00:00",
        "2026-01-01T12:00:00Z ",
        " 2026-01-01T12:00:00Z",
        "2026-01-01_12:00:00Z",
        "2026-01-01\t12:00:00Z",
        "2026-01-01\n12:00:00Z",
        "2026-01-01é12:00:00Z",
        "2026-01-01T12:00:00.Z",
        "2026-01-01T12:00:00,1Z",
        "2026-01-01T24:00:00Z",
        "2026-01-01T12:60:00Z",
        "2026-01-01T12:00:61Z",
        "2026-02-29T12:00:00Z",
        "1900-02-29T12:00:00Z",
        "2026-04-31T12:00:00Z",
        "2026-00-01T12:00:00Z",
        "2026-01-00T12:00:00Z",
        "2026-01-01T12:00:00+24:00",
        "2026-01-01T12:00:00+00:60",
        "2026-01-01T12:00:00+0100",
        "2026-01-01T12:00:00+01",
        "2026-01-01T12:00:00+01:00:00",
        "2026-01-01T12:00:00UTC",
        "2026-01-01T12:00:00Zjunk",
        "2026-1-01T12:00:00Z",
        "+2026-01-01T12:00:00Z",
        "10000-01-01T12:00:00Z",
        "2026−01-01T12:00:00Z",
    ];
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(
        &directory.path().join("mail.sqlite3"),
        Environment::Sandbox,
        Some("location-a"),
    )
    .await
    .unwrap();
    let fixture = Fixture::new(vec![]);
    let stable = Stable::with_origin("fixture-key", &fixture.origin).unwrap();
    let mut expected = Vec::new();
    for (index, (at, seconds)) in accepted.into_iter().enumerate() {
        let id = format!("timestamp-{index:02}");
        let mut source = item(&id, "location-a", None);
        source.created_at = Some(at.into());
        source.archived_at = Some(at.into());
        source.read_at = Some(at.into());
        source.clear_at = Some(at.into());
        let snapshot = source.snapshot(100).unwrap();
        assert_eq!(snapshot.received_at.as_deref(), Some(at));
        assert_eq!(snapshot.archived_at.as_deref(), Some(at));
        assert_eq!(snapshot.read_at.as_deref(), Some(at));
        assert_eq!(snapshot.clear_at.as_deref(), Some(at));
        source.archived_at = None;
        source.read_at = None;
        *fixture.items.lock().unwrap() = vec![source];
        let before = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        sweep(&store, &stable).await.unwrap();
        let stored = store.item(&id).await.unwrap();
        let after = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert!((before..=after).contains(&u64::try_from(stored.observed_at).unwrap()));
        assert_eq!(stored.first_seen_at, stored.observed_at);
        assert_eq!(stored.received_at.as_deref(), Some(at));
        assert_eq!(stored.clear_at.as_deref(), Some(at));
        expected.push((seconds, id, at));
    }
    expected.sort_by(|a, b| b.cmp(a));
    let mut page_token = None;
    for (index, (seconds, id, at)) in expected.iter().enumerate() {
        let page = store
            .list(&ListQuery {
                limit: Some(1),
                page_token,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(&page.items[0].id, id);
        assert_eq!(page.items[0].received_at.as_deref(), Some(*at));
        let next = (index + 1 < expected.len()).then(|| format!("{seconds}:{id}"));
        assert_eq!(page.next_page_token, next);
        page_token = page.next_page_token;
    }
    for at in rejected {
        for field in 0..4 {
            let mut source = item("invalid-timestamp", "location-a", None);
            let target = match field {
                0 => &mut source.created_at,
                1 => &mut source.archived_at,
                2 => &mut source.read_at,
                _ => &mut source.clear_at,
            };
            *target = Some(at.into());
            *fixture.items.lock().unwrap() = vec![source];
            let error = sweep(&store, &stable)
                .await
                .expect_err(&format!("{at:?}, field {field}"));
            assert_eq!(
                error.code, "invalid_provider_timestamp",
                "{at:?}, field {field}"
            );
            // The real worker resets an interrupted archived sweep on failure.
            store.failed(error.code).await.unwrap();
            assert!(matches!(
                store.item("invalid-timestamp").await,
                Err(ha_mail::error::Error::NotFound)
            ));
        }
    }
    store.close().await.unwrap();
}

#[tokio::test]
async fn timestamp_storage_deadlines_keep_the_three_day_inclusive_boundary() {
    use ha_mail::models::EventKind;
    use time::{OffsetDateTime, format_description::well_known::Rfc3339};

    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(
        &directory.path().join("mail.sqlite3"),
        Environment::Sandbox,
        Some("location-a"),
    )
    .await
    .unwrap();
    // Complete initial ingestion so subsequent due notifications are visible.
    store
        .ingest_page("location-a", &[], true, None, true)
        .await
        .unwrap();
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let mut snapshots = Vec::new();
    for (id, delta) in [("before", -1), ("boundary", 0), ("after", 60)] {
        let mut source = item(id, "location-a", None);
        source.clear_at = Some(
            OffsetDateTime::from_unix_timestamp(now + 259200 + delta)
                .unwrap()
                .format(&Rfc3339)
                .unwrap(),
        );
        snapshots.push(source.snapshot(now).unwrap());
    }
    store
        .ingest_page("location-a", &snapshots, true, None, true)
        .await
        .unwrap();
    assert_eq!(store.summary().await.unwrap().storage_due, 2);
    let mut due = store
        .events(0, None)
        .await
        .unwrap()
        .items
        .into_iter()
        .filter(|event| event.kind == EventKind::StorageDue)
        .map(|event| event.item_id)
        .collect::<Vec<_>>();
    due.sort();
    assert_eq!(due, ["before", "boundary"]);
    // A repeated observation must not replay the same deadline notification.
    store
        .ingest_page("location-a", &snapshots, true, None, true)
        .await
        .unwrap();
    assert_eq!(
        store
            .events(0, None)
            .await
            .unwrap()
            .items
            .into_iter()
            .filter(|event| event.kind == EventKind::StorageDue)
            .count(),
        2
    );
    store.close().await.unwrap();
}

#[test]
fn review_suggestions_require_a_matching_collector_notice_and_a_ready_pdf() {
    use ha_mail::models::{InboxItem, PropertyReview};
    let mut mail = support::item("example", "location-a", Some("completed"))
        .snapshot(100)
        .unwrap();
    mail.sender = "Los Angeles County Treasurer and Tax Collector".into();
    mail.summary = Some("A supplemental property tax bill is enclosed.".into());
    assert_eq!(
        InboxItem::new(mail.clone(), true).property_review,
        Some(PropertyReview::Suggested)
    );
    assert_eq!(InboxItem::new(mail.clone(), false).property_review, None);
    mail.scan_status = "processing".into();
    assert_eq!(InboxItem::new(mail.clone(), true).property_review, None);
    mail.scan_status = "completed".into();
    mail.sender = "Example Insurance".into();
    assert_eq!(
        InboxItem::new(mail.clone(), true).property_review,
        Some(PropertyReview::Available)
    );
    mail.has_pdf = false;
    assert_eq!(InboxItem::new(mail, true).property_review, None);
}

#[tokio::test]
async fn unchanged_pending_scans_back_off_between_full_sweeps() {
    use std::time::Duration;

    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(
        &directory.path().join("mail.sqlite3"),
        Environment::Sandbox,
        Some("location-a"),
    )
    .await
    .unwrap();
    let fixture = Fixture::new(vec![item("waiting", "location-a", Some("processing"))]);
    let stable = Stable::with_origin("fixture-key", &fixture.origin).unwrap();
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(worker(store.clone(), stable, 300, stopped));
    tokio::time::timeout(Duration::from_secs(4), async {
        while !store.sync_status().await.unwrap().initial_sync_complete {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    for expected_requests in [3, 3, 4] {
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(16)).await;
        tokio::time::resume();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(fixture.requests.lock().unwrap().len(), expected_requests);
    }
    stop.send(true).unwrap();
    task.await.unwrap().unwrap();
    store.close().await.unwrap();
}

#[tokio::test]
async fn utility_reviews_follow_completed_scan_revisions_and_survive_restart() {
    use ha_mail::models::UtilityDecision;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("mail.sqlite");
    let store = Store::open(&db, Environment::Sandbox, Some("location-a"))
        .await
        .unwrap();
    let mut historical = support::item("old", "location-a", Some("completed"))
        .snapshot(990)
        .unwrap();
    historical.has_ocr = true;
    store
        .ingest_page("location-a", &[historical.clone()], true, None, true)
        .await
        .unwrap();
    historical.read_at = Some("2026-03-01T12:00:00Z".into());
    store
        .update_pending_items("location-a", &[historical])
        .await
        .unwrap();
    assert!(store.utility_candidates().await.unwrap().is_empty());
    let mut mail = support::item("paper", "location-a", Some("processing"))
        .snapshot(1000)
        .unwrap();
    mail.has_ocr = true;
    store
        .update_pending_items("location-a", &[mail.clone()])
        .await
        .unwrap();
    assert!(store.utility_candidates().await.unwrap().is_empty());
    mail.scan_status = "completed".into();
    store
        .update_pending_items("location-a", &[mail.clone()])
        .await
        .unwrap();
    let pending = store.utility_candidates().await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].item_id.as_str(), "paper");
    let revision = pending[0].revision.get();
    store
        .finish_utility("paper", revision, UtilityDecision::Retry)
        .await
        .unwrap();
    assert!(store.utility_candidates().await.unwrap().is_empty());
    assert!(store.utility_pending("paper", revision).await.unwrap());
    mail.summary = Some("New document".into());
    store
        .update_pending_items("location-a", &[mail.clone()])
        .await
        .unwrap();
    store
        .finish_utility("paper", revision, UtilityDecision::Imported)
        .await
        .unwrap();
    let pending = store.utility_candidates().await.unwrap();
    assert_eq!(pending[0].revision.get(), revision + 1);
    store
        .finish_utility("paper", revision + 1, UtilityDecision::Duplicate)
        .await
        .unwrap();
    store.close().await.unwrap();
    let store = Store::open(&db, Environment::Sandbox, Some("location-a"))
        .await
        .unwrap();
    store
        .update_pending_items("location-a", &[mail.clone()])
        .await
        .unwrap();
    assert!(store.utility_candidates().await.unwrap().is_empty());
    mail.read_at = Some("2026-04-01T12:00:00Z".into());
    store
        .update_pending_items("location-a", &[mail.clone()])
        .await
        .unwrap();
    assert!(store.utility_candidates().await.unwrap().is_empty());
    mail.has_ocr = false;
    store
        .update_pending_items("location-a", &[mail])
        .await
        .unwrap();
    assert!(!store.utility_pending("paper", revision + 1).await.unwrap());
}

#[tokio::test]
async fn preview_warmup_starts_with_newest_active_scan_and_respects_provider_backoff() {
    use std::time::Duration;

    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(
        &directory.path().join("mail.sqlite3"),
        Environment::Sandbox,
        Some("location-a"),
    )
    .await
    .unwrap();
    let older = item("older", "location-a", Some("completed"));
    let mut newest = item("newest", "location-a", Some("completed"));
    newest.created_at = Some("2026-02-01T12:00:00Z".into());
    let mut archived = item("archived", "location-a", Some("completed"));
    archived.created_at = Some("2026-03-01T12:00:00Z".into());
    archived.archived_at = Some("2026-04-01T12:00:00Z".into());
    let fixture = Fixture::new(vec![older, newest, archived]);
    *fixture.retry_after.lock().unwrap() = 60;
    let stable = Stable::with_origin("fixture-key", &fixture.origin).unwrap();
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(worker(store.clone(), stable, 300, stopped));

    tokio::time::timeout(Duration::from_secs(4), async {
        while !store.sync_status().await.unwrap().initial_sync_complete {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    *fixture.fault.lock().unwrap() = Some((429, "{}".into()));
    tokio::time::timeout(Duration::from_secs(5), async {
        while fixture.requests.lock().unwrap().len() < 3 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(fixture.requests.lock().unwrap()[2].starts_with("GET /v1/mail-items/newest "));
    let operation = store.enqueue("after-warm-rate-limit").await.unwrap();
    tokio::time::sleep(Duration::from_millis(2200)).await;
    assert_eq!(fixture.requests.lock().unwrap().len(), 3);
    assert_eq!(
        store.operation(operation.id).await.unwrap().state,
        OperationState::Queued
    );

    *fixture.fault.lock().unwrap() = None;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(61)).await;
    tokio::time::resume();
    tokio::time::timeout(Duration::from_secs(4), async {
        while store.operation(operation.id).await.unwrap().state != OperationState::Completed {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    stop.send(true).unwrap();
    task.await.unwrap().unwrap();
    assert_eq!(fixture.requests.lock().unwrap().len(), 5);
    store.close().await.unwrap();
}

#[tokio::test]
async fn inbox_revision_tracks_older_edits_and_survives_a_restart() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("mail.sqlite3");
    let store = Store::open(&path, Environment::Sandbox, Some("location-a"))
        .await
        .unwrap();
    let empty = store.inbox_snapshot().await.unwrap().revision;
    let mut items = [
        item("old", "location-a", None).snapshot(10).unwrap(),
        item("new", "location-a", None).snapshot(20).unwrap(),
    ];
    store
        .ingest_page("location-a", &items, false, None, true)
        .await
        .unwrap();
    let added = store.inbox_snapshot().await.unwrap().revision;
    assert!(added > empty);
    items[0].observed_at += 1;
    store
        .ingest_page("location-a", &items, false, None, true)
        .await
        .unwrap();
    assert_eq!(added, store.inbox_snapshot().await.unwrap().revision);
    items[0].archived_at = Some("2030-01-01T00:00:00Z".into());
    store
        .ingest_page("location-a", &items, false, None, true)
        .await
        .unwrap();
    let changed = store.inbox_snapshot().await.unwrap().revision;
    assert!(changed > added);
    store.close().await.unwrap();
    let reopened = Store::open(&path, Environment::Sandbox, None)
        .await
        .unwrap();
    assert_eq!(changed, reopened.inbox_snapshot().await.unwrap().revision);
}
