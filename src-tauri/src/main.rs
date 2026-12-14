// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

pub mod host_key;
pub mod known_hosts;
mod sftp;
mod ssh_session;
pub mod vault;
mod vpn;

use sftp::{
    cancel_transfer, edit_remote_file, get_local_home_dir, local_list_dir, sftp_download,
    sftp_list_dir, sftp_upload, take_recovered_edits,
};
use ssh_session::{
    connect_and_stream, get_known_hosts, remove_known_host, respond_host_key, AppState, SshInput,
};
use tauri::Emitter;
use vpn::{
    get_vpn_status, send_mfa_token, start_openconnect_tunnel, start_vpn_tunnel, stop_vpn_tunnel,
    ActiveTunnel, VpnState,
};

#[tauri::command]
async fn connect_ssh(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    id: String,
    host: String,
    port: u16,
    user: String,
    password: Option<String>,
    password_blob: Option<String>,
    cols: u32,
    rows: u32,
) -> Result<(), String> {
    let resolved_password = match (password, password_blob) {
        (Some(pwd), Some(_)) => {
            let _ = zeroize::Zeroizing::new(pwd);
            return Err(
                "Cannot provide both plaintext password and encrypted password blob".to_string(),
            );
        }
        (None, None) => {
            return Err(
                "Neither plaintext password nor encrypted password blob was provided".to_string(),
            );
        }
        (Some(pwd), None) => zeroize::Zeroizing::new(pwd),
        (None, Some(blob)) => {
            let purpose = vault::VaultPurpose::SshPassword {
                host: host.clone(),
                port,
                user: user.clone(),
            };
            let provider = state.vault_key_provider.clone();
            let key = tokio::task::spawn_blocking(move || provider.key())
                .await
                .map_err(|e| format!("Vault task failed: {}", e))?
                .map_err(|e| e.to_string())?;
            vault::resolve_password(None, Some(&blob), &purpose, &key).map_err(|e| e.to_string())?
        }
    };

    let app_clone = app.clone();
    tokio::spawn(async move {
        if let Err(e) = connect_and_stream(
            id.clone(),
            host,
            port,
            user,
            Some(resolved_password),
            cols,
            rows,
            app_clone,
        )
        .await
        {
            let _ = app.emit(&format!("ssh-error-{}", id), e.to_string());
        }
    });
    Ok(())
}

#[tauri::command]
async fn send_ssh_input(
    state: tauri::State<'_, AppState>,
    id: String,
    data: String,
) -> Result<(), String> {
    let connections = state.connections.lock().await;
    if let Some(conn) = connections.get(&id) {
        if let Some(tx) = &conn.terminal_tx {
            let _ = tx.send(SshInput::Data(data.into_bytes()));
        }
    }
    Ok(())
}

#[tauri::command]
async fn disconnect_ssh(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    id: String,
) -> Result<(), String> {
    let cancelled_prompt_ids: Vec<u64> = {
        let mut prompts = state.host_key_prompts.lock().await;
        let matching_ids: Vec<u64> = prompts
            .iter()
            .filter(|(_, p)| p.session_id == id)
            .map(|(pid, _)| *pid)
            .collect();
        for pid in &matching_ids {
            if let Some(pending) = prompts.remove(pid) {
                let _ = pending
                    .sender
                    .send(crate::host_key::HostKeyDecision::Reject);
            }
        }
        matching_ids
    };

    for pid in cancelled_prompt_ids {
        let _ = app.emit(
            "ssh-host-key-expired",
            serde_json::json!({ "prompt_id": pid }),
        );
    }

    let mut connections = state.connections.lock().await;
    let _ = connections.remove(&id);
    Ok(())
}

#[tauri::command]
async fn resize_pty(
    state: tauri::State<'_, AppState>,
    id: String,
    rows: u32,
    cols: u32,
) -> Result<(), String> {
    let connections = state.connections.lock().await;
    if let Some(conn) = connections.get(&id) {
        if let Some(tx) = &conn.terminal_tx {
            let _ = tx.send(SshInput::Resize(cols, rows));
        }
        Ok(())
    } else {
        Err("Session not found".into())
    }
}

#[tauri::command]
async fn pick_external_editor(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<String, String> {
    use tauri_plugin_dialog::DialogExt;

    let mut builder = app.dialog().file().set_title("Select External Editor");

    #[cfg(target_os = "windows")]
    {
        builder = builder.add_filter("Executable Files", &["exe"]);
    }
    #[cfg(target_os = "macos")]
    {
        builder = builder.add_filter("Applications & Binaries", &["app"]);
    }

    let file_path = builder
        .blocking_pick_file()
        .ok_or_else(|| "No file selected".to_string())?;

    let path_buf = file_path
        .into_path()
        .map_err(|_| "Failed to convert chosen path to filesystem path".to_string())?;

    sftp::validate_editor_path(&path_buf)?;

    let path_str = path_buf.to_string_lossy().to_string();
    state.editor_store.set(&path_str)?;
    Ok(path_str)
}

#[tauri::command]
async fn get_external_editor(state: tauri::State<'_, AppState>) -> Result<Option<String>, String> {
    state.editor_store.get()
}

#[tauri::command]
async fn clear_external_editor(state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.editor_store.clear()
}

#[tauri::command]
async fn vault_status(state: tauri::State<'_, AppState>) -> Result<vault::VaultStatus, String> {
    let provider = state.vault_key_provider.clone();
    match tokio::task::spawn_blocking(move || vault::check_vault_status(&*provider)).await {
        Ok(status) => Ok(status),
        Err(e) => Ok(vault::VaultStatus {
            available: false,
            message: format!("Failed to check vault status: {}", e),
        }),
    }
}

#[tauri::command]
async fn vault_encrypt_secret(
    state: tauri::State<'_, AppState>,
    purpose: vault::VaultPurpose,
    plaintext: String,
) -> Result<String, String> {
    let plaintext = zeroize::Zeroizing::new(plaintext);
    let provider = state.vault_key_provider.clone();
    tokio::task::spawn_blocking(move || {
        let key = provider.key().map_err(|e| e.to_string())?;
        vault::encrypt_secret(&key, &purpose, plaintext.as_bytes()).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("Vault encryption task failed: {}", e))?
}

#[tauri::command]
async fn vault_verify(
    state: tauri::State<'_, AppState>,
    purpose: vault::VaultPurpose,
    blob: String,
) -> Result<bool, String> {
    let provider = state.vault_key_provider.clone();
    tokio::task::spawn_blocking(move || {
        let key = provider.key().map_err(|e| e.to_string())?;
        Ok(vault::verify_secret(&key, &purpose, &blob))
    })
    .await
    .map_err(|e| format!("Vault verification task failed: {}", e))?
}

#[tauri::command]
async fn vault_migrate_legacy(
    state: tauri::State<'_, AppState>,
    legacy_key_b64: String,
    items: Vec<vault::LegacyMigrationItem>,
) -> Result<vault::MigrationReport, String> {
    let legacy_key_b64 = zeroize::Zeroizing::new(legacy_key_b64);
    let provider = state.vault_key_provider.clone();
    tokio::task::spawn_blocking(move || {
        vault::migrate_legacy_items(&*provider, legacy_key_b64.as_str(), items)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("Vault migration task failed: {}", e))?
}

#[tauri::command]
async fn backup_store_file(app: tauri::AppHandle) -> Result<String, String> {
    use tauri::Manager;
    let app_data_dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("Failed to resolve app data directory: {}", e))?;
    tokio::task::spawn_blocking(move || {
        vault::backup_store_file_in(&app_data_dir).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("Store backup task failed: {}", e))?
}

#[tauri::command]
async fn delete_store_backup(app: tauri::AppHandle, id: String) -> Result<(), String> {
    use tauri::Manager;
    let app_data_dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("Failed to resolve app data directory: {}", e))?;
    tokio::task::spawn_blocking(move || {
        vault::delete_store_backup_in(&app_data_dir, &id).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("Store backup deletion task failed: {}", e))?
}

fn cleanup_expired_store_backups(app: &tauri::AppHandle) {
    use tauri::Manager;
    if let Ok(app_data_dir) = app.path().app_data_dir() {
        if let Err(e) = vault::cleanup_expired_store_backups_in(&app_data_dir) {
            log::warn!("Failed to clean up expired store backups: {}", e);
        }
    }
}

fn main() {
    // SEC-04: Purge orphaned temp edit files from previous crashes or ungraceful exits
    sftp::cleanup_temp_edits();

    tauri::Builder::default()
        .plugin(tauri_plugin_log::Builder::default().build())
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_store::Builder::default().build())
        .setup(|app| {
            cleanup_expired_store_backups(app.handle());
            Ok(())
        })
        .manage(AppState::new())
        .manage(VpnState::new())
        .invoke_handler(tauri::generate_handler![
            // SSH
            connect_ssh,
            send_ssh_input,
            disconnect_ssh,
            resize_pty,
            respond_host_key,
            get_known_hosts,
            remove_known_host,
            // Vault & Migration
            vault_status,
            vault_encrypt_secret,
            vault_verify,
            vault_migrate_legacy,
            backup_store_file,
            delete_store_backup,
            // SFTP & Editor
            sftp_list_dir,
            local_list_dir,
            get_local_home_dir,
            take_recovered_edits,
            sftp_upload,
            sftp_download,
            cancel_transfer,
            edit_remote_file,
            pick_external_editor,
            get_external_editor,
            clear_external_editor,
            // VPN — WireGuard
            start_vpn_tunnel,
            stop_vpn_tunnel,
            get_vpn_status,
            // VPN — OpenConnect
            start_openconnect_tunnel,
            send_mfa_token,
        ])
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { .. } = event {
                use tauri::Manager;
                let vpn_state = window.state::<VpnState>();
                let tunnel = vpn_state.tunnel.clone();
                tauri::async_runtime::block_on(async move {
                    let mut t: tokio::sync::MutexGuard<'_, Option<ActiveTunnel>> =
                        tunnel.lock().await;
                    match t.take() {
                        #[cfg(target_os = "windows")]
                        Some(ActiveTunnel::WireGuard(handle)) => {
                            handle.outbound_task.abort();
                            handle.inbound_task.abort();
                            if let Some(k) = handle.keepalive_task {
                                k.abort();
                            }
                            drop(handle._adapter);
                            log::info!("WireGuard tunnel torn down on app close");
                        }
                        #[cfg(not(target_os = "windows"))]
                        Some(ActiveTunnel::WireGuard(_)) => {}
                        Some(ActiveTunnel::OpenConnect(handle)) => {
                            handle.status_task.abort();
                            let mut child = handle.child.lock().await;
                            let _ = child.kill().await;
                            log::info!("OpenConnect process killed on app close");
                        }
                        None => {}
                    }
                    sftp::cleanup_current_instance_on_close();
                });
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
