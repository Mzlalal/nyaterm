use super::{apply_and_publish, apply_locally, destination, preview};
use crate::test_support::{TestConfigDir, blocking_test_store};
use nyaterm_core::sync_schema::selection::{CloudSyncCategory, CloudSyncSelection};
use nyaterm_core::{CloudSyncError, CloudSyncSettings, LocalCloudSyncOptions, SavedConnection};
use nyaterm_store::{StoreBlockingClient, StoreConfig, StoreDomain, StoreRuntime};
use serde_json::json;
use uuid::Uuid;

fn setup(
    dir: &TestConfigDir,
    remote: &TestConfigDir,
) -> (
    StoreBlockingClient,
    CloudSyncSettings,
    LocalCloudSyncOptions,
) {
    let (_, store, settings, options) = setup_runtime(dir, remote);
    (store, settings, options)
}

fn setup_runtime(
    dir: &TestConfigDir,
    remote: &TestConfigDir,
) -> (
    StoreRuntime,
    StoreBlockingClient,
    CloudSyncSettings,
    LocalCloudSyncOptions,
) {
    let runtime = StoreRuntime::spawn(StoreConfig {
        config_dir: dir.path().join("config"),
        portable_key_path: None,
    })
    .unwrap();
    let store = runtime.blocking_client();
    let mut selection = CloudSyncSelection::default();
    selection.set(CloudSyncCategory::Credentials, true);
    let settings = CloudSyncSettings {
        enabled: true,
        provider: "local_directory".into(),
        remote_root: "space".into(),
        selection,
        ..Default::default()
    };
    let saved = settings.clone();
    store
        .request_fn(StoreDomain::CloudSync, move |store| {
            store.save_master_password(Some("password"))?;
            store.save_cloud_sync_settings(saved)
        })
        .unwrap();
    let options = LocalCloudSyncOptions {
        config_dir: dir.path().into(),
        portable_key_path: None,
        remote_dir: remote.path().into(),
        remote_root: settings.remote_root.clone(),
        device_id: Uuid::new_v4().to_string(),
        device_name: None,
        app_version: env!("CARGO_PKG_VERSION").into(),
        master_password: "password".into(),
        enabled: true,
    };
    (runtime, store, settings, options)
}

fn sync(
    store: &StoreBlockingClient,
    settings: &CloudSyncSettings,
    options: &LocalCloudSyncOptions,
) {
    let control = Default::default();
    let preview = preview(store, settings, options, &control).unwrap();
    let report = apply_and_publish(store, settings, options, preview, &control).unwrap();
    assert!(report.verified, "{:?}", report.publication_error);
}

#[test]
fn selected_sync_round_trips_basic_and_secret_data_and_retains_disabled_local_edits() {
    let remote = TestConfigDir::new("nyaterm-selected-remote");
    let source_dir = TestConfigDir::new("nyaterm-selected-source");
    let target_dir = TestConfigDir::new("nyaterm-selected-target");
    let (source, settings, options) = setup(&source_dir, &remote);
    let (target, mut target_settings, target_options) = setup(&target_dir, &remote);
    source.request_fn(StoreDomain::CloudSync, |store| {
        let connection: SavedConnection = serde_json::from_value(json!({"id":"server", "name":"Server", "type":"ssh", "host":"example.test", "port":22, "username":"root"}))?;
        store.save_connection(&connection)?;
        store.save_password(serde_json::from_value(json!({"id":"account", "name":"Shared account", "password":"fixture-secret"}))?)?;
        Ok(())
    }).unwrap();
    sync(&source, &settings, &options);
    sync(&target, &target_settings, &target_options);
    let received = target
        .request_fn(StoreDomain::CloudSync, |store| {
            store.get_connection("server")
        })
        .unwrap()
        .unwrap();
    assert_eq!(received.name, "Server");
    let key = destination(&target_settings, &target_options);
    assert!(
        target
            .request_fn(StoreDomain::CloudSync, move |store| Ok(store
                .load_selected_replica(&key, "password")?
                .unwrap()
                .0
                .secret_objects
                .values()
                .any(|object| object.reference.resource.id == "account")))
            .unwrap()
    );
    target_settings
        .selection
        .set(CloudSyncCategory::Connections, false);
    let saved = target_settings.clone();
    target
        .request_fn(StoreDomain::CloudSync, move |store| {
            store.save_cloud_sync_settings(saved)?;
            let mut connection = store.get_connection("server")?.unwrap();
            connection.name = "Offline edit".into();
            store.save_connection(&connection)
        })
        .unwrap();
    sync(&target, &target_settings, &target_options);
    sync(&source, &settings, &options);
    assert_eq!(
        source
            .request_fn(StoreDomain::CloudSync, |store| store
                .get_connection("server"))
            .unwrap()
            .unwrap()
            .name,
        "Server"
    );
    assert_eq!(
        target
            .request_fn(StoreDomain::CloudSync, |store| store
                .get_connection("server"))
            .unwrap()
            .unwrap()
            .name,
        "Offline edit"
    );
}

/// Sends only the toolbar layout and applies it on a second device through encrypted sync.
#[test]
fn selected_sync_round_trips_activity_bar_layout() {
    let remote = TestConfigDir::new("nyaterm-layout-remote");
    let source_dir = TestConfigDir::new("nyaterm-layout-source");
    let target_dir = TestConfigDir::new("nyaterm-layout-target");
    let (source, mut settings, options) = setup(&source_dir, &remote);
    let (target, _, target_options) = setup(&target_dir, &remote);
    settings.selection = CloudSyncSelection::only(CloudSyncCategory::ActivityLayout);
    for store in [&source, &target] {
        let settings = settings.clone();
        store
            .request_fn(StoreDomain::CloudSync, move |store| {
                store.save_cloud_sync_settings(settings)
            })
            .unwrap();
    }
    source
        .request_fn(StoreDomain::CloudSync, |store| {
            let mut summary = store.load_app_settings_summary()?;
            summary.ui_activity_bar_left_top = vec!["securityAuth".into()];
            summary.ui_activity_bar_right_bottom = vec!["fileExplorer".into(), "lock".into()];
            summary.ui_activity_bar_hidden_items = vec!["processManager".into()];
            summary.ui_activity_bar_show_labels = true;
            store.save_ui_layout_settings(&summary)
        })
        .unwrap();
    sync(&source, &settings, &options);
    sync(&target, &settings, &target_options);
    let received = target
        .request_fn(StoreDomain::CloudSync, |store| {
            store.load_app_settings_summary()
        })
        .unwrap();
    assert_eq!(received.ui_activity_bar_left_top, ["securityAuth"]);
    assert_eq!(
        received.ui_activity_bar_right_bottom,
        ["fileExplorer", "lock"]
    );
    assert_eq!(received.ui_activity_bar_hidden_items, ["processManager"]);
    assert!(received.ui_activity_bar_show_labels);
}

#[test]
fn selected_preview_restores_connections_and_layout_without_publishing() {
    use nyaterm_core::cloud_sync::CloudSyncRemote as _;

    let remote = TestConfigDir::new("nyaterm-restore-only-remote");
    let source_dir = TestConfigDir::new("nyaterm-restore-only-source");
    let target_dir = TestConfigDir::new("nyaterm-restore-only-target");
    let (source, mut settings, options) = setup(&source_dir, &remote);
    let (target, _, target_options) = setup(&target_dir, &remote);
    settings
        .selection
        .set(CloudSyncCategory::ActivityLayout, true);
    for store in [&source, &target] {
        let settings = settings.clone();
        store
            .request_fn(StoreDomain::CloudSync, move |store| {
                store.save_cloud_sync_settings(settings)
            })
            .unwrap();
    }
    source
        .request_fn(StoreDomain::CloudSync, |store| {
            store.save_password(serde_json::from_value(
                json!({"id":"account", "name":"Shared account", "password":"fixture-secret"}),
            )?)?;
            let connection = serde_json::from_value(json!({
                "id":"server", "name":"Server", "type":"ssh", "host":"example.test",
                "port":22, "username":"root", "auth":{"mode":"password","account_id":"account"}
            }))?;
            store.save_connection(&connection)?;
            let mut summary = store.load_app_settings_summary()?;
            summary.ui_activity_bar_left_top = vec!["securityAuth".into()];
            store.save_ui_layout_settings(&summary)
        })
        .unwrap();
    sync(&source, &settings, &options);
    let backend = nyaterm_core::LocalDirectoryRemote::new(remote.path());
    let remote_objects = || {
        backend
            .list_files("space/sync")
            .unwrap()
            .into_iter()
            .map(|path| {
                let content = backend.read_if_exists(&path).unwrap().unwrap();
                (path, content)
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let before = remote_objects();
    assert!(!before.is_empty());
    for _ in 0..2 {
        let control = Default::default();
        let plan = preview(&target, &settings, &target_options, &control).unwrap();
        let report = apply_locally(&target, &settings, &target_options, plan, &control).unwrap();
        assert!(report.verified);
        assert!(!report.published);
        assert!(report.deferred.is_empty());
        assert_eq!(remote_objects(), before);
    }
    let (connection, summary) = target
        .request_fn(StoreDomain::CloudSync, |store| {
            Ok((
                store.get_connection("server")?.unwrap(),
                store.load_app_settings_summary()?,
            ))
        })
        .unwrap();
    assert_eq!(
        connection.auth.unwrap().account_id.as_deref(),
        Some("account")
    );
    assert_eq!(summary.ui_activity_bar_left_top, ["securityAuth"]);
}

#[test]
fn all_categories_off_never_constructs_an_invalid_remote_adapter() {
    let dir = TestConfigDir::new("nyaterm-selected-disabled");
    let remote = TestConfigDir::new("nyaterm-selected-disabled-remote");
    let (store, mut settings, options) = setup(&dir, &remote);
    settings.provider = "s3".into();
    for category in CloudSyncCategory::ALL {
        settings.selection.set(category, false);
    }
    assert!(matches!(
        preview(&store, &settings, &options, &Default::default()),
        Err(CloudSyncError::Disabled)
    ));
}

#[test]
fn rotation_can_resume_after_restart_and_preserves_closed_categories() {
    let remote = TestConfigDir::new("nyaterm-selected-rotation-remote");
    let dir = TestConfigDir::new("nyaterm-selected-rotation");
    let (runtime, store, mut settings, options) = setup_runtime(&dir, &remote);
    store
        .request_fn(StoreDomain::CloudSync, |store| {
            store.save_password(serde_json::from_value(
                json!({"id":"account", "name":"Account", "password":"fixture-secret"}),
            )?)?;
            Ok(())
        })
        .unwrap();
    sync(&store, &settings, &options);
    let prepared = preview(&store, &settings, &options, &Default::default()).unwrap();
    let mut target_options = options.clone();
    target_options.remote_root = "space/rotation-fixture".into();
    let target_key = destination(&settings, &target_options);
    let stage = store
        .request_fn(StoreDomain::CloudSync, move |store| {
            store.stage_selected_password_rotation(
                prepared.apply,
                "next-password",
                &target_key,
                "space/rotation-fixture",
            )
        })
        .unwrap();
    let original = stage
        .publications
        .iter()
        .map(|p| p.pending.bytes.clone())
        .collect::<Vec<_>>();
    runtime.close_blocking().unwrap();
    drop(store);
    let store = blocking_test_store(dir.path());
    let source_key = destination(&settings, &options);
    let key = source_key.clone();
    assert!(
        store
            .request_fn(StoreDomain::CloudSync, move |store| store
                .load_selected_password_rotation(&key, "wrong-next-password"))
            .unwrap()
            .is_none()
    );
    let key = source_key.clone();
    let resumed = store
        .request_fn(StoreDomain::CloudSync, move |store| {
            store.load_selected_password_rotation(&key, "next-password")
        })
        .unwrap()
        .unwrap();
    assert!(
        original
            == resumed
                .publications
                .iter()
                .map(|p| p.pending.bytes.clone())
                .collect::<Vec<_>>()
    );
    assert_eq!(resumed.ticket, stage.ticket);
    assert!(
        store
            .request_fn(StoreDomain::CloudSync, |store| Ok(store
                .load_cloud_sync_master_password()?
                .unwrap()
                .expose_secret()
                == "password"))
            .unwrap()
    );
    // A failed upload must retain the old password and the exact staging ticket.
    std::fs::write(remote.path().join("space/rotation-fixture"), b"blocked").unwrap();
    assert!(
        super::rotate_password(
            &store,
            &settings,
            &options,
            "next-password".into(),
            &Default::default()
        )
        .is_err()
    );
    std::fs::remove_file(remote.path().join("space/rotation-fixture")).unwrap();
    let rotated = super::rotate_password(
        &store,
        &settings,
        &options,
        "next-password".into(),
        &Default::default(),
    )
    .unwrap();
    assert_eq!(rotated.remote_root, "space/rotation-fixture");
    let old_key = source_key;
    assert!(
        store
            .request_fn(StoreDomain::CloudSync, move |store| {
                store.load_selected_view(
                    &old_key,
                    "next-password",
                    &CloudSyncSelection::default(),
                    nyaterm_core::sync_schema::keybindings::KeybindingPlatform::Linux,
                )
            })
            .is_err()
    );
    target_options.master_password = "next-password".into();
    sync(&store, &rotated, &target_options);
    settings = rotated;
    for category in CloudSyncCategory::ALL {
        settings.selection.set(category, false);
    }
    let saved = settings.clone();
    store
        .request_fn(StoreDomain::CloudSync, move |store| {
            store.save_cloud_sync_settings(saved)
        })
        .unwrap();
    let rotated_again = super::rotate_password(
        &store,
        &settings,
        &target_options,
        "third-password".into(),
        &Default::default(),
    )
    .unwrap();
    let mut third = target_options.clone();
    third.remote_root = rotated_again.remote_root.clone();
    third.master_password = "third-password".into();
    let key = destination(&rotated_again, &third);
    assert!(
        store
            .request_fn(StoreDomain::CloudSync, move |store| Ok(store
                .load_selected_replica(&key, "third-password")?
                .unwrap()
                .0
                .secret_objects
                .values()
                .any(|object| object.reference.resource.id == "account")))
            .unwrap()
    );
}

#[test]
fn closed_category_reopens_with_conflict_instead_of_overwriting_remote_edit() {
    let remote = TestConfigDir::new("nyaterm-selected-reopen-remote");
    let a_dir = TestConfigDir::new("nyaterm-selected-reopen-a");
    let b_dir = TestConfigDir::new("nyaterm-selected-reopen-b");
    let (a, settings, options) = setup(&a_dir, &remote);
    let (b, mut b_settings, b_options) = setup(&b_dir, &remote);
    a.request_fn(StoreDomain::CloudSync, |store| store.save_connection(&serde_json::from_value(json!({"id":"server", "name":"Initial", "type":"ssh", "host":"example.test", "port":22, "username":"root"}))?)).unwrap();
    sync(&a, &settings, &options);
    sync(&b, &b_settings, &b_options);
    sync(&a, &settings, &options);
    b_settings
        .selection
        .set(CloudSyncCategory::Connections, false);
    let saved = b_settings.clone();
    b.request_fn(StoreDomain::CloudSync, move |store| {
        store.save_cloud_sync_settings(saved)?;
        let mut connection = store.get_connection("server")?.unwrap();
        connection.name = "Local edit".into();
        store.save_connection(&connection)
    })
    .unwrap();
    a.request_fn(StoreDomain::CloudSync, |store| {
        let mut connection = store.get_connection("server")?.unwrap();
        connection.name = "Remote edit".into();
        store.save_connection(&connection)
    })
    .unwrap();
    sync(&a, &settings, &options);
    sync(&b, &b_settings, &b_options);
    b_settings
        .selection
        .set(CloudSyncCategory::Connections, true);
    let saved = b_settings.clone();
    b.request_fn(StoreDomain::CloudSync, move |store| {
        store.save_cloud_sync_settings(saved)
    })
    .unwrap();
    let mut prepared = preview(&b, &b_settings, &b_options, &Default::default()).unwrap();
    let summary = prepared.summary();
    assert!(
        summary
            .conflicts
            .iter()
            .any(|conflict| conflict.field.ends_with(" / name"))
    );
    let decisions = summary
        .conflicts
        .iter()
        .map(|conflict| (conflict.index, conflict.local_candidate.unwrap()))
        .collect::<Vec<_>>();
    prepared.resolve_batch(&b, "password", &decisions).unwrap();
    assert!(prepared.summary().conflicts.is_empty());
    let report =
        apply_and_publish(&b, &b_settings, &b_options, prepared, &Default::default()).unwrap();
    assert!(report.verified, "{:?}", report.publication_error);
    sync(&a, &settings, &options);
    assert_eq!(
        a.request_fn(StoreDomain::CloudSync, |store| store
            .get_connection("server"))
            .unwrap()
            .unwrap()
            .name,
        "Local edit"
    );
}

mod publication;
