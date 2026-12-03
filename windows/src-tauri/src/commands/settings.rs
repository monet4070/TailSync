use super::*;

/// Parse a window's field intents. Whole `get_settings` snapshots and
/// server-owned fields are rejected with the fixed request-error envelope, so a
/// window can only change the fields it names.
fn parse_settings_patch(settings_json: &str) -> Result<crate::crypto::SettingsPatch, CommandError> {
    let value: serde_json::Value = serde_json::from_str(settings_json).map_err(|_| {
        CommandError::code(tailsync_runtime::contracts::StableErrorCode::InvalidArgument)
    })?;
    crate::crypto::SettingsPatch::from_json_value(value).map_err(|_| {
        CommandError::code(tailsync_runtime::contracts::StableErrorCode::InvalidArgument)
    })
}

/// Get whether this device broadcasts clipboard changes and its configured shortcut.
#[command]
pub async fn get_sync_state(state: State<'_, AppState>) -> Result<serde_json::Value, CommandError> {
    let settings = state.settings.lock().await;
    Ok(serde_json::json!({
        "enabled": settings.sync_enabled,
        "shortcut": settings.sync_shortcut,
        "history_shortcut": settings.history_shortcut,
    }))
}

/// Enable or pause local clipboard broadcasting.
#[command]
pub async fn set_sync_enabled(app: tauri::AppHandle, enabled: bool) -> Result<(), CommandError> {
    set_sync_enabled_for_app(&app, enabled)
        .await
        .map_err(Into::into)
}

#[command]
pub async fn toggle_sync(app: tauri::AppHandle) -> Result<bool, CommandError> {
    toggle_sync_for_app(&app).await.map_err(Into::into)
}

#[command]
pub fn suspend_sync_shortcut(app: tauri::AppHandle) -> Result<(), CommandError> {
    app.global_shortcut()
        .unregister_all()
        .map_err(|error| CommandError::from(error.to_string()))
}

#[command]
pub async fn resume_sync_shortcut(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<(), CommandError> {
    let settings = state.settings.lock().await.clone();
    install_global_shortcuts(&app, &settings.sync_shortcut, &settings.history_shortcut)
        .map_err(Into::into)
}

#[command]
pub async fn set_sync_shortcut(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    shortcut: String,
) -> Result<(), CommandError> {
    let shortcut = shortcut.trim().to_string();
    let mut settings = state.settings.lock().await;
    let previous = settings.clone();
    let mut next = previous.clone();
    next.sync_shortcut = shortcut;
    let register = |candidate: &crate::crypto::Settings| {
        install_global_shortcuts(&app, &candidate.sync_shortcut, &candidate.history_shortcut)
    };
    apply_shortcut_change(&previous, &next, register, || {
        next.save().map_err(|error| error.to_string())
    })?;
    *settings = next;
    Ok(())
}

#[command]
pub async fn set_history_shortcut(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    shortcut: String,
) -> Result<(), CommandError> {
    let shortcut = shortcut.trim().to_string();
    let mut settings = state.settings.lock().await;
    let previous = settings.clone();
    let mut next = previous.clone();
    next.history_shortcut = shortcut;
    let register = |candidate: &crate::crypto::Settings| {
        install_global_shortcuts(&app, &candidate.sync_shortcut, &candidate.history_shortcut)
    };
    apply_shortcut_change(&previous, &next, register, || {
        next.save().map_err(|error| error.to_string())
    })?;
    *settings = next;
    Ok(())
}

/// Get current settings
#[command]
pub async fn get_settings(
    state: State<'_, AppState>,
) -> Result<crate::crypto::Settings, CommandError> {
    let settings = state.settings.lock().await;
    Ok(settings.clone())
}

/// Update the editable settings fields and return the committed snapshot.
///
/// Shortcuts stay on their dedicated commands: the patch cannot name them, so
/// an ordinary save never re-registers a global shortcut.
#[command]
pub async fn update_settings(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    settings_json: String,
) -> Result<crate::crypto::Settings, CommandError> {
    let patch = parse_settings_patch(&settings_json)?;
    let outcome = crate::crypto::apply_settings_patch(
        &state.settings,
        &state.db,
        patch,
        &|settings: &crate::crypto::Settings| {
            if crate::wpf_bridge::isolated() {
                // Acceptance exercises the real persistent patch without
                // enabling network image archiving in the user's environment.
                settings.save().map_err(|error| error.to_string())
            } else {
                crate::automatic_images::persist(settings, &state.image_archive)
            }
        },
    )
    .await
    .map_err(|error| error.to_string())?;
    if outcome.mode_changed {
        state.pool.lock().await.disconnect_all();
        state.pairing.cancel_manual_lan_if_disallowed().await;
        network::clear_peer_cache_for_mode(&outcome.connection_mode).await;
        network::refresh_iroh_for_mode(&outcome.connection_mode).await;
    }
    if let Err(error) = app.emit("settings-changed", ()) {
        log::warn!("Could not notify settings windows: {error}");
    }
    Ok(outcome.persisted)
}

/// Open the history window
#[command]
pub async fn open_history_window(app: tauri::AppHandle) -> Result<(), CommandError> {
    if crate::wpf_bridge::navigate(&app, "open", "history") {
        return Ok(());
    }
    crate::window_lifecycle::capture_history_foreground_for_open(&app);
    open_history_window_captured(app).await
}

async fn open_history_window_captured(app: tauri::AppHandle) -> Result<(), CommandError> {
    use tauri::Manager;

    crate::window_lifecycle::mark_window_open(&app, crate::window_lifecycle::HISTORY_WINDOW_LABEL);

    // Check if window already exists
    if let Some(window) = app.get_webview_window(crate::window_lifecycle::HISTORY_WINDOW_LABEL) {
        crate::window_lifecycle::restore_and_focus_window(&window)?;
        window
            .emit("tailsync://history-open", ())
            .map_err(|error| error.to_string())?;
        return Ok(());
    }

    // Create new history window
    let window =
        crate::window_lifecycle::configure_transparent_window(tauri::WebviewWindowBuilder::new(
            &app,
            crate::window_lifecycle::HISTORY_WINDOW_LABEL,
            tauri::WebviewUrl::App("history.html".into()),
        ))
        .title("TailSync - History")
        .inner_size(400.0, 600.0)
        .decorations(false) // Borderless, per user preference
        // Let the rounded `.app` surface own the window shape. Tauri otherwise
        // keeps the Windows undecorated shadow, which paints a square/white edge
        // around transparent corners.
        .shadow(false)
        .resizable(true)
        .visible(false)
        .center()
        .build()
        .map_err(|e| e.to_string())?;

    crate::window_lifecycle::restore_and_focus_window(&window)?;

    Ok(())
}

/// Toggle the focused history window from the global shortcut. An unfocused
/// or hidden history window is restored and focused; a focused visible one is
/// hidden and enters the normal transient-window release path.
pub(crate) async fn toggle_history_window(app: tauri::AppHandle) -> Result<(), String> {
    if crate::wpf_bridge::navigate(&app, "toggle", "history") {
        return Ok(());
    }
    use tauri::Manager;

    if let Some(window) = app.get_webview_window(crate::window_lifecycle::HISTORY_WINDOW_LABEL) {
        let visible = window.is_visible().map_err(|error| error.to_string())?;
        let focused = window.is_focused().map_err(|error| error.to_string())?;
        if visible && focused {
            return close_history_window(app)
                .await
                .map_err(|error| error.to_string());
        }
    }
    open_history_window_captured(app)
        .await
        .map_err(|error| error.to_string())
}

/// Open the favorites window that shares the history row interaction model.
#[command]
pub async fn open_favorites_window(app: tauri::AppHandle) -> Result<(), CommandError> {
    if crate::wpf_bridge::navigate(&app, "open", "favorites") {
        return Ok(());
    }
    use tauri::Manager;

    crate::window_lifecycle::mark_window_open(
        &app,
        crate::window_lifecycle::FAVORITES_WINDOW_LABEL,
    );

    if let Some(window) = app.get_webview_window(crate::window_lifecycle::FAVORITES_WINDOW_LABEL) {
        crate::window_lifecycle::restore_and_focus_window(&window)?;
        return Ok(());
    }

    let window =
        crate::window_lifecycle::configure_transparent_window(tauri::WebviewWindowBuilder::new(
            &app,
            crate::window_lifecycle::FAVORITES_WINDOW_LABEL,
            tauri::WebviewUrl::App("favorites.html".into()),
        ))
        .title("TailSync - Favorites")
        .inner_size(400.0, 600.0)
        .decorations(false)
        .shadow(false)
        .resizable(true)
        .visible(false)
        .center()
        .build()
        .map_err(|error| error.to_string())?;

    crate::window_lifecycle::restore_and_focus_window(&window)?;
    Ok(())
}

/// Open the settings window
#[command]
pub async fn open_settings_window(app: tauri::AppHandle) -> Result<(), CommandError> {
    if crate::wpf_bridge::navigate(&app, "open", "settings") {
        return Ok(());
    }
    use tauri::Manager;

    crate::window_lifecycle::mark_window_open(&app, crate::window_lifecycle::SETTINGS_WINDOW_LABEL);

    if let Some(window) = app.get_webview_window(crate::window_lifecycle::SETTINGS_WINDOW_LABEL) {
        crate::window_lifecycle::restore_and_focus_window(&window)?;
        return Ok(());
    }

    let window =
        crate::window_lifecycle::configure_transparent_window(tauri::WebviewWindowBuilder::new(
            &app,
            crate::window_lifecycle::SETTINGS_WINDOW_LABEL,
            tauri::WebviewUrl::App("settings.html".into()),
        ))
        .title("TailSync - Settings")
        .inner_size(520.0, 700.0)
        .decorations(false)
        .shadow(false)
        .min_inner_size(440.0, 560.0)
        .resizable(true)
        .center()
        .visible(false)
        .build()
        .map_err(|e| e.to_string())?;

    crate::window_lifecycle::restore_and_focus_window(&window)?;

    Ok(())
}

/// Open the connections and devices window
#[command]
pub async fn open_connections_window(app: tauri::AppHandle) -> Result<(), CommandError> {
    open_connections_window_impl(app, false).await
}

pub(crate) async fn open_connections_window_for_tour(
    app: tauri::AppHandle,
) -> Result<(), CommandError> {
    open_connections_window_impl(app, true).await
}

async fn open_connections_window_impl(
    app: tauri::AppHandle,
    tour: bool,
) -> Result<(), CommandError> {
    if crate::wpf_bridge::navigate(&app, if tour { "tour" } else { "open" }, "connections") {
        return Ok(());
    }
    use tauri::Manager;

    crate::window_lifecycle::mark_window_open(
        &app,
        crate::window_lifecycle::CONNECTIONS_WINDOW_LABEL,
    );

    if let Some(window) = app.get_webview_window(crate::window_lifecycle::CONNECTIONS_WINDOW_LABEL)
    {
        crate::window_lifecycle::restore_and_focus_window(&window)?;
        return Ok(());
    }

    let window =
        crate::window_lifecycle::configure_transparent_window(tauri::WebviewWindowBuilder::new(
            &app,
            crate::window_lifecycle::CONNECTIONS_WINDOW_LABEL,
            tauri::WebviewUrl::App(
                if tour {
                    "connections.html?tour=start"
                } else {
                    "connections.html"
                }
                .into(),
            ),
        ))
        .title("TailSync - Devices & Connections")
        .inner_size(540.0, 720.0)
        .decorations(false)
        .shadow(false)
        .min_inner_size(460.0, 580.0)
        .resizable(true)
        .center()
        .visible(false)
        .build()
        .map_err(|e| e.to_string())?;

    crate::window_lifecycle::restore_and_focus_window(&window)?;

    Ok(())
}

#[command]
pub async fn close_history_window(app: tauri::AppHandle) -> Result<(), CommandError> {
    if crate::wpf_bridge::navigate(&app, "close", "history") {
        return Ok(());
    }
    if app
        .try_state::<crate::preview_window::PreviewWindowController>()
        .is_some()
    {
        crate::preview_window::close_preview_window(
            app.clone(),
            Some(crate::preview_window::PreviewWindowOwner::History),
        )
        .await?;
    }
    crate::window_lifecycle::return_history_foreground(&app);
    crate::window_lifecycle::hide_then_release_window(
        app,
        crate::window_lifecycle::HISTORY_WINDOW_LABEL,
    )
    .map_err(Into::into)
}

#[command]
pub async fn close_favorites_window(app: tauri::AppHandle) -> Result<(), CommandError> {
    if crate::wpf_bridge::navigate(&app, "close", "favorites") {
        return Ok(());
    }
    if app
        .try_state::<crate::preview_window::PreviewWindowController>()
        .is_some()
    {
        crate::preview_window::close_preview_window(
            app.clone(),
            Some(crate::preview_window::PreviewWindowOwner::Favorites),
        )
        .await?;
    }
    crate::window_lifecycle::hide_then_release_window(
        app,
        crate::window_lifecycle::FAVORITES_WINDOW_LABEL,
    )
    .map_err(Into::into)
}

#[command]
pub fn close_settings_window(app: tauri::AppHandle) -> Result<(), CommandError> {
    if crate::wpf_bridge::navigate(&app, "close", "settings") {
        return Ok(());
    }
    crate::window_lifecycle::hide_then_release_window(
        app,
        crate::window_lifecycle::SETTINGS_WINDOW_LABEL,
    )
    .map_err(Into::into)
}

#[command]
pub fn close_connections_window(app: tauri::AppHandle) -> Result<(), CommandError> {
    if crate::wpf_bridge::navigate(&app, "close", "connections") {
        return Ok(());
    }
    crate::window_lifecycle::hide_then_release_window(
        app,
        crate::window_lifecycle::CONNECTIONS_WINDOW_LABEL,
    )
    .map_err(Into::into)
}

#[cfg(test)]
mod stable_input_error_tests {
    #[test]
    fn malformed_settings_are_invalid_arguments() {
        let error = super::parse_settings_patch("{").unwrap_err();
        assert_eq!(
            error.envelope().code,
            tailsync_runtime::contracts::StableErrorCode::InvalidArgument
        );
    }

    #[test]
    fn window_patches_reject_whole_snapshots_and_owned_fields() {
        for input in [
            r#"{"enabled_peers":{"peer":false}}"#,
            r#"{"sync_enabled":true}"#,
            r#"{"sync_shortcut":"Control+Shift+Z"}"#,
            r#"{"history_shortcut":"Control+Shift+Z"}"#,
            r#"{"storage_root":"/tmp"}"#,
            r#"{"trusted_peer_keys":{"peer":"key"}}"#,
            r#"{"paired_peer_endpoints":{"peer":"1.2.3.4"}}"#,
            r#"{"trusted_peer_addresses":{"peer":{"lan":"1.2.3.4"}}}"#,
        ] {
            let error = super::parse_settings_patch(input).unwrap_err();
            assert_eq!(
                error.envelope().code,
                tailsync_runtime::contracts::StableErrorCode::InvalidArgument,
                "{input} must be rejected"
            );
        }
    }

    #[test]
    fn window_patches_accept_only_the_editable_fields() {
        let patch = super::parse_settings_patch(
            r#"{"history_limit":250,"connection_mode":"lan_only","auto_save_network_images":true}"#,
        )
        .unwrap();
        assert_eq!(patch.history_limit, Some(250));
        assert_eq!(patch.connection_mode.as_deref(), Some("lan_only"));
        assert_eq!(patch.auto_save_network_images, Some(true));
    }
}
