//! The watchers and sweeps that run for as long as the service does.

use super::AgentService;
use std::sync::Arc;

/// The watchers and sweeps that run for as long as the service does.
pub(super) async fn start_sweeps(service: &Arc<AgentService>) {
    let guarded = guard_config(service).await;

    // FsWatcher: hot-reload config.toml, written in place or replaced by a
    // rename, when provider/model settings change.
    {
        let config_svc = Arc::downgrade(service);
        service
            .watches
            .lock()
            .extend(crate::hub_core::fs_watcher::spawn_on_change(
                "config.toml",
                crate::hub_core::fs_watcher::FsWatcherConfig {
                    paths: vec![service.workspace.to_string_lossy().to_string()],
                    patterns: vec!["config.toml".to_string()],
                    debounce_ms: 1000,
                    recursive: false,
                },
                move || {
                    config_svc.upgrade().map(|svc| async move {
                        if guarded {
                            let store = crate::serve::shared_workflow_store(&svc.config).await;
                            crate::agent_config_write::record_own(&svc, store.as_deref()).await;
                        }
                        match svc.reload_config().await {
                            Ok(deferred) if !deferred.is_empty() => tracing::warn!(
                                fields = ?deferred,
                                "Config hot-reload applied; these fields require a restart"
                            ),
                            Ok(_) => {}
                            Err(e) => tracing::warn!(error = %e, "Config hot-reload failed"),
                        }
                        // Desk hears of an overseer's new settings at once:
                        // what it may do (unbound or not, on its own or not)
                        // changes now.
                        crate::desk_crew::config_saved(&svc);
                        crate::desk_crew::asks_changed(&svc);
                    })
                },
            ));
    }

    tokio::spawn(crate::data_volume::watch(Arc::clone(service)));

    // Background session scanning for memory consolidation. Always running,
    // and reading the agent's `[memory]` on every pass, so that turning
    // consolidation on or off, or changing how often, in the agent's own
    // config takes effect without a restart.
    {
        let scan_service = Arc::clone(service);
        tokio::spawn(async move {
            loop {
                let every = scan_service.effective_memory().consolidation_interval_secs;
                tokio::time::sleep(std::time::Duration::from_secs(every.max(60))).await;
                let memory = scan_service.effective_memory();
                if !memory.consolidation {
                    continue;
                }
                if !scan_service.leader_gate.is_leader() {
                    continue; // shared stores — one consolidator per fleet
                }
                // The light group's unless `[memory] passive_model` names one.
                let model = memory.passive_model.clone();
                let Some(ref store) = scan_service.memory_store else {
                    tracing::debug!(
                        "Session scan skipped — no memory store configured for this agent"
                    );
                    continue;
                };
                match crate::memory_consolidation::scan_sessions_and_extract(
                    &scan_service,
                    Arc::clone(store),
                    model,
                )
                .await
                {
                    Ok(report) => {
                        if report.sessions_scanned > 0 {
                            tracing::info!(
                                sessions = report.sessions_scanned,
                                turns = report.turns_processed,
                                stored = report.memories_stored,
                                "Session scan complete"
                            );
                        }
                    }
                    Err(e) => tracing::warn!(error = %e, "Session scan failed"),
                }
            }
        });
    }

    // Background lesson decay — sinks idle lessons so stale gotchas stop
    // being injected as the corpus grows. Daily cadence; `lesson_decay_step`
    // is per-pass, so a lesson idle past the threshold fades over ~weeks.
    if service.effective_memory().lesson_decay {
        let decay_service = Arc::clone(service);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(86_400));
            interval.tick().await; // skip immediate first tick
            loop {
                interval.tick().await;
                if !decay_service.leader_gate.is_leader() {
                    continue; // shared corpus — decaying twice doubles the rate
                }
                let Some(ref store) = decay_service.memory_store else {
                    continue;
                };
                let mem = decay_service.effective_memory();
                if !mem.lesson_decay {
                    continue; // honour a runtime disable via config overlay
                }
                let config = crate::lessons::DecayConfig {
                    idle_days: mem.lesson_decay_idle_days,
                    step: mem.lesson_decay_step,
                    prune_floor: mem.lesson_decay_prune_floor,
                };
                if let Err(e) = crate::lessons::decay_pass(
                    store.as_ref(),
                    decay_service.telemetry_store.as_ref(),
                    &decay_service.agent_id,
                    config,
                    chrono::Utc::now(),
                )
                .await
                {
                    tracing::warn!(error = %e, "Lesson decay pass failed");
                }
            }
        });
    }

    // Background session secret redaction — security hygiene, always
    // on, independent of memory consolidation. Runs in-process so the
    // store stays cache-coherent; blocking file I/O is offloaded to a
    // blocking thread so it never stalls the async runtime.
    {
        let redact_service = Arc::clone(service);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(crate::session_redaction::DEFAULT_INTERVAL);
            interval.tick().await; // skip immediate first tick
            loop {
                interval.tick().await;
                let store = Arc::clone(&redact_service.sessions);
                let agent_id = redact_service.agent_id.clone();
                let workspace = redact_service.workspace.clone();
                let report = tokio::task::spawn_blocking(move || {
                    crate::session_redaction::run_scheduled_sweep(
                        &store,
                        agent_id.as_str(),
                        &workspace,
                        crate::session_redaction::SCHEDULED_IDLE,
                    )
                })
                .await
                .unwrap_or_default();
                if report.sessions_redacted > 0 {
                    tracing::info!(
                        target: "sentinel.audit",
                        sessions = report.sessions_redacted,
                        messages = report.messages_redacted,
                        archive = report.archive_messages_redacted,
                        "scheduled session redaction swept"
                    );
                }
            }
        });
    }
}

/// On a hub running Desk with no runner, the agent's commands run as the hub
/// and can rewrite its `config.toml`: guard the file from here on, so a
/// change made outside the hub waits on the person instead of being applied
/// ([`crate::agent_config_write::changed_elsewhere`]). At boot the file is
/// the hub's own only when history last saved it, Desk Helper's additions
/// before boot aside ([`crate::agent_config_write::guard_at_boot`]); a
/// change found then is held, and the saved settings are applied.
///
/// Elsewhere commands run as the runner's own user, which the file is closed
/// to ([`workforce_common::config_files::close_agent_workspace`]), and a hub
/// that may have replicas (`[cluster] expected`) shares the workspace with
/// them, so the file is not guarded there. Whether it is guarded.
async fn guard_config(service: &Arc<AgentService>) -> bool {
    if !service.config.desk.enabled
        || service.config.cluster.expected
        || workforce_common::config_files::runner_uid().is_some()
    {
        return false;
    }
    let store = crate::serve::shared_workflow_store(&service.config).await;
    if crate::agent_config_write::guard_at_boot(service, store.as_deref()).await {
        if let Err(e) = service.reload_config().await {
            tracing::warn!(agent_id = %service.agent_id, error = %e, "Could not apply the saved config.toml");
        }
    }
    true
}
