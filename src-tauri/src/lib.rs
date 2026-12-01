pub mod activity;
pub mod agent;
pub mod app;
pub mod pet;
pub mod platform;
pub mod runtime_gateway;
mod task_lineage;
mod codex_workbench;
mod task_ledger;
mod task_mcp_setup;

pub use activity::events;
pub use activity::title_resolver;
pub use agent::claude_transcript;
pub use agent::codex_desktop_ipc;
pub use agent::registry as agents;
pub use agent::runtime as agent_runtime;
pub use app::autostart;
pub use app::cli;
pub use app::log as app_log;
pub use app::notifications;
pub use app::settings;
pub use app::paths;
pub use app::state;
pub use app::updates;
pub use pet::library as pets;
pub use pet::subject_cutout;
pub use pet::theme_defaults;
#[cfg(target_os = "macos")]
pub use platform::macos_window;

use agent_runtime::{
    AgentRuntime, AgentRuntimeCandidate, AgentRuntimeService, AgentRuntimeSource,
};
use base64::Engine;
use events::PetEvent;
use pets::PetLibraryView;
use settings::{
    load_app_settings, save_app_settings,
    AppSettings,
};
use state::SharedState;
use subject_cutout::SubjectCutoutResult;
use updates::PendingAppUpdate;
use runtime_gateway::tauri_bridge::{
    runtime_gateway_replay, runtime_gateway_request, codepet_gateway_request, provider_connection_status,
    start_runtime_gateway_event_bridge,
    ProviderHostState, RuntimeGatewayState,
};
use runtime_gateway::remote_access::{
    cancel_remote_pairing, copy_remote_pairing_json, get_remote_pairing_status, list_remote_clients,
    list_remote_pairing_requests, remote_access_status, resolve_remote_pairing_request,
    retry_remote_access, revoke_remote_credential, delete_remote_client, start_remote_pairing, RemoteAccessRuntime,
};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager};

const TRAY_MENU_OPEN: &str = "open-main";
const TRAY_MENU_QUIT: &str = "quit";

#[tauri::command]
async fn list_agent_runtimes(
    _service: tauri::State<'_, AgentRuntimeService>,
    provider_host: tauri::State<'_, ProviderHostState>,
) -> Result<Vec<AgentRuntime>, String> {
    Ok(provider_host.runtime_views().await)
}

#[tauri::command]
async fn detect_agent_runtime(
    service: tauri::State<'_, AgentRuntimeService>,
    provider_host: tauri::State<'_, ProviderHostState>,
    provider_id: String,
) -> Result<AgentRuntime, String> {
    let _ = service;
    provider_host.rescan_runtime(&provider_id).await?;
    provider_host.runtime_view(&provider_id).await
}

#[tauri::command]
async fn remove_provider_plugin(
    app: AppHandle,
    provider_host: tauri::State<'_, ProviderHostState>,
    provider_id: String,
) -> Result<(), String> {
    provider_host.remove_plugin(provider_id).await?;
    let _ = app.emit("provider-connection-status", provider_host.connection_views().await);
    Ok(())
}

#[tauri::command]
async fn import_provider_plugin(
    app: AppHandle,
    provider_host: tauri::State<'_, ProviderHostState>,
    manifest_path: String,
) -> Result<codepet_host::ProviderImportResult, String> {
    let result = provider_host.import_plugin(manifest_path.into()).await?;
    let _ = app.emit("provider-connection-status", provider_host.connection_views().await);
    Ok(result)
}

#[tauri::command]
async fn refresh_agent_runtimes(
    app: AppHandle,
    service: tauri::State<'_, AgentRuntimeService>,
    provider_host: tauri::State<'_, ProviderHostState>,
) -> Result<Vec<AgentRuntime>, String> {
    let _ = service;
    let runtimes = provider_host.rescan_builtin_runtimes().await?;
    let _ = app.emit("agent-runtimes-updated", runtimes.clone());
    Ok(runtimes)
}

#[tauri::command]
async fn set_agent_runtime_executable(
    app: AppHandle,
    provider_host: tauri::State<'_, ProviderHostState>,
    provider_id: String,
    executable: String,
) -> Result<AgentRuntime, String> {
    provider_host.select_runtime(&provider_id, AgentRuntimeCandidate {
        executable_path: executable,
        source: AgentRuntimeSource::Configured,
    }).await?;
    let runtime = provider_host.runtime_view(&provider_id).await?;
    emit_runtime_settings(&app, &runtime);
    Ok(runtime)
}

#[tauri::command]
async fn clear_agent_runtime_executable(
    app: AppHandle,
    service: tauri::State<'_, AgentRuntimeService>,
    provider_host: tauri::State<'_, ProviderHostState>,
    provider_id: String,
) -> Result<AgentRuntime, String> {
    provider_host.reset_runtime(&provider_id).await?;
    service.clear_provider_selection(&provider_id).map_err(|error| error.to_string())?;
    let runtime = provider_host.runtime_view(&provider_id).await?;
    emit_runtime_settings(&app, &runtime);
    Ok(runtime)
}


fn emit_runtime_settings(app: &AppHandle, runtime: &AgentRuntime) {
    if let Ok(settings) = load_app_settings() {
        let _ = app.emit("settings-updated", settings);
    }
    let _ = app.emit("agent-runtime-updated", runtime.clone());
}

#[tauri::command]
fn get_app_settings() -> Result<AppSettings, String> {
    load_app_settings().map_err(|error| error.to_string())
}

#[tauri::command]
fn update_app_settings(
    app: AppHandle,
    settings: serde_json::Value,
) -> Result<AppSettings, String> {
    let current = load_app_settings().map_err(|error| error.to_string())?;
    let settings = merge_app_settings_update(settings, current)?;
    save_app_settings(&settings).map_err(|error| error.to_string())?;
    let _ = app.emit("settings-updated", settings.clone());
    Ok(settings)
}

#[tauri::command]
async fn configure_signaling_service(
    app: AppHandle,
    remote: tauri::State<'_, RemoteAccessRuntime>,
    address: String,
) -> Result<AppSettings, String> {
    let normalized = codepet_host::normalize_signaling_service(&address).map_err(|e| e.message)?;
    let mut settings = load_app_settings().map_err(|e| e.to_string())?;
    settings.connection.signaling_service = normalized.clone();
    save_app_settings(&settings).map_err(|e| e.to_string())?;
    let _ = app.emit("settings-updated", settings.clone());
    remote.configure_signaling_service(normalized).await?;
    Ok(settings)
}

fn merge_app_settings_update(
    value: serde_json::Value,
    current: AppSettings,
) -> Result<AppSettings, String> {
    let connection_present = value.get("connection").is_some();
    let provider_plugins_present = value
        .as_object()
        .is_some_and(|settings| settings.contains_key("providerPlugins"));
    let mut settings: AppSettings =
        serde_json::from_value(value).map_err(|error| error.to_string())?;
    // Runtime paths are executable inputs and may only change through the validating runtime API.
    settings.agent_runtimes = current.agent_runtimes;
    if !provider_plugins_present {
        settings.provider_plugins = current.provider_plugins;
    }
    if !connection_present {
        settings.connection = current.connection;
    }
    settings.connection.signaling_service = codepet_host::normalize_signaling_service(
        settings.connection.signaling_service.as_deref().unwrap_or(""),
    ).map_err(|error| error.message)?;
    Ok(settings)
}

#[tauri::command]
async fn send_test_robot_notification(channel_id: Option<String>) -> Result<String, String> {
    notifications::send_test_notification(channel_id).await
}

#[tauri::command]
fn path_manager_get(app: AppHandle) -> Result<paths::PathManager, String> {
    paths::for_package(app.package_info()).map_err(|error| error.to_string())
}

#[tauri::command]
fn path_manager_set_data(app: AppHandle, path: Option<String>) -> Result<AppSettings, String> {
    let settings = paths::set_data_directory(path).map_err(|error| error.to_string())?;
    let _ = app.emit("settings-updated", settings.clone());
    Ok(settings)
}

#[tauri::command]
fn get_launch_at_login_enabled(app: AppHandle) -> Result<bool, String> {
    autostart::launch_at_login_enabled(&app)
}

#[tauri::command]
fn set_launch_at_login_enabled(app: AppHandle, enabled: bool) -> Result<bool, String> {
    autostart::set_launch_at_login_enabled(&app, enabled)
}

#[tauri::command]
fn list_pets(app: AppHandle) -> Result<PetLibraryView, String> {
    let view = pets::list_pet_library()?;
    if let Ok(settings) = load_app_settings() {
        let _ = app.emit("settings-updated", settings);
    }
    Ok(view)
}

#[tauri::command]
fn select_pet(app: AppHandle, pet_id: String) -> Result<PetLibraryView, String> {
    let view = pets::switch_pet(pet_id)?;
    if let Ok(settings) = load_app_settings() {
        let _ = app.emit("settings-updated", settings);
    }
    Ok(view)
}

#[tauri::command]
fn delete_pet(app: AppHandle, pet_id: String) -> Result<PetLibraryView, String> {
    let view = pets::remove_pet_from_library(pet_id)?;
    if let Ok(settings) = load_app_settings() {
        let _ = app.emit("settings-updated", settings);
    }
    Ok(view)
}

#[tauri::command]
fn path_manager_set_pets(app: AppHandle, path: String) -> Result<PetLibraryView, String> {
    paths::set_pets_directory(path).map_err(|error| error.to_string())?;
    let view = pets::list_pet_library()?;
    if let Ok(settings) = load_app_settings() {
        let _ = app.emit("settings-updated", settings);
    }
    Ok(view)
}

#[tauri::command]
fn import_pet_image(app: AppHandle, source_path: String, name: Option<String>) -> Result<PetLibraryView, String> {
    let view = pets::import_pet_image(source_path, name)?;
    if let Ok(settings) = load_app_settings() {
        let _ = app.emit("settings-updated", settings);
    }
    Ok(view)
}

#[tauri::command]
fn import_pet_package(app: AppHandle, source_path: String) -> Result<PetLibraryView, String> {
    let view = pets::import_pet_package(source_path)?;
    if let Ok(settings) = load_app_settings() {
        let _ = app.emit("settings-updated", settings);
    }
    Ok(view)
}

#[tauri::command]
fn cut_out_image_subject(source_path: String, output_path: Option<String>) -> Result<SubjectCutoutResult, String> {
    subject_cutout::cut_out_subject(source_path, output_path)
}

#[tauri::command]
fn recent_events(state: tauri::State<'_, SharedState>) -> Vec<PetEvent> {
    state.recent_events()
}

#[tauri::command]
fn record_perf_event(event: app_log::PerfEvent) {
    app_log::record_perf_event(event);
}

#[tauri::command]
fn open_main_window(app: AppHandle) -> Result<(), String> {
    if let Some(window) = app.get_webview_window("main") {
        window.show().map_err(|error| error.to_string())?;
        window.unminimize().map_err(|error| error.to_string())?;
        window.set_focus().map_err(|error| error.to_string())?;
        return Ok(());
    }

    let window = platform::main_window::create(&app)
        .map_err(|error| error.to_string())?;
    window.show().map_err(|error| error.to_string())?;
    window.set_focus().map_err(|error| error.to_string())
}

#[tauri::command]
fn pet_asset_data_url(path: String) -> Result<String, String> {
    if std::fs::metadata(&path).map_err(|error| error.to_string())?.len() > 16 * 1024 * 1024 {
        return Err("pet asset exceeds 16 MiB".into());
    }
    let bytes = std::fs::read(&path).map_err(|error| error.to_string())?;
    let mime = match std::path::Path::new(&path)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.to_ascii_lowercase())
        .as_deref()
    {
        Some("webp") => "image/webp",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        _ => return Err(format!("unsupported pet asset type: {path}")),
    };
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    Ok(format!("data:{mime};base64,{encoded}"))
}

pub fn run() {
    if let Err(error) = app_log::init_app_logging() {
        eprintln!("failed to initialize Code Pet file logging: {error}");
    }
    app_log::log_app_start_banner();
    match platform::process_limits::ensure_open_file_limit() {
        Ok(Some(adjusted)) => app_log::info(
            "app",
            &format!(
                "raised process open-file soft limit from={} to={} hard={}",
                adjusted.previous_soft, adjusted.new_soft, adjusted.hard
            ),
        ),
        Ok(None) => {}
        Err(error) => app_log::warn("app", &format!("failed to raise open-file limit: {error}")),
    }
    app_log::info("app", "tauri builder initializing");

    // Supplying Assets to the macro prevents HTML/JS/CSS from being embedded.
    // Distribution resources are handled separately; keep Tauri's origin and IPC.
    let mut context = tauri::generate_context!(assets = app::webcontent::WebContentAssets::default());
    let mut reloadable_assets = app::webcontent_reload::ReloadableAssets::new(app::webcontent::WebContentAssets::default());
    if !tauri::is_dev() {
        let assets = paths::for_package(context.package_info()).map_err(|error| error.to_string()).and_then(|paths| {
            app::webcontent::resolve_directory(&paths.data, || Ok(paths.packaged_webcontent()))
        }).and_then(|root| {
            app_log::info("webcontent", &format!("loading {}", root.display()));
            app::webcontent::WebContentAssets::load(&root)
        });
        let assets = match assets {
            Ok(assets) => {
                app_log::info("webcontent", &format!("loaded external UI version={} builtAt={}", assets.version(), assets.built_at()));
                assets
            }
            Err(error) => {
                app_log::error("webcontent", &error);
                app::webcontent::WebContentAssets::unavailable(&error)
            }
        };
        reloadable_assets = app::webcontent_reload::ReloadableAssets::new(assets);
        context.set_assets(Box::new(reloadable_assets.clone()));
    }

    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, args, cwd| {
            crate::app_log::info("app", &format!("single instance requested args={} cwd={}", args.len(), cwd));
            raise_existing_windows(app);
            let _ = app.emit("single-instance", serde_json::json!({ "args": args, "cwd": cwd }));
        }))
        .plugin(tauri_plugin_updater::Builder::new().build());

    install_platform_plugins(builder)
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_shell::init())
        .manage(SharedState::default())
        .manage(reloadable_assets)
        .manage(PendingAppUpdate::default())
        .manage(AgentRuntimeService::default())
        .manage(pet::surface::SurfaceState::default())
        .setup(|app| {
            let setup_span = app_log::PerfSpan::start("startup.total");
            app_log::info("startup", "setup started");
            #[cfg(target_os = "macos")]
            {
                let guard = match platform::power::AwakeGuard::acquire() {
                    Ok(guard) => {
                        app_log::info("power", "preventing idle system sleep while Code Pet runs");
                        Some(guard)
                    }
                    Err(error) => {
                        app_log::error("power", &error);
                        None
                    }
                };
                app.manage(std::sync::Mutex::new(guard));
            }
            let mcp_data = paths::for_package(app.package_info())?.data;
            let mcp_app = app.handle().clone();
            let task_mcp = codepet_task_mcp::http::HttpRuntime::start_on_prepared(
                tauri::async_runtime::handle().inner(),
                mcp_data.clone(),
                codepet_task_mcp::http::DEFAULT_HTTP_PORT,
                async move {
                    match task_mcp_setup::configuration(&mcp_app, mcp_data).await {
                        Ok(config) => {
                            app_log::info("task_mcp", config["command"].as_str().unwrap_or("stdio ready"));
                            Ok(())
                        }
                        Err(error) => {
                            app_log::error("task_mcp", &error);
                            Err(error)
                        }
                    }
                },
            );
            app.manage(task_mcp);
            let handle = app.handle().clone();
            let (provider_host_state, remote_access_runtime) =
                match ProviderHostState::from_app(&handle) {
                    Ok((state, remote_access)) => {
                        let runtime = match state.gateway() {
                            Some(gateway) => RemoteAccessRuntime::new(remote_access, gateway),
                            None => RemoteAccessRuntime::unavailable(codepet_host::HostError::new(
                                "remote_access_core_unavailable",
                                "Remote access cannot run because the shared Provider Gateway is unavailable",
                            )),
                        };
                        (state, runtime)
                    }
                    Err(error) => {
                        app_log::error(
                            "provider_host",
                            &format!(
                                "failed to initialize bundled Provider Host boundary error={error:?}"
                            ),
                        );
                        (
                            ProviderHostState::unavailable(),
                            RemoteAccessRuntime::unavailable(error),
                        )
                    }
                };
            let runtime_gateway_state = RuntimeGatewayState::new(provider_host_state.gateway());
            if !app.manage(runtime_gateway_state.clone()) {
                return Err("Runtime Gateway state was already managed".into());
            }
            if !app.manage(provider_host_state.clone()) {
                return Err("Provider Host state was already managed".into());
            }
            if !app.manage(remote_access_runtime.clone()) {
                return Err("Remote Access runtime was already managed".into());
            }
            if let Err(error) = start_runtime_gateway_event_bridge(handle.clone(), &runtime_gateway_state) {
                app_log::error(
                    "runtime_gateway",
                    &format!("failed to start remote gateway local event bridge error={error:?}"),
                );
            }
            provider_host_state.start_in_background();
            // History inspection does not run model extraction in the background.
            provider_host_state.start_notice_observation();
            remote_access_runtime.start_in_background();
            if let Err(error) = install_tray_icon(&handle) {
                app_log::error("startup", &format!("failed to create tray icon error={error}"));
                let _ = handle.emit("collector-error", error);
            }
            let overlay_span = app_log::PerfSpan::start("startup.configure_pet_overlay_window");
            configure_pet_overlay_window(&handle);
            pet::surface::start(handle.clone());
            overlay_span.finish_ok(&[]);
            app_log::info("startup", "pet overlay window configured");
            app_log::info("startup", "setup finished");
            setup_span.finish_ok(&[]);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            app::webcontent_reload::webcontent_info,
            app::webcontent_reload::load_latest_webcontent,
            codex_workbench::codex_workbench_request,
            task_ledger::task_ledger_request,
            task_lineage::task_lineage_options,
            task_lineage::task_lineage_request,
            task_lineage::task_lineage_snapshot,
            task_lineage::task_lineage_scan,
            task_lineage::task_lineage_extract,
            task_lineage::task_lineage_messages,
            task_lineage::task_lineage_complete,
            task_lineage::task_lineage_workspace,
            task_lineage::task_lineage_watch,
            platform::main_window::main_window_toolbar_anchor,
            platform::permissions::get_system_permission_settings,
            platform::permissions::open_full_disk_access_settings,
            platform::permissions::reveal_permission_app,
            list_agent_runtimes,
            detect_agent_runtime,
            refresh_agent_runtimes,
            import_provider_plugin,
            remove_provider_plugin,
            set_agent_runtime_executable,
            clear_agent_runtime_executable,
            get_app_settings,
            update_app_settings,
            configure_signaling_service,
            send_test_robot_notification,
            path_manager_get,
            path_manager_set_data,
            get_launch_at_login_enabled,
            set_launch_at_login_enabled,
            list_pets,
            select_pet,
            delete_pet,
            path_manager_set_pets,
            import_pet_image,
            import_pet_package,
            cut_out_image_subject,
            recent_events,
            app::event_journal::query_event_journal,
            record_perf_event,
            open_main_window,
            pet_asset_data_url,
            platform::window_drawer::pet_window_drawer,
            pet::surface::pet_surface_state,
            pet::surface::pet_surface_layout,
            pet::surface::pet_surface_plan_layout,
            pet::surface::pet_surface_begin_frame,
            pet::surface::pet_surface_end_frame,
            pet::surface::pet_surface_mode,
            pet::surface::pet_surface_drag,
            pet::surface::pet_surface_pointer,
            provider_connection_status,
            runtime_gateway_request,
            codepet_gateway_request,
            runtime_gateway_replay,
            remote_access_status,
            retry_remote_access,
            list_remote_clients,
            start_remote_pairing,
            get_remote_pairing_status,
            copy_remote_pairing_json,
            cancel_remote_pairing,
            list_remote_pairing_requests,
            resolve_remote_pairing_request,
            revoke_remote_credential,
            delete_remote_client,
            updates::check_app_update,
            updates::install_app_update
        ])
        .build(context)
        .expect("failed to build Code Pet")
        .run(handle_run_event);
}

fn install_tray_icon(app: &AppHandle) -> Result<(), String> {
    let open = MenuItem::with_id(app, TRAY_MENU_OPEN, "Open Code Pet", true, None::<&str>)
        .map_err(|error| error.to_string())?;
    let quit = MenuItem::with_id(app, TRAY_MENU_QUIT, "Quit Code Pet", true, None::<&str>)
        .map_err(|error| error.to_string())?;
    let menu = Menu::with_items(app, &[&open, &quit]).map_err(|error| error.to_string())?;
    let mut builder = TrayIconBuilder::with_id("code-pet")
        .tooltip("Code Pet")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| {
            if event.id() == TRAY_MENU_OPEN {
                let _ = open_main_window(app.clone());
            } else if event.id() == TRAY_MENU_QUIT {
                request_app_exit(app, 0);
            }
        })
        .on_tray_icon_event(|tray, event| {
            if matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    ..
                } | TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                }
            ) {
                let _ = open_main_window(tray.app_handle().clone());
            }
        });

    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }

    builder.build(app).map(|_| ()).map_err(|error| error.to_string())
}

#[cfg(target_os = "macos")]
fn install_platform_plugins<R: tauri::Runtime>(builder: tauri::Builder<R>) -> tauri::Builder<R> {
    builder.plugin(tauri_nspanel::init())
}

#[cfg(not(target_os = "macos"))]
fn install_platform_plugins<R: tauri::Runtime>(builder: tauri::Builder<R>) -> tauri::Builder<R> {
    builder
}

#[cfg(target_os = "macos")]
fn configure_pet_overlay_window(app: &AppHandle) {
    if let Err(error) = macos_window::configure_pet_overlay_window(app) {
        let _ = app.emit("collector-error", error);
    }
}

#[cfg(not(target_os = "macos"))]
fn configure_pet_overlay_window(_app: &AppHandle) {}

fn handle_run_event(app: &AppHandle, event: tauri::RunEvent) {
    #[cfg(target_os = "macos")]
    if let tauri::RunEvent::Reopen {
        has_visible_windows,
        ..
    } = &event
    {
        if should_restore_main_on_reopen(*has_visible_windows) {
            let _ = open_main_window(app.clone());
        }
    }

    match event {
        #[cfg(target_os = "macos")]
        tauri::RunEvent::WindowEvent { label, event: tauri::WindowEvent::Destroyed, .. } if label == "pet" => {
            platform::window_drawer::restore_all();
        }
        tauri::RunEvent::ExitRequested { code, api, .. } => {
            let provider_host = app.state::<ProviderHostState>().inner().clone();
            let remote_access = app.state::<RemoteAccessRuntime>().inner().clone();
            let task_mcp = app.state::<codepet_task_mcp::http::HttpRuntime>().inner().clone();
            if provider_host.shutdown_completed() && remote_access.shutdown_completed() && task_mcp.shutdown_completed() {
                return;
            }
            api.prevent_exit();
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                task_mcp.shutdown_once().await;
                remote_access.shutdown_once().await;
                if provider_host.shutdown_once().await {
                    request_app_exit(&app, code.unwrap_or(0));
                }
            });
        }
        tauri::RunEvent::Exit => {
            #[cfg(target_os = "macos")]
            platform::window_drawer::restore_all();
            #[cfg(target_os = "macos")]
            if let Some(guard) = app.try_state::<std::sync::Mutex<Option<platform::power::AwakeGuard>>>() {
                guard.lock().unwrap_or_else(|e| e.into_inner()).take();
            }
            let provider_host = app.state::<ProviderHostState>().inner().clone();
            let remote_access = app.state::<RemoteAccessRuntime>().inner().clone();
            let task_mcp = app.state::<codepet_task_mcp::http::HttpRuntime>().inner().clone();
            if !provider_host.shutdown_completed() || !remote_access.shutdown_completed() || !task_mcp.shutdown_completed() {
                tauri::async_runtime::block_on(async move {
                    task_mcp.shutdown_once().await;
                    remote_access.shutdown_once().await;
                    provider_host.shutdown_once().await;
                });
            }
        }
        _ => {}
    }
}

fn request_app_exit(app: &AppHandle, code: i32) {
    app.exit(code);
}

#[cfg(any(target_os = "macos", test))]
fn should_restore_main_on_reopen(_has_visible_windows: bool) -> bool {
    true
}

fn raise_existing_windows(app: &AppHandle) {
    for label in ["main", "pet"] {
        if label == "pet" && !pet::surface::should_show_window(app) {
            continue;
        }
        if let Some(window) = app.get_webview_window(label) {
            let _ = window.show();
            let _ = window.unminimize();
            let _ = window.set_focus();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{merge_app_settings_update, should_restore_main_on_reopen};
    use crate::settings::AppSettings;

    #[test]
    fn dock_reopen_restores_main_even_when_pet_window_is_visible() {
        assert!(should_restore_main_on_reopen(false));
        assert!(should_restore_main_on_reopen(true));
    }

    #[test]
    fn settings_update_preserves_missing_provider_plugins_and_clears_explicit_empty() {
        let mut current = AppSettings::default();
        current.provider_plugins.directories = vec!["/configured/providers".to_string()];
        let missing = merge_app_settings_update(serde_json::json!({}), current.clone()).unwrap();
        assert_eq!(
            missing.provider_plugins.directories,
            vec!["/configured/providers"]
        );

        let cleared = merge_app_settings_update(
            serde_json::json!({ "providerPlugins": { "directories": [] } }),
            current,
        )
        .unwrap();
        assert!(cleared.provider_plugins.directories.is_empty());
    }

    #[test]
    fn signaling_settings_normalize_preserve_legacy_updates_and_clear_explicitly() {
        let mut current = AppSettings::default();
        current.connection.signaling_service = Some("https://signal.example.com:8443".into());
        let preserved = merge_app_settings_update(serde_json::json!({}), current.clone()).unwrap();
        assert_eq!(preserved.connection.signaling_service, current.connection.signaling_service);
        let changed = merge_app_settings_update(serde_json::json!({"connection":{"signalingService":"172.96.254.12"}}), current.clone()).unwrap();
        assert_eq!(changed.connection.signaling_service.as_deref(), Some("https://172.96.254.12:8443"));
        let cleared = merge_app_settings_update(serde_json::json!({"connection":{"signalingService":""}}), current.clone()).unwrap();
        assert!(cleared.connection.signaling_service.is_none());
        assert!(merge_app_settings_update(serde_json::json!({"connection":{"signalingService":"http://insecure.example"}}), current).is_err());
    }
}
