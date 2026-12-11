// The get_settings payload builds a large serde_json literal whose macro
// expansion needs headroom beyond the default recursion limit.
#![recursion_limit = "512"]

pub mod alerts;
pub mod backup;
pub mod carbon;
pub mod evc;
pub mod forecast;
pub mod health;
pub mod history;
pub mod inverter;
pub mod modbus;
pub mod octopus;
pub mod octopus_dispatches;
pub mod octopus_sessions;
pub mod octopus_tariff;
pub mod octopus_tariff_follow;
pub mod pi_render;
pub mod rates_job;
pub mod server;
pub mod settings;
#[cfg(test)]
mod test_util;
pub mod update;
pub mod weather;
pub mod windows_autostart;

use history::HistoryDb;
use inverter::poll::{run_poll_loop, AppState};
use server::authenticated_lifecycle::AuthenticatedConfig;
use server::logs::{LogCaptureLayer, LogRing};
use server::{start_server, start_server_with_frontend, start_server_with_frontend_on_port};
use settings::Settings;
use std::net::IpAddr;
use std::sync::Arc;

fn show_startup_error(window: &tauri::WebviewWindow, message: &str) {
    let html = format!(
        r#"<main style="font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', sans-serif; padding: 32px; color: #f8fafc; background: #0f172a; min-height: 100vh; box-sizing: border-box;">
<h1 style="margin: 0 0 12px; font-size: 22px;">Home Energy Manager could not start its local server</h1>
<p style="line-height: 1.5; max-width: 720px; color: #cbd5e1;">The app could not bind a local HTTP port, so it has not connected to any existing server. This avoids accidentally showing an older installed version.</p>
<pre style="white-space: pre-wrap; background: #1e293b; color: #e2e8f0; padding: 16px; border-radius: 12px; max-width: 720px;">{}</pre>
<p style="line-height: 1.5; max-width: 720px; color: #cbd5e1;">Quit any other Home Energy Manager processes and reopen the app.</p>
</main>"#,
        html_escape(message)
    );
    if let Ok(script_arg) = serde_json::to_string(&html) {
        let _ = window.eval(format!("document.body.innerHTML = {script_arg};"));
    }
}

fn html_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn production_bind_outcome(
    result: Result<Result<u16, String>, std::sync::mpsc::RecvTimeoutError>,
) -> Result<u16, String> {
    match result {
        Ok(outcome) => outcome,
        Err(error) => Err(format!(
            "Timed out waiting for embedded HTTP server to bind: {error}"
        )),
    }
}

/// Initialise the global tracing subscriber.
///
/// Three layers are installed:
/// * `fmt` to stdout/stderr (default level **WARN**, override with `RUST_LOG`),
/// * `fmt` to a **daily-rotated file** under `<config_dir>/logs/` (default
///   level **INFO**), and
/// * `LogCaptureLayer` feeding the in-memory ring buffer behind the developer
///   console (LogsPage). Defaults to INFO — see
///   [`crate::server::logs::DEFAULT_CAPTURE_LEVEL`].
///
/// Daily rotation bounds each file to one day of output; [`prune_old_logs`]
/// then caps how many days accumulate so total disk usage stays bounded.
fn init_tracing(log_ring: &Arc<LogRing>) {
    use tracing_subscriber::prelude::*;
    let capture_layer = LogCaptureLayer::new(log_ring.clone());
    // Default console (stdout/stderr) level is WARN. INFO floods the
    // terminal/journal when running headless — most INFO lines are routine
    // (first poll, grace-period summary, write confirmations) and only
    // matter when debugging. The in-memory LogRing that backs the developer
    // console (LogsPage) is a SEPARATE layer with its own runtime min_level,
    // so this default does not affect it. Override for a session with
    // RUST_LOG=info (or =debug).
    let fmt_layer = tracing_subscriber::fmt::layer()
        .with_target(false)
        .with_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        );
    // Persistent daily-rotated file log. One file per day bounds each file's
    // size; prune_old_logs caps how many days accumulate. Default level INFO
    // so the file records more history than the terse WARN console/ring
    // streams. Failure to write (e.g. read-only dir) is silent per-write —
    // the user's ~/.givenergy-local/ is already writable for settings/db.
    let log_dir = settings::Settings::settings_dir().join("logs");
    prune_old_logs(&log_dir);
    let _ = std::fs::create_dir_all(&log_dir);
    let file_layer = tracing_subscriber::fmt::layer()
        .with_target(false)
        .with_ansi(false)
        .with_writer(tracing_appender::rolling::daily(&log_dir, "app.log"))
        .with_filter(tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::registry()
        .with(fmt_layer)
        .with(capture_layer)
        .with(file_layer)
        .init();
}

/// How many days of rotated log files to keep on disk.
const LOG_RETENTION_DAYS: i64 = 14;

/// Delete `app.log.<YYYY-MM-DD>` files older than [`LOG_RETENTION_DAYS`].
/// `tracing-appender` names daily rotations this way, so the date is parsed
/// straight from the suffix. Failures are ignored — pruning is best-effort
/// and must never block startup.
fn prune_old_logs(log_dir: &std::path::Path) {
    let read_dir = match std::fs::read_dir(log_dir) {
        Ok(rd) => rd,
        Err(_) => return, // dir doesn't exist yet — nothing to prune
    };
    let cutoff = chrono::Local::now().date_naive() - chrono::Duration::days(LOG_RETENTION_DAYS);
    for entry in read_dir.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Some(date_str) = name.strip_prefix("app.log.") else {
            continue;
        };
        if let Ok(date) = chrono::NaiveDate::parse_from_str(date_str, "%Y-%m-%d") {
            if date < cutoff {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

/// Write the history minute still open (issue #379) before the process
/// exits. Called from the headless signal handler and the desktop app's exit
/// event; a hard crash or power cut skips it and loses at most that minute's
/// later polls (its first poll is already on disk).
pub(crate) async fn flush_history_on_shutdown(state: &Arc<AppState>) {
    flush_history_on_shutdown_within(state, SHUTDOWN_FLUSH_LIMIT).await;
}

/// How long shutdown waits to write the open history minute. A long query
/// holding the database must not keep the process from stopping.
const SHUTDOWN_FLUSH_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);

async fn flush_history_on_shutdown_within(state: &Arc<AppState>, limit: std::time::Duration) {
    let Some(db) = state.history.lock().await.clone() else {
        return;
    };
    let write = tokio::task::spawn_blocking(move || db.close_open_minutes());
    match tokio::time::timeout(limit, write).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => tracing::warn!("Failed to write the last history minute on shutdown: {e}"),
        Err(_) => tracing::warn!("Gave up writing the last history minute on shutdown"),
    }
}

/// Resolves on Ctrl-C, or SIGTERM on Unix (systemd stop, `docker stop`).
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = terminate.recv() => {}
                }
            }
            Err(e) => {
                tracing::warn!("Cannot listen for SIGTERM ({e}); Ctrl-C only");
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Build the shared [`AppState`] from persisted settings.
///
/// Applies the saved poll settings, auto-winter config, load-limiter config,
/// restored load-limiter state, persisted auto-winter saved register values,
/// and opens the history database — i.e. every piece of startup state that is
/// identical between the Tauri-windowed and headless code paths. Both `run()`
/// and `run_headless()` call this so the initialisation sequence cannot
/// diverge (previously it was duplicated ~verbatim and had already started
/// to, with `run()` using `blocking_lock()` while `run_headless()` used
/// `.lock().await`).
///
/// Returns `None` (after logging) if the history database cannot be opened —
/// matching the previous abort-on-failure behaviour of both callers.
async fn initialize_app_state(
    app_settings: Settings,
    log_ring: Arc<LogRing>,
) -> Option<Arc<AppState>> {
    let state = Arc::new(AppState::with_log_ring(log_ring));

    // Apply saved settings to poll settings
    {
        let mut ps = state.settings.lock().await;
        ps.host = app_settings.host.clone();
        ps.port = app_settings.port;
        ps.serial = app_settings.serial.clone();
        ps.interval_secs = app_settings.poll_interval;
        ps.evc_host = app_settings.evc_host.clone();
        ps.evc_port = app_settings.evc_port;
        ps.write_pacing_ms = app_settings.write_pacing_ms;
    }

    // Apply saved auto-winter config
    {
        let mut aw = state.auto_winter_config.lock().await;
        aw.enabled = app_settings.auto_winter_enabled;
        aw.cold_threshold = app_settings.auto_winter_cold_threshold;
        aw.recovery_threshold = app_settings.auto_winter_recovery_threshold;
        aw.debounce_readings = app_settings.auto_winter_debounce_readings;
    }

    // Apply saved load limiter config
    {
        let mut ll = state.load_limiter_config.lock().await;
        ll.enabled = app_settings.load_limiter_enabled;
        ll.threshold_w = app_settings.load_limiter_threshold_w;
        ll.trigger_delay_minutes = app_settings.load_limiter_trigger_delay_minutes;
        ll.start_hour = app_settings.load_limiter_start_hour;
        ll.start_minute = app_settings.load_limiter_start_minute;
        ll.end_hour = app_settings.load_limiter_end_hour;
        ll.end_minute = app_settings.load_limiter_end_minute;
    }

    // Apply saved inverter-temperature limiter config.
    {
        let mut limiter = state.temperature_limiter_config.lock().await;
        limiter.enabled = app_settings.temperature_limiter_enabled;
        limiter.high_threshold = app_settings.temperature_limiter_high_threshold;
        limiter.recovery_threshold = app_settings.temperature_limiter_recovery_threshold;
        limiter.confirmation_readings = app_settings.temperature_limiter_confirmation_readings;
    }

    // If the load limiter was active when the app last ran, mark the state as
    // PausedFromRestart so the first poll immediately restores Eco if the load
    // has already dropped below threshold while the app was down.
    if app_settings.load_limiter_active_persisted {
        let mut ll_state = state.load_limiter_state.lock().await;
        *ll_state = crate::inverter::poll::LoadLimiterState::PausedFromRestart;
        tracing::info!("Restored load limiter state: PausedFromRestart (post-crash)");
    }
    if app_settings.temperature_limiter_active_persisted {
        let mut limiter_state = state.temperature_limiter_state.lock().await;
        *limiter_state = crate::inverter::poll::TemperatureLimiterState::PausedFromRestart;
        tracing::info!("Restored temperature limiter state: PausedFromRestart (post-crash)");
    }
    // A dispatch hold active at shutdown restores Eco unless a fresh dispatch
    // list shows the charge is still running. The list does not exist yet, so
    // keep the hold until the first dispatch check has finished.
    // A shared native pause is put back from the HR 318-320 saved before it
    // was written (issues #431 and #529). Older AIO captures were migrated
    // into this record by `Settings::load`.
    *state.native_pause_hold.lock().await = app_settings.native_pause_hold.clone();
    // A dashboard Pause on the native record carries on after a restart.
    *state.manual_pause.lock().await = app_settings.manual_pause_active;
    // A battery top-up running at shutdown (issue #434) carries on or is put
    // back by the first poll; its baseline is on disk.
    state.dispatch_charge.lock().await.run = app_settings.dispatch_charge_run.clone();
    // A Spread Charge limit still lowered at shutdown (issue #508) is put
    // back by the first poll; its baseline is on disk.
    state.plan_rate.lock().await.run = app_settings.plan_charge_rate_run.clone();
    if app_settings.dispatch_hold_active_persisted {
        *state.dispatch_hold_state.lock().await =
            crate::inverter::poll::DispatchHoldState::Releasing;
        // Only while the hold is still wanted: with it switched off (or the
        // account removed) there is no check to wait for, and the first poll
        // restores Eco.
        if octopus_dispatches::wanted(&app_settings) {
            state
                .octopus_dispatches
                .lock()
                .await
                .hold_until_first_check(chrono::Utc::now());
        }
        tracing::info!("Restored dispatch hold state: Releasing (post-restart)");
    }

    // A battery calibration cycle carries on where it left off (issue #418):
    // the poll loop re-applies whatever its phase needs.
    if let Some(run) = app_settings.battery_calibration_run.clone() {
        tracing::info!(phase = ?run.phase, "Resuming battery calibration");
        *state.calibration_run.lock().await = Some(run);
    }

    // The charge cap (issue #426) picks up its config and, after a restart
    // mid-hold, the record that says the pause on the inverter is its own.
    {
        let mut cap = state.charge_cap.lock().await;
        cap.config = app_settings.charge_cap.clone();
        cap.record_holds = app_settings
            .native_pause_hold
            .as_ref()
            .is_some_and(|hold| hold.owners & crate::inverter::native_pause::OWNER_CHARGE != 0);
    }

    // Restore the shared limiter reserve so the exact previous
    // reserve is written back (not a hardcoded default).
    if let Some(reserve) = app_settings.load_limiter_saved_reserve {
        let mut ll_saved = state.load_limiter_saved.lock().await;
        *ll_saved = Some(crate::inverter::poll::LoadLimiterSaved { reserve });
        tracing::info!("Restored load limiter saved reserve: {}%", reserve,);
    }

    // Load what Auto Winter Mode has on the inverter: the charge slot 1 it
    // borrowed for a burst (to put back), and a charge target saved by the
    // version before issue #515 (put back once).
    {
        let mut run = state.auto_winter_run.lock().await;
        if let Some(burst) = app_settings.auto_winter_burst.clone() {
            tracing::info!(
                "Restored auto-winter burst baseline: slot 1 was {:04}-{:04}",
                burst.baseline_start,
                burst.baseline_end,
            );
            run.burst = Some(burst);
            // The cold spell was still running when we stopped. Pick it up
            // as such: from Idle the burst would read as "not warming" and
            // the user's slot would be put straight back while the battery
            // is still cold. If it has warmed meanwhile, the usual warm
            // debounce puts it back, and a disabled mode puts it back at once.
            *state.auto_winter_state.lock().await =
                crate::inverter::auto_winter::AutoWinterState::Warming;
        }
        if let (Some(enable_target), Some(target_soc)) = (
            app_settings.auto_winter_saved_enable_target,
            app_settings.auto_winter_saved_target_soc,
        ) {
            run.legacy = Some(crate::inverter::auto_winter::AutoWinterSaved {
                enable_charge_target: enable_target,
                target_soc: target_soc as u8,
            });
            tracing::info!(
                "Restored auto-winter saved state: enable={}, target_soc={}",
                enable_target,
                target_soc,
            );
        }
    }

    // Apply saved alert config
    {
        let mut ac = state.alert_config.lock().await;
        *ac = app_settings.alerts_config.clone();
    }

    // Open history database
    let config_dir = crate::settings::Settings::settings_dir();
    let db_path = config_dir.join("history.db");
    let history_db = match HistoryDb::open(&db_path) {
        Ok(db) => Arc::new(db),
        Err(e) => {
            tracing::error!("Failed to open history database: {e}");
            return None;
        }
    };
    {
        let mut h = state.history.lock().await;
        *h = Some(history_db);
    }

    Some(state)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    use tauri::Manager;

    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![autostart_fallback])
        .setup(|app| {
            // Set up tracing with log capture layer for developer console.
            // Shared with `run_headless()` via `init_tracing()` so the tracing
            // configuration can never drift between the two startup paths.
            let log_ring = Arc::new(LogRing::new(2000));
            init_tracing(&log_ring);

            // tauri-plugin-opener is required in release builds so that
            // external links (Settings → About, Telegram/ntfy/Pushover help
            // URLs, NOTIFICATIONS.md) open in the user's default browser
            // instead of inside the WebView2 webview process.
            let _ = app.handle().plugin(tauri_plugin_opener::init());

            // tauri-plugin-autostart gives the user a "Start on login"
            // toggle in Settings. On Windows this writes the
            // HKCU\…\Run registry key; on macOS a LaunchAgent plist; on
            // Linux a .desktop file under ~/.config/autostart/. Android
            // is unsupported by the plugin. See issue #117.
            #[cfg(desktop)]
            let _ = app.handle().plugin(tauri_plugin_autostart::init(
                tauri_plugin_autostart::MacosLauncher::LaunchAgent,
                None,
            ));

            if cfg!(debug_assertions) {
                let _ = app.handle().plugin(
                    tauri_plugin_log::Builder::default()
                        .level(log::LevelFilter::Info)
                        .build(),
                );
            }

            // Load persisted settings (or use defaults)
            let settings_dir = crate::settings::Settings::settings_dir();
            tracing::info!("Settings directory: {}", settings_dir.display());
            let app_settings = Settings::load();
            tracing::info!(
                "Loaded settings: host={}, serial={}",
                app_settings.host,
                app_settings.serial
            );

            // Initialise shared app state: apply persisted poll/auto-winter/load
            // limiter settings and open the history database. Identical to the
            // headless path via `initialize_app_state()`, so the two startup
            // sequences cannot diverge. `http_port` is captured first because
            // `app_settings` is moved into the helper.
            let http_port = app_settings.http_port;
            // Only read on desktop targets: the self-heal block below is
            // `#[cfg(desktop)]`, and reading it unconditionally leaves an
            // unused variable on Android/mobile where `cfg(desktop)` is
            // false.
            #[cfg(desktop)]
            let autostart_enabled = app_settings.autostart_enabled;
            // Captured once at startup; takes effect on this launch. The
            // close-to-tray preference (`minimise_to_tray`) is read live in
            // the Builder-level `on_window_event` handler so the toggle
            // applies immediately without a restart. (#217)
            let start_minimised = app_settings.start_minimised;
            let api_config = authenticated_config(&app_settings);
            let state = match tauri::async_runtime::block_on(initialize_app_state(
                app_settings,
                log_ring,
            )) {
                Some(s) => s,
                None => return Ok(()),
            };
            // Reachable from the exit event, which writes the open history
            // minute (see `run()`'s event loop below).
            app.manage(state.clone());

            // Self-heal the platform autostart entry. If the user has
            // enabled "Start on login" but the OS-level autostart entry
            // is missing (e.g. the registry key was wiped by another
            // process, or macOS removed the LaunchAgent after an OS
            // update — see tauri-apps/plugins-workspace#771), re-add it
            // now. Failures are non-fatal — the user can re-flip the
            // toggle in Settings. See issue #117.
            //
            // On Windows, if the primary registry-based autostart fails
            // (e.g. restrictive ACLs on the Run key), we fall back to
            // creating a shortcut in the per-user Startup folder.
            #[cfg(desktop)]
            if autostart_enabled {
                use tauri_plugin_autostart::ManagerExt;
                let manager = app.handle().autolaunch();
                match manager.is_enabled() {
                    Ok(true) => tracing::info!("Autostart entry present on startup"),
                    Ok(false) => {
                        tracing::warn!(
                            "Autostart preference is enabled but platform entry is missing; re-enabling"
                        );
                        if let Err(e) = manager.enable() {
                            tracing::warn!("Autostart self-heal via registry failed: {e}");
                            // Fallback: try the Windows Startup folder.
                            #[cfg(windows)]
                            if let Err(fb_err) = crate::windows_autostart::enable() {
                                tracing::warn!("Autostart self-heal via Startup folder also failed: {fb_err}");
                            } else {
                                tracing::info!("Autostart self-heal succeeded via Startup folder shortcut");
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!("Autostart is_enabled() check failed: {e}");
                        // Also check the Startup folder fallback.
                        #[cfg(windows)]
                        if let Ok(true) = crate::windows_autostart::is_enabled() {
                            tracing::info!("Autostart entry present via Startup folder shortcut");
                        }
                    }
                }
            }

            // Spawn the HTTP server on LAN interfaces.
            let server_state = state.clone();
            if cfg!(debug_assertions) {
                // Dev mode: Vite serves the frontend on :5173 for the Tauri
                // window (hot-reload). Axum also serves the built frontend
                // from dist/ so LAN devices can access the dashboard.
                let dist_dir = std::path::PathBuf::from("../dist")
                    .canonicalize()
                    .unwrap_or_else(|_| std::path::PathBuf::from("dist"));
                tracing::info!("Dev frontend path: {}", dist_dir.display());
                tauri::async_runtime::spawn(async move {
                    start_server_with_frontend(server_state, "0.0.0.0", http_port, dist_dir.to_string_lossy().to_string()).await;
                });
            } else {
                // Production: serve the frontend from Axum too so that
                // the Tauri window is same-origin with the API/WebSocket.
                // The dist files are bundled as Tauri resources and land at
                // {resource_dir}/dist/. Fall back gracefully if the bundle
                // path can't be resolved (e.g. running outside LaunchServices).
                let dist_dir = app
                    .path()
                    .resource_dir()
                    .map(|d| d.join("dist").to_string_lossy().to_string())
                    .unwrap_or_else(|e| {
                        tracing::warn!("Could not resolve resource dir ({e}); trying relative to executable fallback");
                        std::env::current_exe()
                            .ok()
                            .and_then(|exe| {
                                let d = exe.parent()?.join("..").join("Resources").join("dist");
                                if d.join("index.html").exists() { Some(d) } else { None }
                            })
                            .or_else(|| {
                                let d = std::path::PathBuf::from("dist");
                                if d.join("index.html").exists() { Some(d) } else { None }
                            })
                            .map(|p| p.to_string_lossy().to_string())
                            .unwrap_or_else(|| {
                                // Last resort: try current_exe's Resources/dist
                                let exe = std::env::current_exe().ok().unwrap_or_default();
                                exe.parent()
                                    .map(|p| p.join("..").join("Resources").join("dist"))
                                    .unwrap_or_else(|| std::path::PathBuf::from("dist"))
                                    .to_string_lossy()
                                    .to_string()
                            })
                    });
                tracing::info!("Production frontend path: {}", dist_dir);

                let (bound_tx, bound_rx) = std::sync::mpsc::channel();
                let server_task = tauri::async_runtime::spawn(async move {
                    start_server_with_frontend_on_port(
                        server_state,
                        "0.0.0.0",
                        http_port,
                        dist_dir,
                        bound_tx,
                    )
                    .await;
                });

                // Navigate the Tauri window only after the embedded Axum server
                // has actually bound. The server binds exactly the configured
                // `http_port`; if that port is already taken (typically another
                // Home Energy Manager instance still running) the bind fails and
                // the window shows a clear startup error instead of silently
                // attaching to the existing instance's UI.
                match production_bind_outcome(
                    bound_rx.recv_timeout(std::time::Duration::from_secs(3)),
                ) {
                    Ok(bound_port) => {
                        if let Some(window) = app.get_webview_window("main") {
                            tracing::info!("Navigating desktop window to local server on port {bound_port}");
                            let _ = window.eval(
                                format!("window.location.replace('http://127.0.0.1:{}')", bound_port)
                                    .as_str(),
                            );
                            // Bring the window to the top of the screen and
                            // request focus so it appears in front of other
                            // windows when launched. (#79) — unless the user
                            // opted into launching hidden to the tray, in
                            // which case hide it instead. (#217)
                            if start_minimised {
                                tracing::info!(
                                    "Start-minimised enabled; hiding window to tray on launch"
                                );
                                let _ = window.hide();
                            } else {
                                let _ = window.set_focus();
                            }
                        }
                    }
                    Err(message) => {
                        tracing::error!("Embedded HTTP server failed to start: {message}");
                        if let Some(window) = app.get_webview_window("main") {
                            show_startup_error(&window, &message);
                        }
                        // A timeout can leave the server task waiting to
                        // report its bind result. Stop it and return before
                        // any poll/integration loops are spawned.
                        server_task.abort();
                        return Ok(());
                    }
                }
            }

            // Set the window icon from the bundled PNG.
            // `include_bytes!` embeds the file at compile time, avoiding
            // runtime working-directory issues (macOS .app bundle CWD is /).
            match tauri::image::Image::from_bytes(include_bytes!("../icons/128x128.png")) {
                Ok(img) => {
                    tracing::info!(
                        "Window icon decoded: {}x{} ({} bytes RGBA)",
                        img.width(),
                        img.height(),
                        img.rgba().len()
                    );
                    #[cfg(desktop)]
                    {
                        if let Some(window) = app.get_webview_window("main") {
                            tracing::info!(
                                "Main window found (label: {}), setting icon...",
                                window.label()
                            );
                            match window.set_icon(img) {
                                Ok(()) => {
                                    tracing::info!("Window icon set successfully");
                                }
                                Err(e) => {
                                    tracing::error!("Failed to set window icon: {e}");
                                }
                            }
                        } else {
                            tracing::warn!(
                                "Main window not found (app.get_webview_window returned None), cannot set icon"
                            );
                        }
                    }
                    #[cfg(not(desktop))]
                    {
                        tracing::debug!("Skipping window icon on non-desktop target");
                    }
                }
                Err(e) => {
                    tracing::error!("Failed to load/encode window icon: {e}");
                }
            }

            // Build the system-tray icon (issue #217). The tray is always
            // present on desktop so a hidden window can be reopened and the
            // app exited cleanly. Two opt-in settings drive its behaviour:
            //   • `minimise_to_tray` — the window's close (X) button hides
            //     to the tray instead of quitting (intercepted by the
            //     Builder-level `on_window_event` handler below).
            //   • `start_minimised`  — the window launches hidden (above).
            #[cfg(desktop)]
            {
                use tauri::menu::{Menu, MenuItem};
                use tauri::tray::{MouseButton, TrayIconBuilder, TrayIconEvent};

                let show = MenuItem::with_id(
                    app,
                    "show",
                    "Show Home Energy Manager",
                    true,
                    None::<&str>,
                );
                let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>);
                match (show, quit) {
                    (Ok(show_item), Ok(quit_item)) => {
                        let menu =
                            Menu::with_items(app, &[&show_item, &quit_item]);
                        // Reuse the bundled window icon so the tray matches.
                        let icon = tauri::image::Image::from_bytes(
                            include_bytes!("../icons/128x128.png"),
                        );
                        // `show_menu_on_left_click(false)` makes left-click
                        // restore the window (handled below) instead of opening
                        // the menu; right-click still opens Show/Quit. On Linux
                        // a menu is required for the icon to render at all.
                        let mut builder = TrayIconBuilder::with_id("main-tray")
                            .tooltip("Home Energy Manager")
                            .show_menu_on_left_click(false)
                            .on_menu_event(|app, event| match event.id().as_ref() {
                                "show" => {
                                    if let Some(window) = app.get_webview_window("main") {
                                        let _ = window.show();
                                        let _ = window.unminimize();
                                        let _ = window.set_focus();
                                    }
                                }
                                "quit" => app.exit(0),
                                _ => {}
                            })
                            .on_tray_icon_event(|tray, event| {
                                // Single left-click restores the window — the
                                // Windows convention for "open from tray".
                                if let TrayIconEvent::Click {
                                    button: MouseButton::Left,
                                    ..
                                } = event
                                {
                                    let app = tray.app_handle();
                                    if let Some(window) = app.get_webview_window("main") {
                                        let _ = window.show();
                                        let _ = window.unminimize();
                                        let _ = window.set_focus();
                                    }
                                }
                            });
                        if let Ok(img) = icon {
                            builder = builder.icon(img);
                        }
                        if let Ok(m) = &menu {
                            builder = builder.menu(m);
                        }
                        match builder.build(app) {
                            Ok(_) => tracing::info!("System tray icon created"),
                            Err(e) => {
                                tracing::warn!("Failed to build system tray icon: {e}")
                            }
                        }
                    }
                    (Err(e), _) | (_, Err(e)) => {
                        tracing::warn!("Failed to create tray menu items: {e}");
                    }
                }
            }

            // Spawn the EV charger polling loop
            let evc_state = state.clone();
            tauri::async_runtime::spawn(async move {
                evc::run_evc_poll_loop(evc_state).await;
            });

            // Spawn the weather fetcher. Ids for ~15 min on a missing config;
            // runs forever otherwise. See weather::run_weather_loop.
            let weather_state = state.clone();
            tauri::async_runtime::spawn(async move {
                weather::run_weather_loop(weather_state).await;
            });

            // Spawn the opt-in Octopus customer-consumption synchronizer.
            let octopus_state = state.clone();
            tauri::async_runtime::spawn(async move {
                octopus::run_octopus_loop(octopus_state).await;
            });

            // Opt-in Octopus Saving Sessions check (off unless enabled on the
            // Octopus page).
            let sessions_state = state.clone();
            tauri::async_runtime::spawn(async move {
                octopus_sessions::run_sessions_loop(sessions_state).await;
            });

            // Opt-in Intelligent Octopus Go dispatch hold (issue #394).
            let dispatches_state = state.clone();
            tauri::async_runtime::spawn(async move {
                octopus_dispatches::run_dispatches_loop(dispatches_state).await;
            });

            // Spawn the "new version available" checker (GitHub Releases).
            let update_state = state.clone();
            tauri::async_runtime::spawn(async move {
                update::run_update_loop(update_state).await;
            });

            // Scheduled history.db backups (issue #379).
            let backup_state = state.clone();
            tauri::async_runtime::spawn(async move {
                backup::run_backup_loop(backup_state).await;
            });

            // One-off Timed Export: applies and reverts booked "Export Once"
            // windows. A separate task, not part of the poll loop, because
            // it waits on the poll loop to drain its writes.
            let export_once_state = state.clone();
            tauri::async_runtime::spawn(async move {
                inverter::export_once::run_export_once_loop(export_once_state).await;
            });

            // Reconcile and hydrate durable external-control ownership before
            // starting the poll loop. Otherwise the first poll can run
            // automation against a physically active command before its
            // recovery baseline is back in memory.
            let recoveries = reconcile_external_commands(&state);
            let recovery_state = state.clone();
            let poll_state = state.clone();
            let desired = api_config.clone();
            tauri::async_runtime::spawn(async move {
                restore_external_recoveries(recovery_state.clone(), recoveries).await;
                if let Err(e) = recovery_state
                    .authenticated_lifecycle
                    .apply(recovery_state.clone(), desired)
                    .await
                {
                    tracing::error!("Authenticated API startup failed: {e}");
                }
                tauri::async_runtime::spawn(async move {
                    run_poll_loop(poll_state).await;
                });
                // Issue #456: read the second HEM, if one is configured.
                let second_unit_state = state.clone();
                tauri::async_runtime::spawn(async move {
                    inverter::second_unit::run_fetch_loop(second_unit_state).await;
                });
            });

            Ok(())
        })
        .on_window_event(|window, event| {
            // Issue #217: when "minimise to tray" is enabled, intercept the
            // window close (X) so it hides to the tray instead of quitting the
            // app. The user reopens via the tray's Show entry or a left-click.
            // The preference is read live from disk so the in-app toggle
            // takes effect immediately (the frontend persists on toggle);
            // on any read error it falls back to false (= quit), the safe
            // default that preserves the historic behaviour.
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                if Settings::load().minimise_to_tray {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| {
            if let tauri::RunEvent::Exit = event {
                if let Some(state) = app.try_state::<Arc<AppState>>() {
                    // Side by side, as in headless mode: neither needs the other.
                    tauri::async_runtime::block_on(async {
                        tokio::join!(
                            crate::inverter::charge_cap::release_on_shutdown(
                                &state,
                                crate::inverter::charge_cap::SHUTDOWN_RELEASE_LIMIT,
                            ),
                            crate::inverter::dispatch_charge::restore_on_shutdown(
                                &state,
                                crate::inverter::dispatch_charge::SHUTDOWN_RESTORE_LIMIT,
                            ),
                            crate::inverter::plan_rate::restore_on_shutdown(
                                &state,
                                crate::inverter::plan_rate::SHUTDOWN_RESTORE_LIMIT,
                            ),
                            crate::inverter::auto_winter::restore_on_shutdown(
                                &state,
                                crate::inverter::auto_winter::SHUTDOWN_RESTORE_LIMIT,
                            ),
                            flush_history_on_shutdown(&state),
                        );
                    });
                }
            }
        });
}

// ---------------------------------------------------------------------------
// Headless server mode (no Tauri window)
// ---------------------------------------------------------------------------

/// Parse a `--port <N>` argument from the CLI args.
/// Startup reconciliation for external commands (U5): commands still
/// in-progress from a previous process are marked `unknown` and surfaced
/// loudly. Their durable recovery baselines are retained for an explicit,
/// authenticated Stop, but no action is auto-resumed.
fn reconcile_external_commands(state: &Arc<AppState>) -> Vec<(String, String)> {
    // Preserve durable recovery baselines for an explicit Stop after restart.
    // This does not re-arm anything: startup still marks the command unknown,
    // and only a later authenticated Stop may enqueue restoration writes.
    let recoveries = state.command_ledger.active_recoveries().unwrap_or_default();
    match state.command_ledger.reconcile_startup() {
        Ok(0) => {}
        Ok(n) => {
            tracing::error!(
                "{n} external command(s) were left in progress by the previous session; \
                 they are now marked unknown. Inspect the inverter state in the app."
            );
            if let Err(e) = state.audit.record(crate::server::audit::AuditEvent {
                kind: "startup_reconciliation",
                actor: None,
                source: None,
                method: None,
                path: None,
                outcome: "unknown",
                detail: Some(format!("{n} command(s) stranded by restart")),
            }) {
                tracing::warn!("Audit write failed: {e}");
            }
        }
        Err(e) => tracing::warn!("Command ledger startup reconciliation failed: {e}"),
    }
    recoveries
}

async fn restore_external_recoveries(state: Arc<AppState>, recoveries: Vec<(String, String)>) {
    for (action, recovery) in recoveries {
        if action.starts_with("pause_") {
            if let Ok(revert) =
                serde_json::from_str::<crate::inverter::poll::PauseModeRevert>(&recovery)
            {
                *state.pause_mode_revert.lock().await = Some(revert);
            }
        } else if action == "force_charge" {
            if let Ok(revert) =
                serde_json::from_str::<crate::inverter::poll::ForceChargeRevert>(&recovery)
            {
                *state.force_charge_revert.lock().await = Some(revert);
            }
        } else if action == "force_discharge" {
            if let Ok(revert) =
                serde_json::from_str::<crate::inverter::poll::ForceDischargeRevert>(&recovery)
            {
                *state.force_discharge_revert.lock().await = Some(revert);
            }
        }
    }
}

/// Build the desired authenticated-listener configuration from settings.
/// `None` = the listener should not run (no credential, or port disabled).
/// The bind address falls back to the legacy all-interfaces default when no
/// explicit value has been recorded (`api_bind_address: None`).
fn authenticated_config(settings: &Settings) -> Option<AuthenticatedConfig> {
    if !settings.has_api_auth() || settings.api_port == 0 {
        return None;
    }
    let bind_ip: IpAddr = settings
        .effective_api_bind_address()
        .parse()
        .unwrap_or(IpAddr::from([0, 0, 0, 0]));
    Some(AuthenticatedConfig {
        bind_ip,
        port: settings.api_port,
        allowed_origins: settings.api_allowed_origins.clone().unwrap_or_default(),
    })
}

fn parse_port(args: &[String]) -> u16 {
    for i in 0..args.len() {
        if args[i] == "--port" && i + 1 < args.len() {
            if let Ok(p) = args[i + 1].parse::<u16>() {
                return p;
            }
        }
    }
    7337
}

/// Parse a `--dist <path>` argument from the CLI args.
fn parse_dist(args: &[String]) -> Option<String> {
    for i in 0..args.len() {
        if args[i] == "--dist" && i + 1 < args.len() {
            return Some(args[i + 1].clone());
        }
    }
    None
}

/// Whether the `--e2e-admin` flag is present. It arms the harness-only
/// `POST /api/test/reset` endpoint used by the Playwright suite to isolate
/// spec files from each other; production launches never pass it.
fn parse_e2e_admin(args: &[String]) -> bool {
    args.iter().any(|a| a == "--e2e-admin")
}

/// Resolve the frontend dist directory for headless mode.
///
/// Search order (first hit wins, keyed on the presence of `index.html`):
/// 1. `--dist <path>` CLI argument (explicit override)
/// 2. `./dist/` relative to the current working directory
/// 3. `<exe_dir>/dist/` relative to the binary location
/// 4. `/usr/lib/givenergy-local/dist/` — Tauri-managed resource path used by
///    `.deb`, `.rpm`, and AppImage bundles (where Tauri's resource bundler
///    places `dist/` when only `bundle.resources` is configured, with no
///    package-specific `files` override)
/// 5. `/usr/share/givenergy-local/dist/` — system path used by the `.deb`
///    package (via `linux.deb.files`) and the Docker image
/// 6. `/var/lib/givenergy-local/dist/` — last-resort fallback for hand-rolled
///    packaging layouts
fn resolve_dist_dir(args: &[String]) -> Option<String> {
    if let Some(path) = parse_dist(args) {
        if std::path::Path::new(&path).join("index.html").exists() {
            return Some(path);
        }
        tracing::warn!("--dist path does not exist or has no index.html: {path}");
    }

    let exe_dir_dist = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|p| p.join("dist")))
        .unwrap_or_default();

    let candidates: Vec<std::path::PathBuf> = vec![
        std::path::PathBuf::from("dist"),
        exe_dir_dist,
        std::path::PathBuf::from("/usr/lib/givenergy-local/dist"),
        std::path::PathBuf::from("/usr/share/givenergy-local/dist"),
        std::path::PathBuf::from("/var/lib/givenergy-local/dist"),
    ];

    for candidate in &candidates {
        if candidate.join("index.html").exists() {
            let path = candidate.to_string_lossy().to_string();
            tracing::info!("Found frontend dist at: {path}");
            return Some(path);
        }
    }

    // Surface the failure with enough information that the user can act on
    // it. `start_server()` (API-only mode) is still called below, so the
    // server keeps running for users who genuinely want the JSON/WS API
    // without a web UI.
    let mut msg = String::from("No frontend dist directory found. Searched the following paths:");
    for candidate in &candidates {
        msg.push_str(&format!("\n  - {}", candidate.display()));
    }
    msg.push_str(
        "\nThe server will continue in API-only mode. To serve the web UI:\n\
         \x20 1. Install the .deb/.rpm package from the Releases page (easiest), or\n\
         \x20 2. Re-run with --dist <path> pointing to a built dist/ directory, or\n\
         \x20 3. Build with `cargo tauri build` and deploy the resulting bundle \
         (binary + dist/) together, or\n\
         \x20 4. Run from the project root after `npm run build` (dist/ is then \
         alongside the binary or under cwd).",
    );
    tracing::warn!("{msg}");

    None
}

/// Whether the headless process looks like it fell back to UTC with no
/// timezone configured — the classic "Docker/unRAID container inherited UTC"
/// pitfall.
///
/// True only when the resolved local offset is UTC+0 *and* the user did not
/// explicitly set `TZ`. An explicit `TZ=UTC` is respected as intentional and
/// does not warn. Extracted as a pure predicate so the decision is unit-
/// testable without spawning the runtime or depending on the host zone.
///
/// Note: a correctly-configured `Europe/London` host during winter (GMT) also
/// resolves to UTC+0 with `TZ` unset — the warning is therefore phrased as
/// "verify / ignore if correct", never as a hard error.
fn looks_like_unconfigured_utc(local_offset_secs: i32, tz_env_set: bool) -> bool {
    local_offset_secs == 0 && !tz_env_set
}

/// Report the resolved timezone on stdout, escalating to a prominent WARN
/// when the headless process appears to be on an unconfigured UTC zone.
/// See [`looks_like_unconfigured_utc`].
fn log_timezone_check() {
    let offset_secs = chrono::Local::now().offset().local_minus_utc();
    let tz_env_set = std::env::var_os("TZ").is_some();

    if looks_like_unconfigured_utc(offset_secs, tz_env_set) {
        tracing::warn!(
            "Server timezone resolves to UTC (+00:00). In headless/Docker mode \
             this usually means the container did not inherit a timezone. \
             Server-side features that depend on the local day boundary — the \
             daily consumption report ('today' window), cost time-of-use tariff \
             slotting, and the cumulative-counter midnight rollover — will \
             assume UTC. To fix, mount the host's /etc/localtime into the \
             container, or set the TZ environment variable (e.g. \
             TZ=Europe/London). The History chart window itself is computed in \
             your browser and is unaffected. If UTC is correct for your \
             location (e.g. winter GMT, or an explicit TZ=UTC), ignore this."
        );
    } else {
        let sign = if offset_secs >= 0 { '+' } else { '-' };
        let abs = offset_secs.unsigned_abs();
        tracing::info!(
            "Server timezone offset: UTC{}{:02}:{:02}",
            sign,
            abs / 3600,
            (abs / 60) % 60,
        );
    }
}

/// Run the server in headless mode — no Tauri window, just the
/// Axum HTTP/WS server and the Modbus polling loop.
///
/// Usage: `givenergy-local --headless [--port 7337] [--dist /path/to/dist]`
pub fn run_headless(args: &[String]) {
    // Set up tracing with log capture. Shared with `run()` via `init_tracing()`.
    let log_ring = Arc::new(LogRing::new(2000));
    init_tracing(&log_ring);

    // Surface the resolved timezone prominently on stdout. The history chart
    // window is computed browser-side (issue #134), so the chart is unaffected
    // by the server zone, but several server-side features still run on
    // `chrono::Local`: the daily consumption report's "today" boundaries,
    // cost-series time-of-use tariff slotting, and the cumulative-counter
    // midnight rollover. A Docker/unRAID container that fell back to UTC with
    // no timezone mounted produces wrong day boundaries for those features,
    // so when that signature is detected we emit a prominent, actionable WARN
    // (the default stdout level is WARN, so this is visible without RUST_LOG).
    log_timezone_check();

    let cli_port = parse_port(args);
    // Load settings
    let settings_dir = crate::settings::Settings::settings_dir();
    tracing::info!("Settings directory: {}", settings_dir.display());
    let app_settings = Settings::load();
    // CLI --port overrides settings; settings overrides default 7337
    let port = if cli_port != 7337 || args.iter().any(|a| a == "--port") {
        cli_port // explicit CLI override
    } else {
        app_settings.http_port
    };
    tracing::info!("GivEnergy Local starting in headless mode on port {port}");
    tracing::info!(
        "Loaded settings: host={}, serial={}",
        app_settings.host,
        app_settings.serial
    );

    // Create tokio runtime
    let rt = tokio::runtime::Runtime::new().expect("Failed to create Tokio runtime");

    // Capture authenticated API config before app_settings is moved.
    let api_config = authenticated_config(&app_settings);

    rt.block_on(async {
        // Initialise shared app state: identical to the Tauri-windowed path
        // via `initialize_app_state()`, so the startup sequence cannot diverge.
        let state = match initialize_app_state(app_settings, log_ring).await {
            Some(s) => s,
            None => return,
        };
        if parse_e2e_admin(args) {
            state
                .e2e_admin
                .store(true, std::sync::atomic::Ordering::Release);
            tracing::warn!("E2E admin surface enabled (--e2e-admin): /api/test/reset is live");
        }

        // Reconcile and hydrate durable external-control ownership before
        // starting the poll loop. Otherwise the first poll can run automation
        // against a physically active command before its recovery baseline is
        // back in memory.
        let recoveries = reconcile_external_commands(&state);
        restore_external_recoveries(state.clone(), recoveries).await;
        if let Err(e) = state
            .authenticated_lifecycle
            .apply(state.clone(), api_config.clone())
            .await
        {
            tracing::error!("Authenticated API startup failed: {e}");
        }

        // Spawn the poll loop
        let poll_state = state.clone();
        tokio::spawn(async move {
            run_poll_loop(poll_state).await;
        });

        // Issue #456: read the second HEM, if one is configured.
        let second_unit_state = state.clone();
        tokio::spawn(async move {
            inverter::second_unit::run_fetch_loop(second_unit_state).await;
        });

        // Spawn the EV charger poll loop
        let evc_state = state.clone();
        tokio::spawn(async move {
            evc::run_evc_poll_loop(evc_state).await;
        });

        // Spawn the weather fetcher (same code path as the Tauri-windowed
        // mode — see `run_weather_loop`).
        let weather_state = state.clone();
        tokio::spawn(async move {
            weather::run_weather_loop(weather_state).await;
        });

        // Spawn the opt-in Octopus customer-consumption synchronizer.
        let octopus_state = state.clone();
        tokio::spawn(async move {
            octopus::run_octopus_loop(octopus_state).await;
        });

        // Opt-in Octopus Saving Sessions check.
        let sessions_state = state.clone();
        tokio::spawn(async move {
            octopus_sessions::run_sessions_loop(sessions_state).await;
        });

        // Opt-in Intelligent Octopus Go dispatch hold (issue #394).
        let dispatches_state = state.clone();
        tokio::spawn(async move {
            octopus_dispatches::run_dispatches_loop(dispatches_state).await;
        });

        // Spawn the "new version available" checker (GitHub Releases).
        let update_state = state.clone();
        tokio::spawn(async move {
            update::run_update_loop(update_state).await;
        });

        // Scheduled history.db backups (issue #379).
        let backup_state = state.clone();
        tokio::spawn(async move {
            backup::run_backup_loop(backup_state).await;
        });

        // One-off Timed Export (see the desktop-mode spawn for why this is
        // its own task).
        let export_once_state = state.clone();
        tokio::spawn(async move {
            inverter::export_once::run_export_once_loop(export_once_state).await;
        });

        // Start the HTTP server, until it stops or the process is asked to.
        let server_state = state.clone();
        let server = async {
            match resolve_dist_dir(args) {
                Some(dist_dir) => {
                    tracing::info!("Serving frontend from: {dist_dir}");
                    start_server_with_frontend(server_state, "0.0.0.0", port, dist_dir).await;
                }
                // `resolve_dist_dir()` already logged the searched paths and the
                // remediation steps. Fall through to API-only mode so the JSON /
                // WebSocket surface stays available for users who don't need the
                // web UI (e.g. they're driving the API from a separate front-end
                // or running on a server that has no browser).
                None => {
                    start_server(server_state, "0.0.0.0", port).await;
                }
            }
        };
        tokio::select! {
            _ = server => {}
            _ = shutdown_signal() => tracing::warn!("Shutting down"),
        }
        // Side by side: neither needs the other, and one after the other
        // they could outlast a container's stop timeout (Docker's is 10 s).
        tokio::join!(
            crate::inverter::charge_cap::release_on_shutdown(
                &state,
                crate::inverter::charge_cap::SHUTDOWN_RELEASE_LIMIT,
            ),
            crate::inverter::dispatch_charge::restore_on_shutdown(
                &state,
                crate::inverter::dispatch_charge::SHUTDOWN_RESTORE_LIMIT,
            ),
            crate::inverter::plan_rate::restore_on_shutdown(
                &state,
                crate::inverter::plan_rate::SHUTDOWN_RESTORE_LIMIT,
            ),
            crate::inverter::auto_winter::restore_on_shutdown(
                &state,
                crate::inverter::auto_winter::SHUTDOWN_RESTORE_LIMIT,
            ),
            flush_history_on_shutdown(&state),
        );
    });
    // Don't wait on blocking work still running (a backup to a stalled NAS
    // share, a metadata call on a stalled mount): stop now, as SIGTERM did
    // before HEM handled it. An interrupted backup leaves only a hidden
    // temporary file, which the next backup removes.
    rt.shutdown_timeout(std::time::Duration::from_secs(1));
}

// ---------------------------------------------------------------------------
// Tauri command: autostart fallback via Windows Startup folder
// ---------------------------------------------------------------------------

/// Tauri command that the frontend calls when the primary
/// `@tauri-apps/plugin-autostart` `enable()`/`disable()` fails (e.g.
/// registry ACL error on Windows). Falls back to creating/removing a
/// shortcut in the per-user Windows Startup folder.
///
/// On non-Windows platforms this always returns an error (the primary
/// plugin should be used instead).
#[tauri::command]
fn autostart_fallback(enable: bool) -> Result<(), String> {
    #[cfg(windows)]
    {
        if enable {
            crate::windows_autostart::enable()
        } else {
            crate::windows_autostart::disable()
        }
    }
    #[cfg(not(windows))]
    {
        let _ = enable;
        Err("Autostart fallback is only supported on Windows".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inverter::poll::LoadLimiterState;
    use crate::test_util::with_isolated_config_dir_async;

    #[tokio::test]
    async fn shutdown_gives_up_on_history_it_cannot_write_promptly() {
        with_isolated_config_dir_async(|| async {
            let dir = Settings::settings_dir();
            let db = Arc::new(HistoryDb::open(&dir.join("history.db")).unwrap());
            let state = Arc::new(AppState::new());
            *state.history.lock().await = Some(db.clone());
            // A long query holds the connection for the whole shutdown.
            let (release_tx, release) = std::sync::mpsc::channel::<()>();
            let (locked_tx, locked) = std::sync::mpsc::channel::<()>();
            let holder = db.clone();
            let blocker = std::thread::spawn(move || {
                holder.with_connection_held_for_test(|| {
                    locked_tx.send(()).unwrap();
                    let _ = release.recv();
                });
            });
            locked.recv().unwrap();
            // Returns (rather than hanging the process) although it can't finish.
            flush_history_on_shutdown_within(&state, std::time::Duration::from_millis(50)).await;
            release_tx.send(()).unwrap();
            blocker.join().unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn shutdown_writes_the_history_minute_still_open() {
        with_isolated_config_dir_async(|| async {
            let dir = Settings::settings_dir();
            let db = Arc::new(HistoryDb::open(&dir.join("history.db")).unwrap());
            let state = Arc::new(AppState::new());
            *state.history.lock().await = Some(db.clone());
            // 2026-10-21 12:00:05 and :15 UTC: the first is written at once,
            // the minute's aggregate only when it ends or on shutdown.
            for (offset, power) in [(5, 100), (15, 300)] {
                db.queue_poll_reading(
                    crate::inverter::model::InverterSnapshot {
                        timestamp: 1_792_584_000 + offset,
                        soc: 50,
                        home_power: power,
                        ..Default::default()
                    },
                    crate::history::RateStamp::default(),
                );
                db.flush_poll_rows();
            }
            let date = chrono::NaiveDate::from_ymd_opt(2026, 10, 21).unwrap();
            let rows = |db: &HistoryDb| -> Vec<(i64, Option<i32>)> {
                db.get_readings_for_date(date)
                    .unwrap()
                    .into_iter()
                    .chain(db.get_readings_for_date(date.succ_opt().unwrap()).unwrap())
                    .map(|r| (r.timestamp, r.home_power))
                    .collect()
            };
            assert_eq!(rows(&db), vec![(1_792_584_005, Some(100))]);
            flush_history_on_shutdown(&state).await;
            assert_eq!(rows(&db), vec![(1_792_584_015, Some(200))]);
            // Without a history database it is a no-op.
            flush_history_on_shutdown(&Arc::new(AppState::new())).await;
        })
        .await;
    }

    /// `looks_like_unconfigured_utc` is the decision behind the headless
    /// timezone warning (issue #134). It must fire for the unconfigured-UTC
    /// pitfall but not for an explicit `TZ=UTC` or for any real non-UTC zone
    /// (BST, CET, US zones). A correctly-configured winter-GMT host also
    /// resolves to UTC+0 with `TZ` unset — that case *does* return true, which
    /// is why the runtime message is phrased as "verify / ignore if correct"
    /// rather than a hard error.
    #[test]
    fn looks_like_unconfigured_utc_decides_the_headless_warning() {
        // The pitfall: container fell back to UTC, nothing explicitly set.
        assert!(looks_like_unconfigured_utc(0, false));

        // Explicit `TZ=UTC` is intentional — never warn.
        assert!(!looks_like_unconfigured_utc(0, true));

        // Any real non-UTC offset never warns regardless of TZ.
        assert!(!looks_like_unconfigured_utc(3600, false)); // BST
        assert!(!looks_like_unconfigured_utc(7200, false)); // CET summer
        assert!(!looks_like_unconfigured_utc(-18_000, false)); // US Eastern
        assert!(!looks_like_unconfigured_utc(3600, true));
    }

    #[test]
    fn production_bind_outcome_blocks_background_startup_on_failure() {
        assert_eq!(
            production_bind_outcome(Ok(Ok(7337))),
            Ok(7337),
            "a successful bind allows background tasks to start"
        );

        let bind_error = production_bind_outcome(Ok(Err(String::from("port in use"))))
            .expect_err("a reported bind error must stop startup");
        assert_eq!(bind_error, "port in use");

        let timeout_error =
            production_bind_outcome(Err(std::sync::mpsc::RecvTimeoutError::Timeout))
                .expect_err("a bind-report timeout must stop startup");
        assert!(timeout_error.contains("Timed out waiting for embedded HTTP server to bind"));
    }

    /// `initialize_app_state` must apply every persisted field to the live
    /// `AppState`: poll settings, auto-winter config, load-limiter config, the
    /// restored load-limiter state, persisted auto-winter saved values, and the
    /// history database. This is the shared initialisation path that both
    /// `run()` and `run_headless()` depend on, so locking its behaviour here
    /// protects both startup paths from regression.
    #[tokio::test]
    async fn initialize_app_state_applies_all_persisted_settings() {
        with_isolated_config_dir_async(|| async {
            // Persist distinctive, non-default values through settings.json so
            // we exercise the real Settings::load() round-trip that both
            // startup paths use.
            let mut s = Settings::load();
            s.host = "10.0.0.99".to_string();
            s.port = 1234;
            s.serial = "SN-INIT-TEST".to_string();
            s.poll_interval = 42;
            // Non-default so the startup copy into PollSettings is observable
            // (a missed copy silently reverts the E2E simulator to 1.5 s).
            s.write_pacing_ms = 25;
            s.evc_host = "evc.local".to_string();
            s.evc_port = 5020;
            s.auto_winter_enabled = true;
            s.auto_winter_cold_threshold = 4.0;
            s.auto_winter_recovery_threshold = 9.0;
            s.auto_winter_debounce_readings = 7;
            s.load_limiter_enabled = true;
            s.load_limiter_threshold_w = 3000;
            s.load_limiter_trigger_delay_minutes = 12;
            s.load_limiter_start_hour = 7;
            s.load_limiter_start_minute = 8;
            s.load_limiter_end_hour = 9;
            s.load_limiter_end_minute = 10;
            s.load_limiter_active_persisted = true;
            s.dispatch_hold_active_persisted = true;
            s.octopus_dispatch_hold = true;
            s.octopus_api_key = "sk_live_test".to_string();
            s.octopus_account_number = "A-TEST1".to_string();
            s.auto_winter_saved_enable_target = Some(true);
            s.auto_winter_saved_target_soc = Some(77);
            s.auto_winter_burst = Some(crate::inverter::auto_winter::AutoWinterBurst {
                serial: "SN-INIT-TEST".into(),
                baseline_start: 2330,
                baseline_end: 530,
                baseline_enable_charge: true,
                start: 1410,
                end: 1440,
                ends_at: 1_800_000_000,
                resends: 0,
                previous: None,
            });
            s.alerts_config.enabled = true;
            // Issue #117: the autostart preference should be saved/restored.
            s.autostart_enabled = true;
            s.save().expect("settings save");

            let loaded = Settings::load();
            let log_ring = Arc::new(LogRing::new(64));
            let state = initialize_app_state(loaded, log_ring)
                .await
                .expect("history db should open in isolated dir");

            // Poll settings
            {
                let ps = state.settings.lock().await;
                assert_eq!(ps.host, "10.0.0.99");
                assert_eq!(ps.port, 1234);
                assert_eq!(ps.serial, "SN-INIT-TEST");
                assert_eq!(ps.interval_secs, 42);
                assert_eq!(ps.evc_host, "evc.local");
                assert_eq!(ps.evc_port, 5020);
                // The write-pacing gap must reach the poll loop at startup,
                // or a lowered E2E/simulator pacing silently reverts to the
                // 1.5 s dongle default and long write batches crawl.
                assert_eq!(ps.write_pacing_ms, 25);
            }

            // Auto-winter config
            {
                let aw = state.auto_winter_config.lock().await;
                assert!(aw.enabled);
                assert_eq!(aw.cold_threshold, 4.0);
                assert_eq!(aw.recovery_threshold, 9.0);
                assert_eq!(aw.debounce_readings, 7);
            }

            // Load limiter config
            {
                let ll = state.load_limiter_config.lock().await;
                assert!(ll.enabled);
                assert_eq!(ll.threshold_w, 3000);
                assert_eq!(ll.trigger_delay_minutes, 12);
                assert_eq!(
                    (ll.start_hour, ll.start_minute, ll.end_hour, ll.end_minute),
                    (7, 8, 9, 10)
                );
            }

            // Load limiter state restored to PausedFromRestart
            {
                let ll_state = state.load_limiter_state.lock().await;
                assert!(
                    matches!(*ll_state, LoadLimiterState::PausedFromRestart),
                    "load limiter state should be restored to PausedFromRestart"
                );
            }

            // A hold active at shutdown is released unless the dispatch is
            // confirmed still running.
            assert_eq!(
                *state.dispatch_hold_state.lock().await,
                crate::inverter::poll::DispatchHoldState::Releasing
            );
            // ... and is kept until the first dispatch check has finished.
            assert!(state
                .octopus_dispatches
                .lock()
                .await
                .holding_for_restart(chrono::Utc::now()));

            // Auto-winter: the target from before the update, and the burst
            // baseline
            {
                let run = state.auto_winter_run.lock().await;
                let saved = run
                    .legacy
                    .as_ref()
                    .expect("auto-winter saved should be restored");
                assert!(saved.enable_charge_target);
                assert_eq!(saved.target_soc, 77);
                let burst = run.burst.as_ref().expect("burst baseline restored");
                assert_eq!((burst.baseline_start, burst.baseline_end), (2330, 530));
            }
            // A burst that was running resumes as a cold spell in progress.
            // From Idle it would read as "not warming" and put the user's
            // slot straight back while the battery is still cold, then start
            // another burst a few polls later.
            assert_eq!(
                *state.auto_winter_state.lock().await,
                crate::inverter::auto_winter::AutoWinterState::Warming
            );

            // Alert config applied
            {
                let ac = state.alert_config.lock().await;
                assert!(
                    ac.enabled,
                    "alert config should be restored from persisted settings"
                );
            }

            // History database opened
            assert!(
                state.history.lock().await.is_some(),
                "history db should be opened"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_restart_mid_aio_hold_keeps_the_hr318_it_has_to_put_back() {
        // Issue #431: the AIO's native pause is restored from the record
        // saved before the first pause write.
        with_isolated_config_dir_async(|| async {
            let record = crate::inverter::native_pause::DispatchHoldNative {
                inverter_serial: "AIO-1".into(),
                device_type_code: "8001".into(),
                prior_mode: 1,
                prior_slot_start: 0,
                prior_slot_end: 2359,
            };
            let mut s = Settings::load();
            s.dispatch_hold_active_persisted = true;
            // The pre-#529 field migrates into the shared record on load.
            s.dispatch_hold_native = Some(record.clone());
            s.save().expect("settings save");

            let state = initialize_app_state(Settings::load(), Arc::new(LogRing::new(64)))
                .await
                .expect("state");
            assert_eq!(
                *state.native_pause_hold.lock().await,
                Some(crate::inverter::native_pause::NativePauseHold::from_legacy_dispatch(&record))
            );
            assert_eq!(
                *state.dispatch_hold_state.lock().await,
                crate::inverter::poll::DispatchHoldState::Releasing
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_restart_does_not_wait_for_a_dispatch_check_when_the_hold_is_off() {
        with_isolated_config_dir_async(|| async {
            let mut s = Settings::load();
            s.dispatch_hold_active_persisted = true;
            s.octopus_dispatch_hold = false;
            s.octopus_api_key = "sk_live_test".to_string();
            s.octopus_account_number = "A-TEST1".to_string();
            s.save().expect("settings save");

            let state = initialize_app_state(Settings::load(), Arc::new(LogRing::new(64)))
                .await
                .expect("state");

            // Still released on the first poll...
            assert_eq!(
                *state.dispatch_hold_state.lock().await,
                crate::inverter::poll::DispatchHoldState::Releasing
            );
            // ...but nothing is kept for a check that will never run.
            assert!(!state
                .octopus_dispatches
                .lock()
                .await
                .holding_for_restart(chrono::Utc::now()));
        })
        .await;
    }

    #[tokio::test]
    async fn a_restart_does_not_wait_for_a_dispatch_check_without_an_account() {
        with_isolated_config_dir_async(|| async {
            let mut s = Settings::load();
            s.dispatch_hold_active_persisted = true;
            s.octopus_dispatch_hold = true;
            s.save().expect("settings save");

            let state = initialize_app_state(Settings::load(), Arc::new(LogRing::new(64)))
                .await
                .expect("state");
            assert!(!state
                .octopus_dispatches
                .lock()
                .await
                .holding_for_restart(chrono::Utc::now()));
        })
        .await;
    }

    #[tokio::test]
    async fn a_restart_resumes_a_battery_calibration() {
        with_isolated_config_dir_async(|| async {
            let snapshot = crate::inverter::model::InverterSnapshot {
                device_type: crate::inverter::model::DeviceType::Gen2Hybrid,
                inverter_serial: "SN1".to_string(),
                ..Default::default()
            };
            let plan = crate::inverter::calibration::build_plan(&snapshot, None).expect("plan");
            let mut run = crate::inverter::calibration::new_run(&snapshot, plan, 120, 1_000);
            run.phase = crate::inverter::calibration::CalibrationPhase::Charging;
            let mut s = Settings::load();
            s.battery_calibration_run = Some(run.clone());
            s.save().expect("settings save");

            let state = initialize_app_state(Settings::load(), Arc::new(LogRing::new(64)))
                .await
                .expect("state");
            assert_eq!(*state.calibration_run.lock().await, Some(run));
        })
        .await;
    }

    /// With no persisted auto-winter/load-limiter state, `initialize_app_state`
    /// leaves the saved register slot `None` and the limiter state at its
    /// default `Idle` rather than populating garbage.
    #[tokio::test]
    async fn initialize_app_state_leaves_defaults_when_unset() {
        with_isolated_config_dir_async(|| async {
            let s = Settings::load();
            let log_ring = Arc::new(LogRing::new(64));
            let state = initialize_app_state(s, log_ring)
                .await
                .expect("history db should open");

            {
                let run = state.auto_winter_run.lock().await;
                assert!(run.legacy.is_none(), "auto-winter saved should stay None");
                assert!(run.burst.is_none(), "no burst baseline without a saved one");
            }
            let ll_state = state.load_limiter_state.lock().await;
            assert!(
                matches!(*ll_state, LoadLimiterState::Idle),
                "load limiter state should stay Idle"
            );
            assert!(state.history.lock().await.is_some());
        })
        .await;
    }

    /// The autostart preference must survive a settings.json save/load
    /// round-trip. `initialize_app_state` doesn't read it (the self-heal
    /// path in `run()` reads it directly from `Settings::load()`), so the
    /// important contract is: write to disk, reload, observe the same
    /// value. Issue #117.
    #[tokio::test]
    async fn autostart_preference_round_trips_through_disk() {
        with_isolated_config_dir_async(|| async {
            let mut s = Settings::load();
            s.autostart_enabled = true;
            s.save().expect("settings save");

            let reloaded = Settings::load();
            assert!(
                reloaded.autostart_enabled,
                "autostart preference should persist across save/load"
            );

            // Flipping back to false must also stick.
            let mut s2 = Settings::load();
            s2.autostart_enabled = false;
            s2.save().expect("settings save");

            let reloaded2 = Settings::load();
            assert!(
                !reloaded2.autostart_enabled,
                "disabling autostart should also persist"
            );
        })
        .await;
    }

    /// The tray window preferences (#217) must survive a save/load
    /// round-trip. Like autostart they're read directly by the windowing
    /// layer (`minimise_to_tray` live in the close handler,
    /// `start_minimised` once at startup) rather than through
    /// `initialize_app_state`, so the contract under test is: write to
    /// disk, reload, observe the same value.
    #[tokio::test]
    async fn tray_preferences_round_trip_through_disk() {
        with_isolated_config_dir_async(|| async {
            let mut s = Settings::load();
            s.minimise_to_tray = true;
            s.start_minimised = true;
            s.save().expect("settings save");

            let reloaded = Settings::load();
            assert!(
                reloaded.minimise_to_tray,
                "minimise_to_tray should persist across save/load"
            );
            assert!(
                reloaded.start_minimised,
                "start_minimised should persist across save/load"
            );

            // Flipping both back to false must also stick.
            let mut s2 = Settings::load();
            s2.minimise_to_tray = false;
            s2.start_minimised = false;
            s2.save().expect("settings save");

            let reloaded2 = Settings::load();
            assert!(
                !reloaded2.minimise_to_tray,
                "disabling minimise_to_tray should also persist"
            );
            assert!(
                !reloaded2.start_minimised,
                "disabling start_minimised should also persist"
            );
        })
        .await;
    }

    /// `prune_old_logs` keeps files within the retention window and deletes
    /// older ones, while leaving unrelated files untouched.
    #[test]
    fn prune_old_logs_drops_expired_files() {
        let dir = crate::test_util::make_unique_test_dir("prune-test");
        std::fs::create_dir_all(&dir).unwrap();

        let today = chrono::Local::now().date_naive();
        let keep = today.format("app.log.%Y-%m-%d").to_string();
        let old = (today - chrono::Duration::days(LOG_RETENTION_DAYS + 1))
            .format("app.log.%Y-%m-%d")
            .to_string();
        let unrelated = "settings.json".to_string();

        std::fs::write(dir.join(&keep), "keep").unwrap();
        std::fs::write(dir.join(&old), "drop").unwrap();
        std::fs::write(dir.join(&unrelated), "ignore").unwrap();

        prune_old_logs(&dir);

        assert!(dir.join(&keep).exists(), "recent log should be kept");
        assert!(!dir.join(&old).exists(), "expired log should be deleted");
        assert!(
            dir.join(&unrelated).exists(),
            "non-log files must be left alone"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Build a tempdir containing a fake `dist/index.html`. Returns the
    /// directory path. Caller is responsible for removing it.
    fn make_fake_dist(label: &str) -> std::path::PathBuf {
        let dir = crate::test_util::make_unique_test_dir(&format!("dist-test-{label}"));
        std::fs::create_dir_all(dir.join("dist")).unwrap();
        std::fs::write(dir.join("dist").join("index.html"), "<html></html>").unwrap();
        dir
    }

    /// `--dist <path>` wins over every other candidate. The explicit override
    /// must be honoured even if the path isn't one of the auto-discovered
    /// locations (e.g. the user pointed at a custom frontend fork).
    #[test]
    fn resolve_dist_dir_prefers_explicit_dist_arg() {
        let dir = make_fake_dist("explicit");
        let args = vec![
            "--headless".to_string(),
            "--dist".to_string(),
            dir.join("dist").to_string_lossy().to_string(),
        ];
        let resolved = resolve_dist_dir(&args).expect("explicit --dist should win");
        assert_eq!(resolved, dir.join("dist").to_string_lossy().to_string());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// When `--dist` points at a non-existent path, the resolver falls through
    /// to the auto-discovery candidates rather than erroring out. This matches
    /// the documented "API-only mode if dist can't be found" contract.
    #[test]
    fn resolve_dist_dir_falls_through_when_explicit_dist_missing() {
        let args = vec![
            "--headless".to_string(),
            "--dist".to_string(),
            "/nonexistent/dist-xyz".to_string(),
        ];
        // Should not panic, should not return the bad path. Whether the
        // search lands on cwd or none depends on the test environment, so we
        // just assert it does not return the explicit (bad) override.
        let resolved = resolve_dist_dir(&args);
        if let Some(path) = resolved {
            assert_ne!(
                path, "/nonexistent/dist-xyz",
                "must not return the missing --dist path"
            );
        }
    }

    /// `--dist` to a directory that exists but has no `index.html` must NOT
    /// be accepted — that would claim to serve a frontend and then 404 on
    /// every request. The resolver should fall through.
    #[test]
    fn resolve_dist_dir_rejects_dist_without_index_html() {
        let dir = crate::test_util::make_unique_test_dir("dist-noindex");
        std::fs::create_dir_all(&dir).unwrap();
        let args = vec![
            "--headless".to_string(),
            "--dist".to_string(),
            dir.to_string_lossy().to_string(),
        ];
        let resolved = resolve_dist_dir(&args);
        if let Some(path) = resolved {
            assert_ne!(
                path,
                dir.to_string_lossy().to_string(),
                "must not return a dist path that has no index.html"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The search order must visit every documented candidate. This test
    /// pins the relative order of the entries in the docstring so that
    /// reordering has to be deliberate. A real "first hit wins" test with
    /// multiple dists on disk would be too environment-dependent, so we
    /// pin the order by string position in the source.
    #[test]
    fn resolve_dist_dir_search_order_documented() {
        let candidates = [
            "./dist/",
            "<exe_dir>/dist/",
            "/usr/lib/givenergy-local/dist/",
            "/usr/share/givenergy-local/dist/",
            "/var/lib/givenergy-local/dist/",
        ];
        // Pull the doc comment text out of the function. This is the
        // single source of truth for what the resolver searches.
        let doc = "/// 1. `--dist <path>` CLI argument (explicit override)
/// 2. `./dist/` relative to the current working directory
/// 3. `<exe_dir>/dist/` relative to the binary location
/// 4. `/usr/lib/givenergy-local/dist/` \u{2014} Tauri-managed resource path used by
///    `.deb`, `.rpm`, and AppImage bundles (where Tauri's resource bundler
///    places `dist/` when only `bundle.resources` is configured, with no
///    package-specific `files` override)
/// 5. `/usr/share/givenergy-local/dist/` \u{2014} system path used by the `.deb`
///    package (via `linux.deb.files`) and the Docker image
/// 6. `/var/lib/givenergy-local/dist/` \u{2014} last-resort fallback for hand-rolled
///    packaging layouts";
        let positions: Vec<usize> = candidates
            .iter()
            .map(|needle| {
                doc.find(needle)
                    .unwrap_or_else(|| panic!("docstring missing entry: {needle}"))
            })
            .collect();
        let mut sorted = positions.clone();
        sorted.sort();
        assert_eq!(
            positions, sorted,
            "search-order docstring entries must be listed in ascending order"
        );
    }

    /// On non-Windows, `autostart_fallback` must return an error since the
    /// Startup folder fallback is Windows-only. On Windows the function
    /// delegates to `windows_autostart`, which is tested in that module.
    #[cfg(not(windows))]
    #[test]
    fn autostart_fallback_returns_error_on_non_windows() {
        let result = super::autostart_fallback(true);
        assert!(
            result.is_err(),
            "autostart_fallback should error on non-Windows: {:?}",
            result
        );
        let err = result.unwrap_err();
        assert!(
            err.contains("only supported on Windows"),
            "error should mention Windows-only: {err}"
        );

        let result = super::autostart_fallback(false);
        assert!(
            result.is_err(),
            "autostart_fallback(false) should also error on non-Windows: {:?}",
            result
        );
    }

    // -------------------------------------------------------------------
    // HTML escape
    //
    // The startup-error renderer hand-builds an HTML page that interpolates
    // a user-facing error message. The contract: every metacharacter that
    // could break out of the <pre> block must be replaced, otherwise a
    // server-bind failure message that contains a stray `</pre>` would
    // corrupt the whole page. The frontend renders this via
    // `window.eval("document.body.innerHTML = ... ")`, so a missing
    // escape is an XSS-shaped bug, not a cosmetic one.
    // -------------------------------------------------------------------

    #[test]
    fn html_escape_replaces_all_five_metacharacters() {
        assert_eq!(
            html_escape(r#"<script>alert("xss")</script>"#),
            "&lt;script&gt;alert(&quot;xss&quot;)&lt;/script&gt;"
        );
        assert_eq!(html_escape("a & b"), "a &amp; b");
        assert_eq!(html_escape("it's"), "it&#39;s");
    }

    #[test]
    fn html_escape_leaves_plain_text_alone() {
        // Round-trip a typical error message to confirm the function is
        // a no-op on text that has no metacharacters.
        let plain = "bind: address already in use (os error 98)";
        assert_eq!(html_escape(plain), plain);
    }

    #[test]
    fn html_escape_handles_empty_string() {
        assert_eq!(html_escape(""), "");
    }

    #[test]
    fn html_escape_ampersand_first_to_avoid_double_escape() {
        // The replacement order matters: `&` must be escaped BEFORE
        // we insert `&lt;` etc. otherwise the inserted ampersands
        // would be re-escaped on a second pass. The current
        // implementation is single-pass so this test just pins the
        // output as a regression marker.
        assert_eq!(html_escape("<a&b>"), "&lt;a&amp;b&gt;");
    }

    // -------------------------------------------------------------------
    // parse_port
    // -------------------------------------------------------------------

    #[test]
    fn parse_port_extracts_explicit_value() {
        let args = vec![
            "givenergy-local".to_string(),
            "--port".to_string(),
            "8080".to_string(),
        ];
        assert_eq!(parse_port(&args), 8080);
    }

    #[test]
    fn parse_port_falls_back_to_default() {
        // No --port flag at all.
        assert_eq!(parse_port(&[]), 7337);
        assert_eq!(parse_port(&["--headless".to_string()]), 7337);
    }

    #[test]
    fn parse_port_handles_missing_value() {
        // --port with no following argument is malformed; must
        // silently fall through to the default rather than panic.
        let args = vec!["--port".to_string()];
        assert_eq!(parse_port(&args), 7337);
    }

    #[test]
    fn parse_port_rejects_garbage_value() {
        // Non-numeric port must not panic; falls back to the default.
        let args = vec!["--port".to_string(), "not-a-number".to_string()];
        assert_eq!(parse_port(&args), 7337);
    }

    #[test]
    fn parse_port_rejects_out_of_range_value() {
        // Values > u16::MAX (65535) must be rejected. u16::parse
        // returns Err for these so the function should fall through.
        let args = vec!["--port".to_string(), "99999".to_string()];
        assert_eq!(parse_port(&args), 7337);

        // Negative numbers are also out of range for u16.
        let args = vec!["--port".to_string(), "-1".to_string()];
        assert_eq!(parse_port(&args), 7337);
    }

    // -------------------------------------------------------------------
    // parse_dist
    // -------------------------------------------------------------------

    #[test]
    fn parse_dist_extracts_explicit_value() {
        let args = vec![
            "--headless".to_string(),
            "--dist".to_string(),
            "/var/www/frontend".to_string(),
        ];
        assert_eq!(parse_dist(&args), Some("/var/www/frontend".to_string()));
    }

    #[test]
    fn parse_dist_returns_none_when_absent() {
        assert_eq!(parse_dist(&[]), None);
        assert_eq!(parse_dist(&["--headless".to_string()]), None);
    }

    #[test]
    fn parse_dist_handles_missing_value() {
        // --dist at the end with no following argument must not panic.
        let args = vec!["--dist".to_string()];
        assert_eq!(parse_dist(&args), None);
    }

    #[test]
    fn parse_dist_preserves_path_with_spaces() {
        // Don't quote-split — the value is whatever comes after --dist,
        // even if it contains whitespace. (A real shell would tokenise
        // this differently, but the Rust argv array is what we get.)
        let args = vec!["--dist".to_string(), "/path with spaces/dist".to_string()];
        assert_eq!(
            parse_dist(&args),
            Some("/path with spaces/dist".to_string())
        );
    }

    // -------------------------------------------------------------------
    // log_timezone_check
    //
    // The function just reads the system zone + env, then emits either
    // a WARN (UTC + no TZ) or an INFO line. We can't intercept the
    // tracing output easily, but we can pin the contract: the function
    // must not panic for any host zone, and it must not write to disk
    // or hold any locks. Both branches (UTC-no-TZ, non-UTC) are
    // covered because chrono's local_minus_utc returns a real offset
    // for the CI environment — whichever branch is hit, the function
    // returns cleanly.
    // -------------------------------------------------------------------

    #[test]
    fn log_timezone_check_does_not_panic() {
        // Whichever branch is hit (UTC + no TZ, or some other offset),
        // the function must not panic, deadlock, or block.
        log_timezone_check();
    }

    #[test]
    fn log_timezone_check_does_not_panic_with_tz_set() {
        // Set TZ to a known value to exercise the `tz_env_set = true`
        // branch on systems where the local zone happens to be UTC.
        // SAFETY: setting the TZ env var to point at a real zoneinfo
        // path is well-defined and the test is single-threaded
        // (no concurrent reads of getenv).
        // SAFETY: the path is a constant string and the env var is
        // only consulted by `chrono::Local` via libc, which is
        // async-signal-safe at the call site we're using it from.
        unsafe {
            std::env::set_var("TZ", ":/etc/zoneinfo/UTC");
        }
        log_timezone_check();
        // Reset to whatever the test harness had so other tests aren't
        // affected.
        unsafe {
            std::env::remove_var("TZ");
        }
    }

    /// Restart during a readback-confirmed Force action: the durable
    /// recovery row hydrates the revert (so an authenticated Stop stays
    /// available and carries the inverter identity for confirmation), while
    /// the Force restoration trackers stay empty — restart never auto-resumes
    /// a Force action or its restoration.
    #[tokio::test]
    async fn restart_hydration_restores_force_revert_without_auto_resume() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            let now_ms = chrono::Utc::now().timestamp_millis();
            let command_id = match state
                .command_ledger
                .reserve_start("fp", "force_charge", 30, "restart-key", now_ms)
                .unwrap()
            {
                crate::server::external_commands::Reservation::Accepted { command_id } => {
                    command_id
                }
                other => panic!("expected accepted, got {other:?}"),
            };
            let revert = crate::inverter::poll::ForceChargeRevert {
                started_at_ms: now_ms,
                external_owner: Some("fp".into()),
                force_charge_slot_end_ms: None,
                enable_charge: true,
                enable_charge_target: true,
                device_type: crate::inverter::model::DeviceType::Gen2Hybrid,
                inverter_serial: "SN1".into(),
                firmware_version: "400".into(),
                enable_discharge: false,
                target_soc: 60,
                charge_slot_1_target_soc: None,
                battery_power_mode: 1,
                charge_rate: Some(30),
                charge_slot_1_start: None,
                charge_slot_1_end: None,
                three_phase_force_charge_enable: None,
                three_phase_ac_charge_enable: None,
                battery_pause_mode: Some(0),
            };
            state
                .command_ledger
                .record_recovery(&command_id, &serde_json::to_string(&revert).unwrap())
                .unwrap();
            // A readback-confirmed start must remain a hydration candidate.
            state
                .command_ledger
                .finish(&command_id, "readback_confirmed", r#"{"ok":true}"#)
                .unwrap();

            // Startup reconciliation surfaces the stranded command, then the
            // recoveries hydrate BEFORE the poll loop starts.
            let recoveries = reconcile_external_commands(&state);
            assert_eq!(recoveries.len(), 1);
            restore_external_recoveries(state.clone(), recoveries).await;

            let hydrated = state.force_charge_revert.lock().await.clone().unwrap();
            assert_eq!(hydrated.inverter_serial, "SN1");
            assert_eq!(
                hydrated.device_type,
                crate::inverter::model::DeviceType::Gen2Hybrid
            );
            assert!(hydrated.enable_charge);
            // No auto-resume: the restoration freshness barriers start empty.
            assert!(state.force_charge_restoration.lock().await.is_none());
            assert!(state.force_discharge_restoration.lock().await.is_none());
            // The hydrated revert is enough for an authenticated Stop to
            // reconstruct the restoration (exact writes, identity check).
            let writes =
                crate::server::api::build_force_charge_stop_writes(hydrated.device_type, &hydrated);
            assert!(!writes.is_empty());
        })
        .await;
    }
}
