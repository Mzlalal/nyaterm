use gpui::Context;
use nyaterm_core::CloudSyncError;
use nyaterm_core::cloud_sync::control::CloudSyncOperationControl;
use nyaterm_store::StoreDomain;
use rust_i18n::t;

use crate::features::NyaTermApp;
use crate::features::sync::coordinator as cloud_sync_v4;
use crate::features::sync::operation::{await_cloud_sync_job, lock_cloud_sync_operation};

enum JobResult {
    Preview(Box<cloud_sync_v4::Preview>),
    Applied(cloud_sync_v4::SyncReport),
}

enum PreviewDecision {
    Conflicts(Vec<(usize, usize)>),
}

#[derive(Clone, Copy)]
enum ApplyMode {
    Local,
    Publish,
}

impl NyaTermApp {
    pub(in crate::features) fn submit_store_request_with_password_rotation<R>(
        &mut self,
        generation: u64,
        password: Option<nyaterm_core::SecretString>,
        request: R,
        apply: impl FnOnce(&mut Self, nyaterm_store::StoreEvent<R::Response>, &mut Context<Self>)
        + 'static,
        cx: &mut Context<Self>,
    ) -> bool
    where
        R: nyaterm_store::StoreRequest,
    {
        let Some(password) = password else {
            return self.submit_store_request(generation, request, apply, cx);
        };
        if !self.begin_cloud_sync_job(cx) {
            return false;
        }
        self.cloud_sync.set_status(t!("settings.syncV3Rotating"));
        let store = self.store_blocking_client();
        let runtime = self.runtime.clone();
        let control = CloudSyncOperationControl::default();
        let Some(registration) =
            self.cloud_sync
                .operations
                .register("cloud-sync-v4", vec![control.clone()], None)
        else {
            self.cloud_sync.cancel_job_for_shutdown();
            return false;
        };
        let worker_control = control.clone();
        let task = self
            .blocking_jobs
            .submit_task("cloud-sync-password-rotation", move |_| {
                cloud_sync_v4::rotate_master_password(&store, &runtime, password, &worker_control)
            });
        cx.spawn(async move |this, cx| {
            let result = await_cloud_sync_job(
                task,
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(300)),
                control,
                |_| {},
            )
            .await;
            let _ = this.update(cx, |this, cx| {
                if registration.shutdown_cancelled(&result) {
                    this.cloud_sync.cancel_job_for_shutdown();
                    cx.notify();
                    return;
                }
                match result {
                    Ok(settings) => {
                        if let Some(settings) = settings {
                            if let Some(mut snapshot) = this.shell.take_settings_draft_snapshot() {
                                snapshot.cloud_sync_settings = settings.clone();
                                snapshot.cloud_sync_secret_draft = Default::default();
                                snapshot.master_password_enabled = true;
                                snapshot.master_password_draft = Default::default();
                                this.shell.set_settings_draft_snapshot(snapshot);
                            }
                            this.cloud_sync
                                .replace_settings(settings, Default::default());
                            this.cloud_sync.take_v4_preview();
                            this.settings.rebase_master_password();
                            this.request_shared_state_refresh(
                                crate::app_shell::SharedStateDomain::All,
                                cx,
                            );
                        }
                        this.cloud_sync.complete_job(
                            this.cloud_sync.state().clone(),
                            t!("settings.syncV3RotationVerified").to_string(),
                        );
                        this.submit_store_request(generation, request, apply, cx);
                    }
                    Err(error) => {
                        let message = t!("settings.applyFailed", error = error).to_string();
                        this.cloud_sync.fail_job_with_status(message.clone());
                        this.settings.update_store_status(message.clone(), false);
                        this.shell.set_status(message);
                    }
                }
                this.request_settings_panel_refresh(cx);
                cx.notify();
            });
            drop(registration);
        })
        .detach();
        self.request_settings_panel_refresh(cx);
        cx.notify();
        true
    }
    pub(in crate::features) fn run_cloud_sync_v3_preview(&mut self, cx: &mut Context<Self>) {
        self.run_cloud_sync_v3_job(None, None, cx);
    }
    pub(in crate::features) fn apply_cloud_sync_v3_preview(&mut self, cx: &mut Context<Self>) {
        self.run_cloud_sync_v3_job(Some(ApplyMode::Publish), None, cx);
    }

    pub(in crate::features) fn apply_cloud_sync_preview_locally(&mut self, cx: &mut Context<Self>) {
        self.run_cloud_sync_v3_job(Some(ApplyMode::Local), None, cx);
    }
    /// Applies every staged conflict decision in one background job.
    pub(in crate::features) fn resolve_cloud_sync_v3_preview_batch(
        &mut self,
        decisions: Vec<(usize, usize)>,
        cx: &mut Context<Self>,
    ) {
        self.run_cloud_sync_v3_job(None, Some(PreviewDecision::Conflicts(decisions)), cx);
    }

    fn run_cloud_sync_v3_job(
        &mut self,
        apply: Option<ApplyMode>,
        resolution: Option<PreviewDecision>,
        cx: &mut Context<Self>,
    ) {
        let started_at = std::time::Instant::now();
        let local_only = matches!(apply, Some(ApplyMode::Local));
        let trigger = if local_only {
            "manual_provider_pull"
        } else {
            "manual_push"
        };
        if self.block_cloud_sync_for_settings_draft(cx) {
            return;
        }
        let replacement = if apply.is_some() {
            let Some(lease) = self
                .begin_configuration_replacement("settings.syncCloseActiveSessionBeforePull", cx)
            else {
                return;
            };
            Some(lease)
        } else {
            None
        };
        if !self.begin_cloud_sync_snapshot_job(cx) {
            return;
        }
        let previous = if apply.is_some() || resolution.is_some() {
            self.cloud_sync.take_v4_preview()
        } else {
            None
        };
        let settings = self.cloud_sync.settings().clone();
        let gist_id =
            (settings.provider == "github_gist").then(|| settings.github_gist.gist_id.clone());
        let runtime = self.runtime.clone();
        let store = self.store_blocking_client();
        let control = CloudSyncOperationControl::default();
        let Some(registration) =
            self.cloud_sync
                .operations
                .register("cloud-sync-v4", vec![control.clone()], None)
        else {
            self.cloud_sync.cancel_job_for_shutdown();
            return;
        };
        let worker_control = control.clone();
        let worker_replacement = replacement.clone();
        let replacement_controller = self.desktop_controller.clone();
        let task = self.blocking_jobs.submit_task("cloud-sync-v3", move |_| {
            let _replacement = worker_replacement;
            if let Some(lease) = &_replacement {
                lease.require_refresh();
            }
            let _operation = lock_cloud_sync_operation(&worker_control)?;
            let state = store
                .request_fn(StoreDomain::CloudSync, |store| {
                    store.load_cloud_sync_state()
                })
                .map_err(|_| CloudSyncError::LocalChangedDuringSync)?;
            let options =
                super::jobs::load_cloud_sync_options(&store, &runtime, &settings, &state)?;
            let result = if let Some(mode) = apply {
                let preview = previous.ok_or(CloudSyncError::LocalChangedDuringSync)?;
                let execute = match mode {
                    ApplyMode::Local => cloud_sync_v4::apply_locally,
                    ApplyMode::Publish => cloud_sync_v4::apply_and_publish,
                };
                execute(&store, &settings, &options, preview, &worker_control)
                    .map(JobResult::Applied)?
            } else if let Some(decision) = resolution {
                let mut preview = previous.ok_or(CloudSyncError::LocalChangedDuringSync)?;
                match decision {
                    PreviewDecision::Conflicts(decisions) => {
                        preview.resolve_batch(
                            &store,
                            options.master_password.expose_secret(),
                            &decisions,
                        )?;
                    }
                }
                JobResult::Preview(Box::new(preview))
            } else {
                cloud_sync_v4::preview_manual(&store, &settings, &options, &worker_control)
                    .map(|preview| JobResult::Preview(Box::new(preview)))?
            };
            // Publication updates the timestamps in storage. Read them on this
            // worker so applying the result never blocks the GPUI thread.
            let state = store
                .request_fn(StoreDomain::CloudSync, |store| {
                    store.load_cloud_sync_state()
                })
                .unwrap_or(state);
            Ok((result, state))
        });
        cx.spawn(async move |this, cx| {
            let result = await_cloud_sync_job(
                task,
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(300)),
                control,
                |_| {},
            )
            .await;
            let _ = this.update(cx, |this, cx| {
                if registration.shutdown_cancelled(&result) {
                    this.cloud_sync.cancel_job_for_shutdown();
                    cx.notify();
                    return;
                }
                match result {
                    Ok((JobResult::Preview(_), _))
                        if gist_id.as_ref().is_some_and(|id| {
                            this.cloud_sync.settings().provider != "github_gist"
                                || this.cloud_sync.github_gist_preview_changed(id)
                        }) =>
                    {
                        this.cloud_sync.fail_job_with_status(
                            CloudSyncError::LocalChangedDuringSync.to_string(),
                        );
                    }
                    Ok((JobResult::Preview(preview), state)) => {
                        this.cloud_sync.set_v4_preview(*preview);
                        this.cloud_sync
                            .complete_job(state, t!("settings.syncV3PreviewReady").to_string());
                    }
                    Ok((JobResult::Applied(report), state)) => {
                        let status = if local_only {
                            t!(
                                "settings.syncAppliedLocally",
                                conflicts = report.conflicts,
                                deferred = report.deferred.len()
                            )
                            .to_string()
                        } else {
                            report.status_message()
                        };
                        this.cloud_sync.complete_job(state, status.clone());
                        // A finished manual sync must land in the history list;
                        // otherwise the panel tells the user "no conflicts and
                        // no successful sync" while the status bar just said
                        // the apply was verified.
                        let duration = Some(started_at.elapsed().as_millis() as u64);
                        let provider = Some(this.cloud_sync.settings().provider.clone());
                        let entry = if local_only {
                            let outcome = if report.conflicts > 0 || !report.deferred.is_empty() {
                                "conflict"
                            } else {
                                "success"
                            };
                            let mut entry = nyaterm_core::CloudSyncHistoryEntry::sync(
                                outcome, trigger, provider, None, status,
                            );
                            entry.duration_ms = duration;
                            entry
                        } else {
                            report.history_entry(trigger, provider, duration)
                        };
                        this.queue_cloud_sync_history_refresh(Some(entry), cx);
                        this.refresh_store_from_runtime_and_sync_theme(cx);
                    }
                    Err(error) => {
                        let message = error.to_string();
                        let entry = nyaterm_core::CloudSyncHistoryEntry::sync(
                            "failed",
                            trigger,
                            Some(this.cloud_sync.settings().provider.clone()),
                            None,
                            message.clone(),
                        );
                        this.queue_cloud_sync_history_refresh(Some(entry), cx);
                        this.cloud_sync.fail_job_with_status(message.clone());
                    }
                }
                this.shell.set_status(this.cloud_sync.status().to_string());
                this.request_settings_panel_refresh(cx);
                cx.notify();
            });
            if let Some(lease) = replacement {
                Self::finish_configuration_replacement(lease, replacement_controller, &this, cx);
            }
            drop(registration);
        })
        .detach();
        self.request_settings_panel_refresh(cx);
        cx.notify();
    }
}
