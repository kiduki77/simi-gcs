//! The desktop shell's process: the service start, the tray, the app window and the bridge pipe.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(windows)]
fn main() {
    shell::run();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("simi-gcs-shell runs only on Windows.");
}

#[cfg(windows)]
mod shell {
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use cli_sandbox::bridge::{Allowed, GCS_PORT};
    use simi_gcs_shell::lifecycle::{APP_PATH, Effect, Event, Shell, server_answers};
    use simi_gcs_shell::locator::UserEnv;
    use simi_gcs_shell::pipe::{
        BridgeContext, PIPE_NAME, SERVICE_NAME, create_listener, debug_sddl, pipe_sddl, serve,
        service_sid,
    };
    use simi_gcs_shell::quit::{
        OneAnswer, QUIT_PROBE_DEADLINE, QuitDecision, check_quit, probe_finished, quit_prompt,
    };
    use simi_gcs_shell::runner::{RunContext, sweep_run_dirs};
    use simi_gcs_shell::services::{Pacing, Scm, bring_up};
    use simi_gcs_shell::tray::{self, WINDOW_LABEL};
    use tauri::{AppHandle, Manager, RunEvent, Url, WebviewUrl, WebviewWindowBuilder, WindowEvent};
    use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
    use tauri_plugin_notification::NotificationExt;

    /// How often the shell looks for the server while it waits.
    const SERVER_POLL: Duration = Duration::from_secs(1);
    /// How long the server may stay silent before the shell says so.
    const SERVER_PATIENCE: Duration = Duration::from_secs(120);

    type State = Arc<Mutex<Shell>>;

    pub fn run() {
        let state: State = Arc::default();
        let app = tauri::Builder::default()
            .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
                tray::show_window(app);
            }))
            .plugin(tauri_plugin_notification::init())
            .plugin(tauri_plugin_dialog::init())
            .setup({
                let state = Arc::clone(&state);
                move |app| {
                    let handle = app.handle().clone();
                    let quit_state = Arc::clone(&state);
                    tray::create(&handle, move |app| {
                        step(app, &quit_state, Event::QuitRequested);
                    })?;
                    tray::set_tooltip(&handle, &state.lock().expect("shell state").tooltip());
                    start_bridge(&handle, &state);
                    tauri::async_runtime::spawn(start_gcs(handle, state));
                    Ok(())
                }
            })
            .build(tauri::generate_context!())
            .expect("the shell starts");
        app.run(|_, event| {
            // With every window hidden the shell lives on in the tray; it ends only by quit.
            if let RunEvent::ExitRequested {
                api, code: None, ..
            } = event
            {
                api.prevent_exit();
            }
        });
    }

    fn step(app: &AppHandle, state: &State, event: Event) {
        let effects = state.lock().expect("shell state").step(event);
        for effect in effects {
            match effect {
                Effect::WatchServer => {
                    tauri::async_runtime::spawn(watch_server(app.clone(), Arc::clone(state)));
                }
                Effect::OpenApp => open_app(app),
                Effect::Tooltip(text) => tray::set_tooltip(app, &text),
                Effect::Notify(text) => {
                    let _ = app
                        .notification()
                        .builder()
                        .title("Simi GCS")
                        .body(text)
                        .show();
                }
                Effect::CheckQuit => {
                    tauri::async_runtime::spawn(check_before_quit(app.clone(), Arc::clone(state)));
                }
                Effect::AskToQuit(decision) => ask_to_quit(app, state, &decision),
                Effect::Exit => app.exit(0),
            }
        }
    }

    async fn start_gcs(app: AppHandle, state: State) {
        let event = match bring_up(&Scm, Pacing::PRODUCT).await {
            Ok(()) => Event::ServiceRunning,
            Err(error) => Event::ServiceFailed(error),
        };
        step(&app, &state, event);
    }

    async fn check_before_quit(app: AppHandle, state: State) {
        let deadline = Instant::now() + QUIT_PROBE_DEADLINE;
        let joined =
            tauri::async_runtime::spawn_blocking(move || check_quit(GCS_PORT, deadline)).await;
        step(&app, &state, probe_finished(joined));
    }

    /// The native quit dialog, in front of the app window when there is one. Closing it, or a
    /// dialog that never answers, counts as cancel.
    fn ask_to_quit(app: &AppHandle, state: &State, decision: &QuitDecision) {
        let answer = OneAnswer::new({
            let app = app.clone();
            let state = Arc::clone(state);
            move |confirmed| step(&app, &state, Event::QuitAnswered { confirmed })
        });
        let mut dialog = app
            .dialog()
            .message(quit_prompt(decision))
            .title("Simi GCS 종료")
            .kind(MessageDialogKind::Warning)
            .buttons(MessageDialogButtons::OkCancelCustom(
                "종료".to_owned(),
                "취소".to_owned(),
            ));
        if let Some(window) = app.get_webview_window(WINDOW_LABEL) {
            dialog = dialog.parent(&window);
        }
        dialog.show(move |confirmed| answer.answer(confirmed));
    }

    async fn watch_server(app: AppHandle, state: State) {
        let began = tokio::time::Instant::now();
        let mut said_silent = false;
        loop {
            let answers = tauri::async_runtime::spawn_blocking(|| server_answers(GCS_PORT))
                .await
                .unwrap_or(false);
            if answers {
                return step(&app, &state, Event::ServerAnswered);
            }
            if !said_silent && began.elapsed() >= SERVER_PATIENCE {
                said_silent = true;
                step(&app, &state, Event::ServerSilent);
            }
            tokio::time::sleep(SERVER_POLL).await;
        }
    }

    fn open_app(app: &AppHandle) {
        if app.get_webview_window(WINDOW_LABEL).is_some() {
            return tray::show_window(app);
        }
        let url = Url::parse(&format!("http://127.0.0.1:{GCS_PORT}{APP_PATH}"))
            .expect("the app URL is fixed");
        let built = WebviewWindowBuilder::new(app, WINDOW_LABEL, WebviewUrl::External(url))
            .title("Simi GCS")
            .inner_size(1440.0, 900.0)
            .min_inner_size(1024.0, 640.0)
            .build();
        let Ok(window) = built else {
            return;
        };
        let closing = window.clone();
        window.on_window_event(move |event| {
            // Closing the window hides it; the shell stays in the tray.
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = closing.hide();
            }
        });
    }

    fn run_root() -> PathBuf {
        let local = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        local.join("Simi GCS").join("assistant-runs")
    }

    fn start_bridge(app: &AppHandle, state: &State) {
        let sddl = if cfg!(debug_assertions) {
            debug_sddl()
        } else {
            pipe_sddl(&service_sid(SERVICE_NAME))
        };
        let context = Arc::new(BridgeContext {
            shell_version: env!("CARGO_PKG_VERSION").to_owned(),
            user: std::env::var("USERNAME").unwrap_or_default(),
            run: RunContext {
                allowed: Allowed { gcs_port: GCS_PORT },
                run_root: run_root(),
                locate: Arc::new(UserEnv),
                on_spawn: None,
            },
        });
        let app = app.clone();
        let state = Arc::clone(state);
        tauri::async_runtime::spawn(async move {
            match create_listener(PIPE_NAME, &sddl) {
                Ok(listener) => {
                    let _ = std::fs::create_dir_all(&context.run.run_root);
                    sweep_run_dirs(&context.run.run_root);
                    serve(listener, context).await;
                }
                Err(error) => {
                    eprintln!("the assistant bridge pipe was not made: {error}");
                    step(&app, &state, Event::BridgeUnavailable);
                }
            }
        });
    }
}
