#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use anyhow::{Result, anyhow, bail};
use chrono::Local;
use server_on_core::config::{
    HealthCheckConfig, RestartPolicy, RuntimeConfig, ServiceDefinition, ServiceDependency,
    ServiceId, ServiceOrigin, ThemePreference, WindowsShell,
};
use server_on_core::discovery::{ContainerInfo, DiscoverySnapshot, DockerEngineState};
use server_on_core::event::{DaemonEvent, LogEvent};
use server_on_core::paths::AppPaths;
use server_on_core::protocol::{Command, ResponseData};
use server_on_core::state::{
    DaemonSnapshot, HealthState, OperationKind, ServiceState, ServiceView,
};
use server_on_daemon::ipc::DaemonClient;
use slint::{
    ComponentHandle, Model, ModelRc, SharedString, VecModel, Weak, invoke_from_event_loop,
};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::runtime::Handle;
use tokio::sync::Notify;

mod logs;
mod metrics;
mod single_instance;

use single_instance::SingleInstance;

slint::include_modules!();

// 布局常量，与 ui/app.slint 中的固定高度保持一致，用于键盘导航时把选中行滚动到可见范围。
const HEADER_HEIGHT: f32 = 56.0;
const STRIP_HEIGHT: f32 = 44.0;
const PANES_BOTTOM: f32 = 12.0;
const STATUS_HEIGHT: f32 = 26.0;
const BANNER_HEIGHT: f32 = 36.0;
const LIST_HEADER_HEIGHT: f32 = 44.0;
const BATCH_BAR_HEIGHT: f32 = 44.0;
const GROUP_ROW_HEIGHT: f32 = 28.0;
const SERVICE_ROW_HEIGHT: f32 = 56.0;

const HISTORY_CAP: usize = 20;
const TOAST_CAP: usize = 4;

#[derive(Clone)]
struct RowRef {
    header: bool,
    id: String,
}

struct SharedState {
    snapshot: DaemonSnapshot,
    selected_id: String,
    logs: logs::LogBuffer,
    metrics: Option<server_on_core::metrics::ServiceMetrics>,
    cpu_history: Vec<f32>,
    memory_history: Vec<f64>,
    draft: bool,
    config_revision: u64,
    save_generation: u64,
    pending: HashMap<String, OperationKind>,
    checked: BTreeSet<String>,
    batch_mode: bool,
    history: HashMap<String, Vec<HistoryItem>>,
    visible_rows: Vec<RowRef>,
}

impl SharedState {
    fn new() -> Self {
        Self {
            snapshot: DaemonSnapshot {
                daemon_version: env!("CARGO_PKG_VERSION").into(),
                services: Vec::new(),
                discovery: DiscoverySnapshot::default(),
                discovered_at: None,
            },
            selected_id: String::new(),
            logs: logs::LogBuffer::default(),
            metrics: None,
            cpu_history: Vec::new(),
            memory_history: Vec::new(),
            draft: false,
            config_revision: 0,
            save_generation: 0,
            pending: HashMap::new(),
            checked: BTreeSet::new(),
            batch_mode: false,
            history: HashMap::new(),
            visible_rows: Vec::new(),
        }
    }

    fn edit_config(&mut self) {
        self.config_revision = self.config_revision.wrapping_add(1);
    }

    fn begin_config_save(&mut self) -> (u64, u64) {
        self.save_generation = self.save_generation.wrapping_add(1);
        (self.config_revision, self.save_generation)
    }

    fn complete_config_save(
        &mut self,
        revision: u64,
        generation: u64,
        service_id: String,
    ) -> Option<bool> {
        if generation != self.save_generation {
            return None;
        }
        if revision != self.config_revision {
            return Some(false);
        }
        self.selected_id = service_id;
        self.draft = false;
        Some(true)
    }

    fn push_history(&mut self, id: &str, item: HistoryItem) {
        let items = self.history.entry(id.to_owned()).or_default();
        items.insert(0, item);
        items.truncate(HISTORY_CAP);
    }
}

#[derive(Clone)]
struct ViewData {
    snapshot: DaemonSnapshot,
    selected_id: String,
    draft: bool,
    pending: HashMap<String, OperationKind>,
    checked: BTreeSet<String>,
    batch_mode: bool,
    history: Vec<HistoryItem>,
}

struct RenderResult {
    selected: String,
    rows: Vec<RowRef>,
}

fn view_from(shared: &SharedState, snapshot: DaemonSnapshot) -> ViewData {
    ViewData {
        snapshot,
        selected_id: shared.selected_id.clone(),
        draft: shared.draft,
        pending: shared.pending.clone(),
        checked: shared.checked.clone(),
        batch_mode: shared.batch_mode,
        history: shared
            .history
            .get(shared.selected_id.as_str())
            .cloned()
            .unwrap_or_default(),
    }
}

#[derive(Clone)]
struct AppContext {
    runtime: Handle,
    window: Weak<AppWindow>,
    tray: Weak<AppTray>,
    client: Arc<Mutex<Option<DaemonClient>>>,
    shared: Arc<Mutex<SharedState>>,
    retry: Arc<Notify>,
}

impl AppContext {
    fn spawn<F>(&self, future: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        std::mem::drop(self.runtime.spawn(future));
    }

    fn client(&self) -> Result<DaemonClient> {
        self.client
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| anyhow!("守护进程尚未连接"))
    }

    fn view_data(&self) -> ViewData {
        let shared = self.shared.lock().unwrap();
        let snapshot = shared.snapshot.clone();
        view_from(&shared, snapshot)
    }

    fn render_now(&self) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let view = self.view_data();
        let result = render_services(&window, &view);
        let mut shared = self.shared.lock().unwrap();
        if shared.selected_id != result.selected {
            shared.edit_config();
        }
        shared.selected_id = result.selected;
        shared.visible_rows = result.rows;
        drop(shared);
        update_tray(&self.tray, &view.snapshot);
    }

    fn render_async(&self, snapshot: DaemonSnapshot) {
        let window = self.window.clone();
        let tray = self.tray.clone();
        let shared = self.shared.clone();
        let context = self.clone();
        let _ = invoke_from_event_loop(move || {
            let Some(window) = window.upgrade() else {
                return;
            };
            let view = {
                let shared = shared.lock().unwrap();
                view_from(&shared, snapshot.clone())
            };
            let preferred = view.selected_id.clone();
            let result = render_services(&window, &view);
            let selection_changed = result.selected != preferred;
            {
                let mut shared = shared.lock().unwrap();
                if selection_changed {
                    shared.edit_config();
                }
                shared.selected_id = result.selected;
                shared.visible_rows = result.rows;
            }
            update_tray(&tray, &snapshot);
            if selection_changed {
                context.clear_logs();
                let load_context = context.clone();
                context.spawn(async move {
                    if let Err(error) = load_selected_logs(load_context.clone()).await {
                        load_context.set_status(format!("读取日志失败：{error:#}"));
                    }
                });
            }
        });
    }

    fn render_shared_async(&self) {
        let snapshot = self.shared.lock().unwrap().snapshot.clone();
        self.render_async(snapshot);
    }

    fn render_history_async(&self) {
        let (selected, history) = {
            let shared = self.shared.lock().unwrap();
            (
                shared.selected_id.clone(),
                shared
                    .history
                    .get(shared.selected_id.as_str())
                    .cloned()
                    .unwrap_or_default(),
            )
        };
        let window = self.window.clone();
        let _ = invoke_from_event_loop(move || {
            let Some(window) = window.upgrade() else {
                return;
            };
            if window.get_selected_service_id() == selected {
                window.set_history(ModelRc::new(VecModel::from(history)));
            }
        });
    }

    fn set_connection(&self, connected: bool, message: String) {
        let window = self.window.clone();
        let _ = invoke_from_event_loop(move || {
            if let Some(window) = window.upgrade() {
                window.set_daemon_connected(connected);
                window.set_daemon_status(SharedString::from(message));
            }
        });
    }

    fn set_flag(&self, apply: impl FnOnce(&AppWindow) + Send + 'static) {
        let window = self.window.clone();
        let _ = invoke_from_event_loop(move || {
            if let Some(window) = window.upgrade() {
                apply(&window);
            }
        });
    }

    fn set_status(&self, message: String) {
        self.set_flag(move |window| window.set_daemon_status(SharedString::from(message)));
    }

    fn set_discovery_running(&self, running: bool) {
        self.set_flag(move |window| window.set_discovery_running(running));
    }

    fn finish_config_save(&self, revision: u64, generation: u64, service_id: String) {
        let window = self.window.clone();
        let shared = self.shared.clone();
        let context = self.clone();
        let _ = invoke_from_event_loop(move || {
            let Some(apply) = shared
                .lock()
                .unwrap()
                .complete_config_save(revision, generation, service_id)
            else {
                return;
            };
            if let Some(window) = window.upgrade() {
                window.set_config_saving(false);
                if apply {
                    window.set_config_dirty(false);
                    context.render_shared_async();
                }
            }
        });
    }

    fn finish_config_save_error(&self, generation: u64) {
        let window = self.window.clone();
        let shared = self.shared.clone();
        let _ = invoke_from_event_loop(move || {
            if shared.lock().unwrap().save_generation != generation {
                return;
            }
            if let Some(window) = window.upgrade() {
                window.set_config_saving(false);
            }
        });
    }

    fn render_logs_replace_async(&self) {
        let (selected, epoch) = {
            let shared = self.shared.lock().unwrap();
            (shared.selected_id.clone(), shared.logs.epoch())
        };
        let window = self.window.clone();
        let shared = self.shared.clone();
        let _ = invoke_from_event_loop(move || {
            if let Some(window) = window.upgrade() {
                replace_logs_from_shared(&window, &shared, &selected, epoch);
            }
        });
    }

    fn reset_log_view(&self) {
        self.shared.lock().unwrap().logs.invalidate();
        self.render_logs_replace_async();
    }

    fn flush_logs_async(&self) {
        let (selected, delta) = {
            let mut shared = self.shared.lock().unwrap();
            (shared.selected_id.clone(), shared.logs.take_delta())
        };
        let Some(delta) = delta else {
            return;
        };
        let added = delta.pending.len() as i32;
        let window = self.window.clone();
        let shared = self.shared.clone();
        let _ = invoke_from_event_loop(move || {
            let Some(window) = window.upgrade() else {
                return;
            };
            let (total, replace, counts) = {
                let shared = shared.lock().unwrap();
                if shared.selected_id != selected
                    || shared.logs.epoch() != delta.epoch
                    || window.get_selected_service_id() != selected
                    || window.get_log_epoch() != delta.epoch
                {
                    return;
                }
                let replace = delta.pending.len() + delta.evicted.len() > 512;
                (
                    shared.logs.len(),
                    replace,
                    logs::stream_counts(shared.logs.logs()),
                )
            };
            set_stream_counts(&window, counts);
            if replace {
                replace_logs_from_shared(&window, &shared, &selected, delta.epoch);
                return;
            }
            if append_log_delta(&window, &delta) {
                window.set_log_count(total as i32);
                if !window.get_log_follow() {
                    window.set_log_new_count(window.get_log_new_count() + added);
                }
                bump_log_generation(&window);
                return;
            }

            // A large eviction or an out-of-sync model is cheaper and safer to
            // replace once than to repair row by row.
            replace_logs_from_shared(&window, &shared, &selected, delta.epoch);
        });
    }

    fn clear_logs(&self) {
        self.shared.lock().unwrap().logs.clear();
        self.render_logs_replace_async();
    }

    fn toast(
        &self,
        kind: &str,
        title: impl Into<String>,
        detail: impl Into<String>,
        action: &str,
        action_kind: &str,
    ) {
        let window = self.window.clone();
        let item = ToastItem {
            id: 0,
            kind: kind.into(),
            title: title.into().into(),
            detail: detail.into().into(),
            action: action.into(),
            action_kind: action_kind.into(),
        };
        let _ = invoke_from_event_loop(move || {
            let Some(window) = window.upgrade() else {
                return;
            };
            let model = window.get_toasts();
            let Some(model) = model.as_any().downcast_ref::<VecModel<ToastItem>>() else {
                return;
            };
            let mut next = 1;
            for index in 0..model.row_count() {
                if let Some(row) = model.row_data(index) {
                    next = next.max(row.id + 1);
                }
            }
            let mut item = item;
            item.id = next;
            model.push(item);
            while model.row_count() > TOAST_CAP {
                model.remove(0);
            }
        });
    }

    fn set_error(
        &self,
        title: impl Into<String>,
        message: impl Into<String>,
        detail: impl Into<String>,
        tip: impl Into<String>,
    ) {
        let window = self.window.clone();
        let (title, message, detail, tip) =
            (title.into(), message.into(), detail.into(), tip.into());
        let _ = invoke_from_event_loop(move || {
            if let Some(window) = window.upgrade() {
                window.invoke_set_error(title.into(), message.into(), detail.into(), tip.into());
            }
        });
    }

    fn set_batch_results(&self, title: String, results: Vec<BatchResultItem>) {
        let window = self.window.clone();
        let _ = invoke_from_event_loop(move || {
            if let Some(window) = window.upgrade() {
                window.set_batch_results(ModelRc::new(VecModel::from(results)));
                window.invoke_open_batch_results(title.into());
            }
        });
    }

    fn set_remove_info(&self, name: String, message: String, blocked: bool) {
        let window = self.window.clone();
        let _ = invoke_from_event_loop(move || {
            if let Some(window) = window.upgrade() {
                window.invoke_set_remove_info(name.into(), message.into(), blocked);
            }
        });
    }
}

fn main() -> Result<()> {
    let Some(instance) = SingleInstance::acquire()? else {
        return Ok(());
    };
    let runtime = tokio::runtime::Runtime::new()?;
    let window = AppWindow::new()?;
    window.set_rows(ModelRc::new(VecModel::from(Vec::<ListRow>::new())));
    window.set_logs(ModelRc::new(VecModel::from(Vec::<LogLine>::new())));
    window.set_recent_logs(ModelRc::new(VecModel::from(Vec::<LogLine>::new())));
    window.set_env_rows(ModelRc::new(VecModel::from(Vec::<EnvRow>::new())));
    window.set_dep_rows(ModelRc::new(VecModel::from(Vec::<DepRow>::new())));
    window.set_history(ModelRc::new(VecModel::from(Vec::<HistoryItem>::new())));
    window.set_toasts(ModelRc::new(VecModel::from(Vec::<ToastItem>::new())));
    window.set_batch_results(ModelRc::new(VecModel::from(Vec::<BatchResultItem>::new())));
    let tray = AppTray::new()?;
    tray.show()?;
    instance.watch_activation(window.as_weak());
    window.set_app_version(env!("CARGO_PKG_VERSION").into());
    window.set_daemon_connected(false);
    window.set_daemon_status("正在连接守护进程…".into());
    let context = AppContext {
        runtime: runtime.handle().clone(),
        window: window.as_weak(),
        tray: tray.as_weak(),
        client: Arc::new(Mutex::new(None)),
        shared: Arc::new(Mutex::new(SharedState::new())),
        retry: Arc::new(Notify::new()),
    };
    context.render_now();

    tray.on_open_window({
        let window = window.as_weak();
        move || {
            if let Some(window) = window.upgrade() {
                let _ = window.show();
                window.window().set_minimized(false);
            }
        }
    });
    tray.on_refresh_requested({
        let context = context.clone();
        move || spawn_refresh_discovery(context.clone())
    });
    tray.on_quit_requested({
        let tray = tray.as_weak();
        move || {
            if let Some(tray) = tray.upgrade() {
                let _ = tray.hide();
            }
            let _ = slint::quit_event_loop();
        }
    });
    window.window().on_close_requested({
        let window_handle = window.as_weak();
        move || {
            let close_to_tray = window_handle
                .upgrade()
                .map(|window| window.get_close_to_tray())
                .unwrap_or(true);
            if close_to_tray {
                slint::CloseRequestResponse::HideWindow
            } else {
                let _ = slint::quit_event_loop();
                slint::CloseRequestResponse::HideWindow
            }
        }
    });

    window.on_select_service({
        let context = context.clone();
        move |id| select_service(&context, id.to_string())
    });
    window.on_move_selection({
        let context = context.clone();
        move |step| move_selection(&context, step)
    });
    window.on_toggle_check({
        let context = context.clone();
        let window_handle = window.as_weak();
        move |id| {
            let id = id.to_string();
            let checked = {
                let mut shared = context.shared.lock().unwrap();
                if shared.checked.contains(&id) {
                    shared.checked.remove(&id);
                    false
                } else {
                    shared.checked.insert(id.clone());
                    true
                }
            };
            if let Some(window) = window_handle.upgrade() {
                update_row_checked(&window, &id, checked);
            }
        }
    });
    window.on_set_batch_mode({
        let context = context.clone();
        let window_handle = window.as_weak();
        move |on| {
            {
                let mut shared = context.shared.lock().unwrap();
                shared.batch_mode = on;
                if !on {
                    shared.checked.clear();
                }
            }
            if let Some(window) = window_handle.upgrade() {
                window.set_batch_mode(on);
            }
            context.render_now();
        }
    });
    window.on_start_service({
        let context = context.clone();
        move |id| {
            spawn_operation(
                context.clone(),
                ServiceId::from_string(id.to_string()),
                Operation::Start,
                None,
            );
        }
    });
    window.on_stop_service({
        let context = context.clone();
        move |id| {
            spawn_operation(
                context.clone(),
                ServiceId::from_string(id.to_string()),
                Operation::Stop,
                None,
            );
        }
    });
    window.on_restart_service({
        let context = context.clone();
        move |id| {
            spawn_operation(
                context.clone(),
                ServiceId::from_string(id.to_string()),
                Operation::Restart,
                None,
            );
        }
    });
    window.on_batch_operation({
        let context = context.clone();
        move |op| {
            let operation = match op.as_str() {
                "stop" => Operation::Stop,
                "restart" => Operation::Restart,
                _ => Operation::Start,
            };
            spawn_batch(context.clone(), operation);
        }
    });
    window.on_context_menu_opened({
        let context = context.clone();
        let window_handle = window.as_weak();
        move |id| {
            let id = id.to_string();
            let view = context.view_data();
            let Some(service) = view
                .snapshot
                .services
                .iter()
                .find(|service| service.definition.id.as_str() == id)
            else {
                return;
            };
            let item = service_item(
                &view.snapshot,
                service,
                view.pending.get(id.as_str()).copied(),
                view.checked.contains(&id),
                "",
            );
            if let Some(window) = window_handle.upgrade() {
                window.set_ctx_item(item);
            }
        }
    });
    window.on_remove_requested({
        let context = context.clone();
        move |id| {
            let id = id.to_string();
            let view = context.view_data();
            let Some(service) = view
                .snapshot
                .services
                .iter()
                .find(|service| service.definition.id.as_str() == id)
            else {
                return;
            };
            let state = effective_state(service, view.pending.get(id.as_str()).copied());
            let blocked = matches!(
                state,
                "starting" | "stopping" | "restarting" | "running" | "degraded"
            );
            let message = if blocked {
                "服务正在运行，daemon 会拒绝删除。请先停止服务。"
            } else if matches!(
                service.definition.runtime,
                RuntimeConfig::DockerContainer { .. }
            ) {
                "容器由 Docker Engine 管理：从列表移除后，容器本身不受影响。"
            } else {
                "删除后配置会从 config.json 移除，daemon 会保留一份备份。"
            };
            context.set_remove_info(service.definition.name.clone(), message.into(), blocked);
        }
    });
    window.on_remove_service({
        let context = context.clone();
        move |id| remove_service(context.clone(), id.to_string())
    });
    window.on_duplicate_service({
        let context = context.clone();
        let window_handle = window.as_weak();
        move |id| {
            let Some(window) = window_handle.upgrade() else {
                return;
            };
            let snapshot = context.shared.lock().unwrap().snapshot.clone();
            let Some(service) = snapshot
                .services
                .iter()
                .find(|service| service.definition.id.as_str() == id.as_str())
            else {
                return;
            };
            let definition = &service.definition;
            let is_wsl = matches!(definition.runtime, RuntimeConfig::WslScript { .. });
            let distribution = match &definition.runtime {
                RuntimeConfig::WslScript { distribution, .. } => distribution.clone(),
                _ => String::new(),
            };
            let config = draft_config(is_wsl, &distribution, Some(definition));
            let environment = environment_rows(definition);
            set_draft(&window, &context, config, environment, Vec::new());
        }
    });
    window.on_dependency_added({
        let context = context.clone();
        let window_handle = window.as_weak();
        move |id| {
            let id = id.to_string();
            let Some(window) = window_handle.upgrade() else {
                return;
            };
            let snapshot = context.shared.lock().unwrap().snapshot.clone();
            let Some(service) = snapshot
                .services
                .iter()
                .find(|service| service.definition.id.as_str() == id)
            else {
                return;
            };
            let rows = window.get_dep_rows();
            let Some(rows) = rows.as_any().downcast_ref::<VecModel<DepRow>>() else {
                return;
            };
            let exists = (0..rows.row_count())
                .any(|index| rows.row_data(index).is_some_and(|row| row.id == id));
            if exists {
                return;
            }
            rows.push(DepRow {
                id: id.clone().into(),
                name: service.definition.name.clone().into(),
                condition: "healthy".into(),
            });
            window.set_config_dirty(true);
            context.shared.lock().unwrap().edit_config();
        }
    });
    window.on_refresh_discovery({
        let context = context.clone();
        move || spawn_refresh_discovery(context.clone())
    });
    window.on_retry_connection({
        let context = context.clone();
        move || context.retry.notify_one()
    });
    window.on_create_service({
        let context = context.clone();
        let window_handle = window.as_weak();
        move |kind| {
            let Some(window) = window_handle.upgrade() else {
                return;
            };
            let is_wsl = kind == "wsl";
            let distribution = context
                .shared
                .lock()
                .unwrap()
                .snapshot
                .discovery
                .distributions
                .first()
                .map(|distribution| distribution.name.clone())
                .unwrap_or_else(|| "Ubuntu".into());
            let config = draft_config(is_wsl, &distribution, None);
            set_draft(&window, &context, config, Vec::new(), Vec::new());
        }
    });
    window.on_config_edited({
        let context = context.clone();
        move || {
            let mut shared = context.shared.lock().unwrap();
            shared.edit_config();
        }
    });
    window.on_save_service({
        let context = context.clone();
        let window_handle = window.as_weak();
        move |config| {
            let Some(window) = window_handle.upgrade() else {
                return;
            };
            // Read the dynamic rows on the UI thread before handing the save
            // to the async runtime.
            let environment = collect_env_rows(&window);
            let dependencies = collect_dep_rows(&window);
            let name = config.name.to_string();
            let context = context.clone();
            let (revision, generation) = context.shared.lock().unwrap().begin_config_save();
            context.clone().spawn(async move {
                let result = save_service(context.clone(), config, environment, dependencies).await;
                match result {
                    Ok(service_id) => {
                        context.finish_config_save(revision, generation, service_id);
                        context.set_connection(true, "配置已保存".into());
                        context.toast(
                            "success",
                            format!("配置已保存 · {name}"),
                            "daemon 已校验并应用",
                            "",
                            "",
                        );
                    }
                    Err(error) => {
                        context.finish_config_save_error(generation);
                        let message = format!("{error:#}");
                        context.set_status(format!("保存失败：{message}"));
                        context.set_error(
                            format!("保存失败 · {name}"),
                            "daemon 拒绝了这次保存，或配置没有通过校验。",
                            message.clone(),
                            tip_for(&message),
                        );
                        context.toast(
                            "error",
                            format!("保存失败 · {name}"),
                            first_line(&message),
                            "查看详情",
                            "error",
                        );
                    }
                }
            });
        }
    });
    window.on_discard_config({
        let context = context.clone();
        let window_handle = window.as_weak();
        move || {
            {
                let mut shared = context.shared.lock().unwrap();
                if shared.draft {
                    shared.draft = false;
                    shared.selected_id.clear();
                }
                shared.edit_config();
            }
            if let Some(window) = window_handle.upgrade() {
                window.set_config_dirty(false);
                window.set_config_saving(false);
            }
            context.render_now();
            context.toast("info", "已放弃更改", "", "", "");
        }
    });
    window.on_search_changed({
        let context = context.clone();
        move |_| context.render_now()
    });
    window.on_filter_changed({
        let context = context.clone();
        move |_| context.render_now()
    });
    window.on_env_changed({
        let context = context.clone();
        move |_| context.render_now()
    });
    window.on_sort_changed({
        let context = context.clone();
        move |_| context.render_now()
    });
    window.on_log_filter_changed({
        let context = context.clone();
        move |_| context.reset_log_view()
    });
    window.on_toggle_theme({
        let context = context.clone();
        move |dark| {
            let context = context.clone();
            context.clone().spawn(async move {
                let result = async {
                    let client = context.client()?;
                    let response = client.request(Command::GetSettings).await?;
                    let ResponseData::Settings(mut settings) = response else {
                        bail!("守护进程返回了无效设置");
                    };
                    settings.theme = if dark {
                        ThemePreference::Dark
                    } else {
                        ThemePreference::Light
                    };
                    client.request(Command::UpdateSettings(settings)).await?;
                    Ok::<(), anyhow::Error>(())
                }
                .await;
                if let Err(error) = result {
                    context.set_status(format!("主题保存失败：{error:#}"));
                }
            });
        }
    });
    window.on_tab_changed(|_| {});
    window.on_log_follow_toggled({
        let window_handle = window.as_weak();
        move |follow| {
            let Some(window) = window_handle.upgrade() else {
                return;
            };
            if follow {
                window.set_log_new_count(0);
            }
        }
    });
    window.on_log_stream_changed({
        let context = context.clone();
        move |_| context.reset_log_view()
    });
    window.on_dismiss_toast({
        let window_handle = window.as_weak();
        move |id| {
            let Some(window) = window_handle.upgrade() else {
                return;
            };
            let model = window.get_toasts();
            let Some(model) = model.as_any().downcast_ref::<VecModel<ToastItem>>() else {
                return;
            };
            for index in 0..model.row_count() {
                if model.row_data(index).is_some_and(|row| row.id == id) {
                    model.remove(index);
                    break;
                }
            }
        }
    });
    window.on_clear_logs({
        let context = context.clone();
        move || context.clear_logs()
    });
    window.on_copy_logs({
        let context = context.clone();
        move || {
            let Some((name, text, count)) = selected_log_text(&context) else {
                return;
            };
            match set_clipboard_text(&text) {
                Ok(()) => context.toast(
                    "info",
                    format!("已复制 {count} 条日志 · {name}"),
                    "",
                    "",
                    "",
                ),
                Err(error) => context.toast("error", "复制日志失败", error.to_string(), "", ""),
            }
        }
    });
    window.on_export_logs({
        let context = context.clone();
        move || export_logs(&context)
    });
    window.on_copy_text({
        let context = context.clone();
        move |text| {
            let text = text.to_string();
            match set_clipboard_text(&text) {
                Ok(()) => context.toast("info", "已复制到剪贴板", "", "", ""),
                Err(error) => context.toast("error", "复制失败", error.to_string(), "", ""),
            }
        }
    });
    window.on_copy_config({
        let context = context.clone();
        move || {
            let snapshot = context.shared.lock().unwrap().snapshot.clone();
            let selected = context.shared.lock().unwrap().selected_id.clone();
            let Some(service) = snapshot
                .services
                .iter()
                .find(|service| service.definition.id.as_str() == selected)
            else {
                return;
            };
            let text = format!("{:#?}", service.definition);
            match set_clipboard_text(&text) {
                Ok(()) => context.toast(
                    "info",
                    format!("已复制配置 · {}", service.definition.name),
                    "",
                    "",
                    "",
                ),
                Err(error) => context.toast("error", "复制失败", error.to_string(), "", ""),
            }
        }
    });

    context.clone().spawn(maintain_connection(context.clone()));
    context
        .clone()
        .spawn(crate::metrics::watch(context.clone()));

    window.run()?;
    Ok(())
}

fn select_service(context: &AppContext, id: String) {
    if let Some(window) = context.window.upgrade() {
        window.set_config_dirty(false);
        window.set_config_saving(false);
    }
    {
        let mut shared = context.shared.lock().unwrap();
        shared.selected_id = id;
        shared.draft = false;
        shared.edit_config();
    }
    context.clear_logs();
    crate::metrics::reset(context.clone());
    context.render_now();
    let context = context.clone();
    context.clone().spawn(async move {
        if let Err(error) = load_selected_logs(context.clone()).await {
            context.set_status(format!("读取日志失败：{error:#}"));
        }
    });
}

fn move_selection(context: &AppContext, step: i32) {
    let (rows, current) = {
        let shared = context.shared.lock().unwrap();
        (shared.visible_rows.clone(), shared.selected_id.clone())
    };
    let services: Vec<&RowRef> = rows.iter().filter(|row| !row.header).collect();
    if services.is_empty() {
        return;
    }
    let target = match services.iter().position(|row| row.id == current) {
        Some(index) => {
            let next = index as i64 + step as i64;
            if next < 0 || next >= services.len() as i64 {
                None
            } else {
                Some(services[next as usize].id.clone())
            }
        }
        None => Some(if step >= 0 {
            services[0].id.clone()
        } else {
            services[services.len() - 1].id.clone()
        }),
    };
    let Some(id) = target else {
        return;
    };
    if id != current {
        select_service(context, id.clone());
    }
    reveal_row(context, &id);
}

fn reveal_row(context: &AppContext, id: &str) {
    let Some(window) = context.window.upgrade() else {
        return;
    };
    let rows = context.shared.lock().unwrap().visible_rows.clone();
    let Some(index) = rows.iter().position(|row| !row.header && row.id == id) else {
        return;
    };
    let top: f32 = rows[..index]
        .iter()
        .map(|row| {
            if row.header {
                GROUP_ROW_HEIGHT
            } else {
                SERVICE_ROW_HEIGHT
            }
        })
        .sum();
    let view_height = list_view_height(&window);
    let scroll_top = -window.get_list_scroll_y();
    if top < scroll_top {
        window.set_list_scroll_y(-top);
    } else if top + SERVICE_ROW_HEIGHT > scroll_top + view_height {
        window.set_list_scroll_y(-(top + SERVICE_ROW_HEIGHT - view_height));
    }
}

fn list_view_height(window: &AppWindow) -> f32 {
    let scale = window.window().scale_factor().max(0.1);
    let total = window.window().size().height as f32 / scale;
    let banner = if window.get_daemon_connected() || window.get_initial_loading() {
        0.0
    } else {
        BANNER_HEIGHT
    };
    let batch = if window.get_batch_mode() {
        BATCH_BAR_HEIGHT
    } else {
        0.0
    };
    (total
        - HEADER_HEIGHT
        - STRIP_HEIGHT
        - PANES_BOTTOM
        - STATUS_HEIGHT
        - banner
        - LIST_HEADER_HEIGHT
        - batch)
        .max(SERVICE_ROW_HEIGHT)
}

fn update_row_checked(window: &AppWindow, id: &str, checked: bool) {
    let rows = window.get_rows();
    let Some(rows) = rows.as_any().downcast_ref::<VecModel<ListRow>>() else {
        return;
    };
    for index in 0..rows.row_count() {
        let Some(mut row) = rows.row_data(index) else {
            continue;
        };
        if row.kind == "service" && row.service.id == id {
            row.service.checked = checked;
            rows.set_row_data(index, row);
            break;
        }
    }
    let count = (0..rows.row_count())
        .filter_map(|index| rows.row_data(index))
        .filter(|row| row.kind == "service" && row.service.checked)
        .count();
    window.set_checked_count(count as i32);
}

fn spawn_refresh_discovery(context: AppContext) {
    context.set_discovery_running(true);
    context.clone().spawn(async move {
        let result = async {
            let client = context.client()?;
            client.request(Command::RefreshDiscovery).await?;
            refresh_snapshot(context.clone()).await
        }
        .await;
        context.set_discovery_running(false);
        match result {
            Ok(()) => {
                context.set_connection(true, "守护进程已连接".into());
                context.toast("success", "自动发现完成", "服务与容器状态已更新", "", "");
            }
            Err(error) => {
                let message = format!("{error:#}");
                context.set_status(format!("自动发现失败：{message}"));
                context.toast("error", "自动发现失败", first_line(&message), "", "");
            }
        }
    });
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Operation {
    Start,
    Stop,
    Restart,
}

impl Operation {
    fn command(self, service_id: &ServiceId) -> Command {
        match self {
            Operation::Start => Command::StartService {
                service_id: service_id.clone(),
            },
            Operation::Stop => Command::StopService {
                service_id: service_id.clone(),
            },
            Operation::Restart => Command::RestartService {
                service_id: service_id.clone(),
            },
        }
    }

    fn kind(self) -> OperationKind {
        match self {
            Operation::Start => OperationKind::Start,
            Operation::Stop => OperationKind::Stop,
            Operation::Restart => OperationKind::Restart,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Operation::Start => "启动",
            Operation::Stop => "停止",
            Operation::Restart => "重启",
        }
    }
}

struct BatchCollector {
    title: String,
    pending: usize,
    results: Vec<BatchResultItem>,
}

fn spawn_operation(
    context: AppContext,
    service_id: ServiceId,
    operation: Operation,
    batch: Option<Arc<Mutex<BatchCollector>>>,
) {
    let id = service_id.as_str().to_owned();
    let name = {
        let mut shared = context.shared.lock().unwrap();
        if shared.pending.contains_key(&id) {
            return;
        }
        shared.pending.insert(id.clone(), operation.kind());
        shared
            .snapshot
            .services
            .iter()
            .find(|service| service.definition.id.as_str() == id)
            .map(|service| service.definition.name.clone())
            .unwrap_or_else(|| id.clone())
    };
    // The row and the action buttons switch to their in-progress state before
    // the daemon answers, so a click always has an immediate effect.
    context.render_now();
    context.clone().spawn(async move {
        let result = async {
            let client = context.client()?;
            client.request(operation.command(&service_id)).await?;
            refresh_snapshot(context.clone()).await
        }
        .await;
        context.shared.lock().unwrap().pending.remove(&id);
        let message = match &result {
            Ok(()) => match operation {
                Operation::Start => "进程已启动".to_owned(),
                Operation::Stop => "已停止，受管进程全部退出".to_owned(),
                Operation::Restart => "已重新启动".to_owned(),
            },
            Err(error) => format!("{error:#}"),
        };
        match &result {
            Ok(()) => context.toast(
                "success",
                format!("{}完成 · {name}", operation.label()),
                message.clone(),
                "",
                "",
            ),
            Err(_) => {
                context.set_error(
                    format!("{}失败 · {name}", operation.label()),
                    "daemon 拒绝了这次操作，或操作过程中出错。",
                    message.clone(),
                    tip_for(&message),
                );
                context.toast(
                    "error",
                    format!("{}失败 · {name}", operation.label()),
                    first_line(&message),
                    "查看详情",
                    "error",
                );
            }
        }
        if let Some(collector) = batch {
            let done = {
                let mut collector = collector.lock().unwrap();
                collector.results.push(BatchResultItem {
                    name: name.clone().into(),
                    ok: result.is_ok(),
                    message: first_line(&message).into(),
                });
                collector.pending -= 1;
                collector.pending == 0
            };
            if done {
                let (title, mut results) = {
                    let collector = collector.lock().unwrap();
                    (collector.title.clone(), collector.results.clone())
                };
                results.sort_by(|left, right| left.name.cmp(&right.name));
                {
                    let mut shared = context.shared.lock().unwrap();
                    shared.checked.clear();
                    shared.batch_mode = false;
                }
                context.set_flag(|window| window.set_batch_mode(false));
                context.set_batch_results(title, results);
            }
        }
        context.render_shared_async();
        if let Err(error) = load_selected_logs(context.clone()).await {
            context.set_status(format!("读取日志失败：{error:#}"));
        }
    });
}

fn spawn_batch(context: AppContext, operation: Operation) {
    let ids: Vec<ServiceId> = {
        let shared = context.shared.lock().unwrap();
        shared
            .checked
            .iter()
            .filter(|id| !shared.pending.contains_key(id.as_str()))
            .map(|id| ServiceId::from_string(id.clone()))
            .collect()
    };
    if ids.is_empty() {
        return;
    }
    let collector = Arc::new(Mutex::new(BatchCollector {
        title: format!("批量{}结果", operation.label()),
        pending: ids.len(),
        results: Vec::new(),
    }));
    for id in ids {
        spawn_operation(context.clone(), id, operation, Some(collector.clone()));
    }
}

fn remove_service(context: AppContext, id: String) {
    let service_id = ServiceId::from_string(id.clone());
    let name = context
        .shared
        .lock()
        .unwrap()
        .snapshot
        .services
        .iter()
        .find(|service| service.definition.id.as_str() == id)
        .map(|service| service.definition.name.clone())
        .unwrap_or_else(|| id.clone());
    context.clone().spawn(async move {
        let result = async {
            let client = context.client()?;
            client
                .request(Command::RemoveService {
                    service_id: service_id.clone(),
                })
                .await?;
            refresh_snapshot(context.clone()).await
        }
        .await;
        match result {
            Ok(()) => {
                {
                    let mut shared = context.shared.lock().unwrap();
                    shared.checked.remove(&id);
                    shared.pending.remove(&id);
                    shared.history.remove(&id);
                }
                context.toast("info", format!("已删除 · {name}"), "", "", "");
            }
            Err(error) => {
                let message = format!("{error:#}");
                context.set_error(
                    format!("删除失败 · {name}"),
                    "daemon 拒绝了这次删除。",
                    message.clone(),
                    tip_for(&message),
                );
                context.toast(
                    "error",
                    format!("删除失败 · {name}"),
                    first_line(&message),
                    "查看详情",
                    "error",
                );
            }
        }
        context.render_shared_async();
    });
}

async fn maintain_connection(context: AppContext) {
    let mut backoff = Duration::from_millis(250);
    let mut attempt: i32 = 0;
    loop {
        context.set_connection(false, "正在连接守护进程…".into());
        context.set_flag(move |window| window.set_reconnect_attempt(attempt));
        let connected = async {
            let client = DaemonClient::connect_or_start().await?;
            *context.client.lock().unwrap() = Some(client.clone());
            // The receiver is installed before this snapshot. Events arriving
            // while it is fetched remain queued for watch_events.
            let events = client.subscribe().await?;
            if let Err(error) = load_preferences(context.clone()).await {
                context.set_status(format!("读取界面设置失败：{error:#}"));
            }
            refresh_snapshot(context.clone()).await?;
            context.clear_logs();
            if let Err(error) = load_selected_logs(context.clone()).await {
                context.set_status(format!("读取日志失败：{error:#}"));
            }
            Ok::<_, anyhow::Error>((client, events))
        }
        .await;

        match connected {
            Ok((client, events)) => {
                backoff = Duration::from_millis(250);
                attempt = 0;
                context.set_flag(|window| {
                    window.set_reconnect_attempt(0);
                    window.set_initial_loading(false);
                });
                context.set_connection(true, "守护进程已连接".into());
                watch_events(context.clone(), client, events).await;
            }
            Err(error) => {
                attempt += 1;
                context.set_connection(false, format!("守护进程连接失败：{error:#}"));
            }
        }

        *context.client.lock().unwrap() = None;
        context.set_connection(
            false,
            format!(
                "守护进程连接已断开，将在 {} 秒后重试",
                backoff.as_secs_f32()
            ),
        );
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            _ = context.retry.notified() => {
                backoff = Duration::from_millis(250);
                attempt += 1;
            }
        }
        backoff = (backoff * 2).min(Duration::from_secs(5));
    }
}

async fn resync(context: AppContext) -> Result<()> {
    refresh_snapshot(context.clone()).await?;
    if let Err(error) = load_selected_logs(context.clone()).await {
        context.set_status(format!("读取日志失败：{error:#}"));
    }
    Ok(())
}

async fn refresh_snapshot(context: AppContext) -> Result<()> {
    let client = context.client()?;
    let response = client.request(Command::GetSnapshot).await?;
    let ResponseData::Snapshot(snapshot) = response else {
        bail!("守护进程返回了无效快照");
    };
    context.shared.lock().unwrap().snapshot = snapshot.clone();
    context.render_async(snapshot);
    Ok(())
}

async fn load_preferences(context: AppContext) -> Result<()> {
    let client = context.client()?;
    let response = client.request(Command::GetSettings).await?;
    let ResponseData::Settings(settings) = response else {
        bail!("守护进程返回了无效设置");
    };
    let window = context.window.clone();
    let dark = settings.theme == ThemePreference::Dark;
    let close_to_tray = settings.close_to_tray;
    let _ = invoke_from_event_loop(move || {
        if let Some(window) = window.upgrade() {
            window.set_dark_theme(dark);
            window.set_close_to_tray(close_to_tray);
        }
    });
    Ok(())
}

async fn load_selected_logs(context: AppContext) -> Result<()> {
    let (service_id, load_seq) = {
        let mut shared = context.shared.lock().unwrap();
        (shared.selected_id.clone(), shared.logs.begin_load())
    };
    if service_id.is_empty() {
        context.clear_logs();
        return Ok(());
    }
    let service_id = ServiceId::from_string(service_id);
    let result = async {
        let client = context.client()?;
        let response = client
            .request(Command::GetLogs {
                service_id: service_id.clone(),
                limit: 500,
            })
            .await?;
        let ResponseData::Logs(logs) = response else {
            bail!("守护进程返回了无效日志");
        };
        Ok::<_, anyhow::Error>(logs)
    }
    .await;
    let logs = match result {
        Ok(logs) => logs,
        Err(error) => {
            context.shared.lock().unwrap().logs.cancel_load(load_seq);
            return Err(error);
        }
    };
    let loaded = {
        let mut shared = context.shared.lock().unwrap();
        if shared.selected_id == service_id.as_str() && shared.logs.load_should_apply(load_seq) {
            shared.logs.replace(logs);
            shared.logs.complete_load(load_seq);
            true
        } else {
            false
        }
    };
    if loaded {
        context.render_logs_replace_async();
    }
    Ok(())
}

async fn watch_events(
    context: AppContext,
    client: DaemonClient,
    mut events: tokio::sync::broadcast::Receiver<DaemonEvent>,
) {
    let mut disconnected = client.disconnected();
    if *disconnected.borrow() {
        return;
    }
    // Batch log deltas and service changes independently so neither event
    // stream can rebuild the UI once per daemon event.
    let mut log_flush = tokio::time::interval(Duration::from_millis(200));
    log_flush.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut service_flush = tokio::time::interval(Duration::from_millis(150));
    service_flush.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut logs_dirty = false;
    let mut services_dirty = false;
    loop {
        tokio::select! {
            event = events.recv() => {
                match event {
                    Ok(DaemonEvent::Log(log)) => {
                        let mut shared = context.shared.lock().unwrap();
                        if shared.selected_id == log.service_id.as_str() {
                            shared.logs.push(log);
                            drop(shared);
                            logs_dirty = true;
                        }
                    }
                    Ok(DaemonEvent::ServiceUpdated(view)) => {
                        let mut shared = context.shared.lock().unwrap();
                        if let Some(existing) = shared
                            .snapshot
                            .services
                            .iter_mut()
                            .find(|service| service.definition.id == view.definition.id)
                        {
                            *existing = *view;
                        } else {
                            shared.snapshot.services.push(*view);
                        }
                        drop(shared);
                        services_dirty = true;
                    }
                    Ok(DaemonEvent::ServiceRemoved(service_id)) => {
                        context
                            .shared
                            .lock()
                            .unwrap()
                            .snapshot
                            .services
                            .retain(|service| service.definition.id != service_id);
                        services_dirty = true;
                    }
                    Ok(DaemonEvent::OperationCompleted { service_id, operation, success, message }) => {
                        let item = HistoryItem {
                            time: Local::now().format("%H:%M:%S").to_string().into(),
                            operation: operation_label(operation).into(),
                            ok: success,
                            message: message
                                .unwrap_or_else(|| if success { "完成".into() } else { "失败".into() })
                                .into(),
                        };
                        let selected = {
                            let mut shared = context.shared.lock().unwrap();
                            shared.pending.remove(service_id.as_str());
                            shared.push_history(service_id.as_str(), item);
                            shared.selected_id.clone()
                        };
                        if selected == service_id.as_str() {
                            context.render_history_async();
                        }
                        if refresh_snapshot(context.clone()).await.is_ok() {
                            services_dirty = false;
                        }
                    }
                    Ok(DaemonEvent::DiscoveryCompleted { .. }) => {
                        if refresh_snapshot(context.clone()).await.is_ok() {
                            services_dirty = false;
                        }
                    }
                    Ok(DaemonEvent::ResyncRequired)
                    | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        if resync(context.clone()).await.is_ok() {
                            services_dirty = false;
                            logs_dirty = false;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        context.set_connection(false, "守护进程事件连接已断开".into());
                        break;
                    }
                }
            }
            changed = disconnected.changed() => {
                if changed.is_err() || *disconnected.borrow() {
                    context.set_connection(false, "守护进程连接已断开".into());
                    break;
                }
            }
            _ = log_flush.tick() => {
                if logs_dirty {
                    logs_dirty = false;
                    context.flush_logs_async();
                }
            }
            _ = service_flush.tick() => {
                if services_dirty {
                    services_dirty = false;
                    context.render_shared_async();
                }
            }
        }
    }
}

async fn save_service(
    context: AppContext,
    config: ServiceConfig,
    environment: Vec<EnvRow>,
    dependencies: Vec<DepRow>,
) -> Result<String> {
    if config.runtime_kind == "container" {
        bail!("容器由 Docker Engine 管理，不能通过脚本编辑器修改");
    }
    let snapshot = context.shared.lock().unwrap().snapshot.clone();
    let existing = snapshot
        .services
        .iter()
        .find(|service| service.definition.id.as_str() == config.id.as_str())
        .map(|service| service.definition.clone());
    let mut definition = match (&existing, config.runtime_kind.as_str()) {
        (Some(definition), _) => definition.clone(),
        (None, "wsl") => ServiceDefinition::wsl_script(
            config.name.to_string(),
            config.distribution.to_string(),
            config.working_directory.to_string(),
            config.script.to_string(),
        ),
        _ => ServiceDefinition::windows_script(
            config.name.to_string(),
            config.working_directory.to_string(),
            config.script.to_string(),
        ),
    };
    definition.name = config.name.trim().to_owned();
    definition.stop_timeout_seconds = parse_positive(&config.stop_timeout, "停止超时")?;
    definition.auto_start = config.auto_start;
    definition.enabled = config.enabled;
    definition.group = Some(config.group.trim().to_owned()).filter(|group| !group.is_empty());
    definition.restart_policy = parse_restart_policy(&config)?;
    definition.depends_on = parse_dependencies(&snapshot, &dependencies, &definition.id)?;
    let environment = parse_env_rows(environment)?;
    definition.runtime = match config.runtime_kind.as_str() {
        "wsl" => RuntimeConfig::WslScript {
            distribution: config.distribution.trim().to_owned(),
            working_directory: config.working_directory.to_string(),
            script: config.script.to_string(),
            environment,
        },
        "windows" => RuntimeConfig::WindowsScript {
            working_directory: config.working_directory.to_string(),
            shell: parse_windows_shell(&config.shell)?,
            script: config.script.to_string(),
            environment,
        },
        kind => bail!("不支持的服务类型：{kind}"),
    };
    definition.health_check = parse_health_check(&config)?;
    definition.origin = ServiceOrigin::User;
    let service_id = definition.id.clone();
    context
        .client()?
        .request(Command::UpsertService(Box::new(definition)))
        .await?;
    refresh_snapshot(context).await?;
    Ok(service_id.as_str().to_owned())
}

fn parse_windows_shell(value: &str) -> Result<WindowsShell> {
    match value {
        "PowerShell" => Ok(WindowsShell::PowerShell),
        "CMD" => Ok(WindowsShell::Cmd),
        _ => bail!("Windows Shell 必须是 PowerShell 或 CMD"),
    }
}

fn parse_positive(value: &str, label: &str) -> Result<u64> {
    let parsed: u64 = value
        .trim()
        .parse()
        .map_err(|_| anyhow!("{label}必须是正整数"))?;
    if parsed == 0 {
        bail!("{label}必须大于零");
    }
    Ok(parsed)
}

fn parse_env_rows(rows: Vec<EnvRow>) -> Result<BTreeMap<String, String>> {
    let mut environment = BTreeMap::new();
    for row in rows {
        let key = row.key.trim().to_owned();
        if key.is_empty() {
            continue;
        }
        if key.contains('=') {
            bail!("环境变量名不能包含 =：{key}");
        }
        environment.insert(key, row.value.to_string());
    }
    Ok(environment)
}

fn parse_dependencies(
    snapshot: &DaemonSnapshot,
    rows: &[DepRow],
    self_id: &ServiceId,
) -> Result<Vec<ServiceDependency>> {
    let mut dependencies = Vec::new();
    for row in rows {
        let id = row.id.to_string();
        if id == self_id.as_str() {
            continue;
        }
        if !snapshot
            .services
            .iter()
            .any(|service| service.definition.id.as_str() == id)
        {
            bail!("依赖的服务不存在：{id}");
        }
        let service_id = ServiceId::from_string(id);
        dependencies.push(if row.condition == "running" {
            ServiceDependency::Running { service_id }
        } else {
            ServiceDependency::Healthy { service_id }
        });
    }
    Ok(dependencies)
}

fn parse_restart_policy(config: &ServiceConfig) -> Result<RestartPolicy> {
    match config.restart_kind.as_str() {
        "on-failure" => Ok(RestartPolicy::OnFailure {
            max_attempts: parse_positive(&config.restart_attempts, "重启次数")? as u32,
            delay_seconds: parse_positive(&config.restart_delay, "重启延迟")?,
        }),
        _ => Ok(RestartPolicy::Never),
    }
}

fn parse_health_check(config: &ServiceConfig) -> Result<Option<HealthCheckConfig>> {
    let target = config.health_target.trim();
    match config.health_check_kind.as_str() {
        "none" | "" => Ok(None),
        "http" => {
            if !(target.starts_with("http://") || target.starts_with("https://")) {
                bail!("HTTP 健康检查目标需要以 http:// 或 https:// 开头");
            }
            Ok(Some(HealthCheckConfig::Http {
                url: target.to_owned(),
                expected_status: None,
                interval_seconds: parse_positive(&config.health_interval, "健康检查间隔")?,
                timeout_ms: parse_positive(&config.health_timeout, "健康检查超时")?,
            }))
        }
        "tcp" => {
            let (host, port) = target
                .rsplit_once(':')
                .ok_or_else(|| anyhow!("TCP 健康检查目标必须是 host:port"))?;
            Ok(Some(HealthCheckConfig::Tcp {
                host: host.trim_matches(['[', ']']).to_owned(),
                port: port.parse()?,
                interval_seconds: parse_positive(&config.health_interval, "健康检查间隔")?,
                timeout_ms: parse_positive(&config.health_timeout, "健康检查超时")?,
            }))
        }
        kind => bail!("不支持的健康检查类型：{kind}"),
    }
}

fn collect_env_rows(window: &AppWindow) -> Vec<EnvRow> {
    let rows = window.get_env_rows();
    let Some(rows) = rows.as_any().downcast_ref::<VecModel<EnvRow>>() else {
        return Vec::new();
    };
    (0..rows.row_count())
        .filter_map(|index| rows.row_data(index))
        .collect()
}

fn collect_dep_rows(window: &AppWindow) -> Vec<DepRow> {
    let rows = window.get_dep_rows();
    let Some(rows) = rows.as_any().downcast_ref::<VecModel<DepRow>>() else {
        return Vec::new();
    };
    (0..rows.row_count())
        .filter_map(|index| rows.row_data(index))
        .collect()
}

fn draft_config(
    is_wsl: bool,
    distribution: &str,
    source: Option<&ServiceDefinition>,
) -> ServiceConfig {
    let mut config = ServiceConfig {
        name: (if is_wsl {
            "new-wsl-service"
        } else {
            "new-windows-service"
        })
        .into(),
        runtime_kind: (if is_wsl { "wsl" } else { "windows" }).into(),
        type_label: (if is_wsl {
            "WSL 脚本服务"
        } else {
            "Windows 脚本服务"
        })
        .into(),
        origin_label: "草稿".into(),
        state: "stopped".into(),
        health: "not-configured".into(),
        status_message: "尚未保存".into(),
        distribution: (if is_wsl { distribution } else { "" }).into(),
        working_directory: (if is_wsl { "/home" } else { "D:\\" }).into(),
        shell: (if is_wsl { "Bash" } else { "PowerShell" }).into(),
        script: "npm run dev".into(),
        health_check_kind: "none".into(),
        stop_timeout: "10".into(),
        restart_policy: "不自动重启".into(),
        restart_kind: "never".into(),
        restart_attempts: "3".into(),
        restart_delay: "5".into(),
        health_interval: "10".into(),
        health_timeout: "3000".into(),
        enabled: true,
        editable: true,
        draft: true,
        pid: "—".into(),
        uptime: "—".into(),
        cpu: "—".into(),
        memory: "—".into(),
        health_check_label: "未配置".into(),
        depends_label: "无".into(),
        ..Default::default()
    };
    let Some(definition) = source else {
        return config;
    };
    config.name = format!("{} 副本", definition.name).into();
    config.group = definition.group.clone().unwrap_or_default().into();
    config.stop_timeout = definition.stop_timeout_seconds.to_string().into();
    match &definition.runtime {
        RuntimeConfig::WindowsScript {
            working_directory,
            shell,
            script,
            ..
        } if !is_wsl => {
            config.working_directory = working_directory.clone().into();
            config.shell = (if *shell == WindowsShell::Cmd {
                "CMD"
            } else {
                "PowerShell"
            })
            .into();
            config.script = script.clone().into();
        }
        RuntimeConfig::WslScript {
            distribution,
            working_directory,
            script,
            ..
        } if is_wsl => {
            config.distribution = distribution.clone().into();
            config.working_directory = working_directory.clone().into();
            config.script = script.clone().into();
        }
        _ => {}
    }
    match &definition.health_check {
        Some(HealthCheckConfig::Http {
            url,
            interval_seconds,
            timeout_ms,
            ..
        }) => {
            config.health_check_kind = "http".into();
            config.health_target = url.clone().into();
            config.health_interval = interval_seconds.to_string().into();
            config.health_timeout = timeout_ms.to_string().into();
            config.health_check_label = format!("HTTP · {url}").into();
        }
        Some(HealthCheckConfig::Tcp {
            host,
            port,
            interval_seconds,
            timeout_ms,
        }) => {
            config.health_check_kind = "tcp".into();
            config.health_target = format!("{host}:{port}").into();
            config.health_interval = interval_seconds.to_string().into();
            config.health_timeout = timeout_ms.to_string().into();
            config.health_check_label = format!("TCP · {host}:{port}").into();
        }
        None => {}
    }
    if let RestartPolicy::OnFailure {
        max_attempts,
        delay_seconds,
    } = definition.restart_policy
    {
        config.restart_kind = "on-failure".into();
        config.restart_attempts = max_attempts.to_string().into();
        config.restart_delay = delay_seconds.to_string().into();
        config.restart_policy = format!("失败时重启 · 最多 {max_attempts} 次").into();
    }
    config
}

fn set_draft(
    window: &AppWindow,
    context: &AppContext,
    config: ServiceConfig,
    environment: Vec<EnvRow>,
    dependencies: Vec<DepRow>,
) {
    {
        let mut shared = context.shared.lock().unwrap();
        shared.selected_id.clear();
        shared.draft = true;
        shared.edit_config();
    }
    context.clear_logs();
    crate::metrics::reset(context.clone());
    window.set_selected_service_id("".into());
    window.set_selected_service(config);
    window.set_env_rows(ModelRc::new(VecModel::from(environment)));
    window.set_dep_rows(ModelRc::new(VecModel::from(dependencies)));
    window.set_config_dirty(true);
    window.set_config_saving(false);
    context.render_now();
}

fn render_services(window: &AppWindow, view: &ViewData) -> RenderResult {
    let snapshot = &view.snapshot;
    let query = window.get_search_text().to_string().to_lowercase();
    let active_filter = window.get_active_filter().to_string();
    let active_env = window.get_active_env().to_string();
    let sort = window.get_sort().to_string();

    let mut items: Vec<ServiceItem> = snapshot
        .services
        .iter()
        .map(|service| {
            service_item(
                snapshot,
                service,
                view.pending.get(service.definition.id.as_str()).copied(),
                view.checked.contains(service.definition.id.as_str()),
                &query,
            )
        })
        .filter(|item| {
            item.matches_search
                && filter_matches(&item.state, &active_filter)
                && (active_env.is_empty() || item.group == active_env)
        })
        .collect();
    sort_items(&mut items, &sort);

    let mut rows: Vec<ListRow> = Vec::new();
    let mut refs: Vec<RowRef> = Vec::new();
    for (title, services) in group_items(items) {
        rows.push(ListRow {
            kind: "header".into(),
            title: title.into(),
            count: services.len() as i32,
            service: ServiceItem::default(),
        });
        refs.push(RowRef {
            header: true,
            id: String::new(),
        });
        for service in services {
            refs.push(RowRef {
                header: false,
                id: service.id.to_string(),
            });
            rows.push(ListRow {
                kind: "service".into(),
                title: SharedString::new(),
                count: 0,
                service,
            });
        }
    }
    let visible_count = refs.iter().filter(|row| !row.header).count() as i32;

    let running_count = snapshot
        .services
        .iter()
        .filter(|service| {
            matches!(
                service.status.state,
                ServiceState::Running | ServiceState::Degraded
            )
        })
        .count() as i32;
    let issue_count = snapshot
        .services
        .iter()
        .filter(|service| {
            matches!(
                service.status.state,
                ServiceState::Failed
                    | ServiceState::Degraded
                    | ServiceState::Unknown
                    | ServiceState::Missing
            )
        })
        .count() as i32;
    let stopped_count = snapshot
        .services
        .iter()
        .filter(|service| service.status.state == ServiceState::Stopped)
        .count() as i32;
    let container_count: usize = snapshot
        .discovery
        .distributions
        .iter()
        .map(|distribution| distribution.containers.len())
        .sum();

    window.set_rows(ModelRc::new(VecModel::from(rows)));
    window.set_environments(ModelRc::new(VecModel::from(environment_items(snapshot))));
    window.set_distro_options(ModelRc::new(VecModel::from(distro_options(snapshot))));
    window.set_service_count(snapshot.services.len() as i32);
    window.set_running_count(running_count);
    window.set_issue_count(issue_count);
    window.set_stopped_count(stopped_count);
    window.set_visible_count(visible_count);
    window.set_checked_count(view.checked.len() as i32);
    window.set_batch_mode(view.batch_mode);
    window.set_discovery_summary(
        format!(
            "{} 个发行版 · {container_count} 个容器",
            snapshot.discovery.distributions.len()
        )
        .into(),
    );
    window.set_last_discovery(
        snapshot
            .discovered_at
            .map(|time| time.with_timezone(&Local).format("%H:%M:%S").to_string())
            .unwrap_or_else(|| "尚未扫描".into())
            .into(),
    );

    let selected = if view.draft {
        String::new()
    } else if snapshot
        .services
        .iter()
        .any(|service| service.definition.id.as_str() == view.selected_id)
    {
        view.selected_id.clone()
    } else {
        snapshot
            .services
            .iter()
            .find(|service| {
                matches!(
                    service.status.state,
                    ServiceState::Running | ServiceState::Degraded
                )
            })
            .or_else(|| snapshot.services.first())
            .map(|service| service.definition.id.as_str().to_owned())
            .unwrap_or_default()
    };
    let selected_view = snapshot
        .services
        .iter()
        .find(|service| service.definition.id.as_str() == selected);
    let pending = view.pending.get(selected.as_str()).copied();

    window.set_selected_service_id(selected.clone().into());
    window.set_history(ModelRc::new(VecModel::from(view.history.clone())));
    window.set_dependency_options(ModelRc::new(VecModel::from(dependency_options(
        snapshot, &selected,
    ))));

    // The header badges and the read-only state must stay current even while
    // the form holds unsaved edits, so only those fields are refreshed here.
    if let Some(service) = selected_view {
        let state = effective_state(service, pending);
        let health = health_name(service.status.health);
        let editable = is_editable(service, pending);
        let mut config = window.get_selected_service();
        if config.id == selected.as_str() {
            let mut changed = false;
            if config.state.as_str() != state {
                config.state = state.into();
                changed = true;
            }
            if config.health.as_str() != health {
                config.health = health.into();
                changed = true;
            }
            if config.editable != editable {
                config.editable = editable;
                changed = true;
            }
            if changed {
                window.set_selected_service(config);
            }
        }
    }

    let editing = view.draft || window.get_config_dirty();
    if !editing {
        match selected_view {
            Some(service) => {
                window.set_selected_service(service_config(snapshot, service, pending));
                window.set_env_rows(ModelRc::new(VecModel::from(environment_rows(
                    &service.definition,
                ))));
                window.set_dep_rows(ModelRc::new(VecModel::from(dep_rows(snapshot, service))));
            }
            None => {
                window.set_selected_service(ServiceConfig::default());
                window.set_env_rows(ModelRc::new(VecModel::from(Vec::<EnvRow>::new())));
                window.set_dep_rows(ModelRc::new(VecModel::from(Vec::<DepRow>::new())));
            }
        }
    }

    RenderResult {
        selected,
        rows: refs,
    }
}

fn busy_state(operation: OperationKind) -> Option<&'static str> {
    match operation {
        OperationKind::Start => Some("starting"),
        OperationKind::Stop => Some("stopping"),
        OperationKind::Restart => Some("restarting"),
        OperationKind::RefreshDiscovery => None,
    }
}

fn effective_state(view: &ServiceView, pending: Option<OperationKind>) -> &'static str {
    pending
        .and_then(busy_state)
        .or_else(|| view.status.active_operation.and_then(busy_state))
        .unwrap_or_else(|| state_name(view.status.state))
}

fn is_editable(view: &ServiceView, pending: Option<OperationKind>) -> bool {
    pending.is_none()
        && view.status.active_operation.is_none()
        && matches!(
            view.status.state,
            ServiceState::Stopped
                | ServiceState::Failed
                | ServiceState::Unknown
                | ServiceState::Missing
        )
}

fn sort_items(items: &mut [ServiceItem], sort: &str) {
    let by_name = |left: &ServiceItem, right: &ServiceItem| {
        left.name.to_lowercase().cmp(&right.name.to_lowercase())
    };
    match sort {
        "state" => items.sort_by(|left, right| {
            state_order(&left.state)
                .cmp(&state_order(&right.state))
                .then_with(|| by_name(left, right))
        }),
        "running" => items.sort_by(|left, right| {
            running_rank(&left.state)
                .cmp(&running_rank(&right.state))
                .then_with(|| by_name(left, right))
        }),
        _ => items.sort_by(by_name),
    }
}

fn state_order(state: &str) -> u8 {
    match state {
        "failed" => 0,
        "degraded" => 1,
        "unknown" => 2,
        "missing" => 3,
        "starting" | "stopping" | "restarting" => 4,
        "running" => 5,
        "stopped" => 6,
        _ => 7,
    }
}

fn running_rank(state: &str) -> u8 {
    match state {
        "running" | "degraded" => 0,
        "starting" | "stopping" | "restarting" => 1,
        _ => 2,
    }
}

fn group_order(group: &str) -> u8 {
    match group {
        "Windows 服务" => 0,
        "WSL 脚本服务" => 1,
        _ => 2,
    }
}

fn group_items(items: Vec<ServiceItem>) -> Vec<(String, Vec<ServiceItem>)> {
    let mut groups: Vec<(String, Vec<ServiceItem>)> = Vec::new();
    for item in items {
        match groups
            .iter_mut()
            .find(|group| group.0.as_str() == item.group.as_str())
        {
            Some(group) => group.1.push(item),
            None => groups.push((item.group.to_string(), vec![item])),
        }
    }
    groups.sort_by(|left, right| {
        group_order(&left.0)
            .cmp(&group_order(&right.0))
            .then_with(|| left.0.cmp(&right.0))
    });
    groups
}

fn service_item(
    snapshot: &DaemonSnapshot,
    view: &ServiceView,
    pending: Option<OperationKind>,
    checked: bool,
    query: &str,
) -> ServiceItem {
    let (kind, distribution, subtitle, group) = service_item_metadata(snapshot, view);
    let state = effective_state(view, pending);
    let busy = matches!(state, "starting" | "stopping" | "restarting");
    let matches_search = query.is_empty()
        || view.definition.name.to_lowercase().contains(query)
        || distribution.to_lowercase().contains(query)
        || subtitle.to_lowercase().contains(query);
    let (can_start, can_stop, can_restart) = if busy {
        (false, false, false)
    } else {
        match state {
            "stopped" | "failed" => (true, false, true),
            "running" | "degraded" => (false, true, true),
            _ => (false, false, false),
        }
    };
    ServiceItem {
        id: view.definition.id.as_str().into(),
        name: view.definition.name.clone().into(),
        kind: kind.into(),
        distribution: distribution.into(),
        subtitle: subtitle.into(),
        state: state.into(),
        health: health_name(view.status.health).into(),
        matches_search,
        group: group.into(),
        resource: resource_label(snapshot, view, state).into(),
        show_health: view.status.health != HealthState::NotConfigured,
        checked,
        draft: false,
        can_start,
        can_stop,
        can_restart,
    }
}

fn service_item_metadata(
    snapshot: &DaemonSnapshot,
    view: &ServiceView,
) -> (&'static str, String, String, String) {
    match &view.definition.runtime {
        RuntimeConfig::WindowsScript {
            working_directory, ..
        } => (
            "windows",
            String::new(),
            working_directory.clone(),
            "Windows 服务".into(),
        ),
        RuntimeConfig::WslScript {
            distribution,
            working_directory,
            ..
        } => (
            "wsl",
            distribution.clone(),
            format!("{distribution} · {working_directory}"),
            "WSL 脚本服务".into(),
        ),
        RuntimeConfig::DockerContainer {
            distribution,
            container_id,
            ..
        } => {
            let image = find_container(snapshot, distribution, container_id)
                .map(|container| container.image.clone())
                .unwrap_or_else(|| "Docker 容器".into());
            (
                "container",
                distribution.clone(),
                image,
                format!("Docker · {distribution}"),
            )
        }
    }
}

fn resource_label(snapshot: &DaemonSnapshot, view: &ServiceView, state: &str) -> String {
    match state {
        "failed" => view
            .status
            .last_exit_code
            .map(|code| format!("退出码 {code}"))
            .unwrap_or_else(|| "启动失败".into()),
        "unknown" | "missing" => "—".into(),
        _ => port_label(snapshot, view).unwrap_or_else(|| "—".into()),
    }
}

fn container_port(container: &ContainerInfo) -> Option<String> {
    let entry = container.ports.first()?;
    let host = entry.split("->").next().unwrap_or(entry);
    let host = host.split('/').next().unwrap_or(host);
    let port = host.rsplit(':').next().unwrap_or(host);
    if !port.is_empty() && port.chars().all(|digit| digit.is_ascii_digit()) {
        Some(port.to_owned())
    } else {
        None
    }
}

fn health_port(definition: &ServiceDefinition) -> Option<String> {
    match &definition.health_check {
        Some(HealthCheckConfig::Tcp { port, .. }) => Some(port.to_string()),
        Some(HealthCheckConfig::Http { url, .. }) => {
            let authority = url.split_once("://")?.1;
            let authority = authority.split(['/', '?', '#']).next().unwrap_or(authority);
            match authority.rsplit_once(':') {
                Some((_, port)) if port.chars().all(|digit| digit.is_ascii_digit()) => {
                    Some(port.to_owned())
                }
                _ => Some(
                    if url.starts_with("https://") {
                        "443"
                    } else {
                        "80"
                    }
                    .to_owned(),
                ),
            }
        }
        None => None,
    }
}

fn port_label(snapshot: &DaemonSnapshot, view: &ServiceView) -> Option<String> {
    let port = match &view.definition.runtime {
        RuntimeConfig::DockerContainer {
            distribution,
            container_id,
            ..
        } => find_container(snapshot, distribution, container_id).and_then(container_port),
        _ => health_port(&view.definition),
    };
    port.map(|port| format!(":{port}"))
}

fn open_url(snapshot: &DaemonSnapshot, view: &ServiceView) -> String {
    match &view.definition.runtime {
        RuntimeConfig::DockerContainer {
            distribution,
            container_id,
            ..
        } => find_container(snapshot, distribution, container_id)
            .and_then(container_port)
            .map(|port| format!("http://127.0.0.1:{port}"))
            .unwrap_or_default(),
        _ => match &view.definition.health_check {
            Some(HealthCheckConfig::Http { url, .. }) => url.clone(),
            Some(HealthCheckConfig::Tcp { host, port, .. }) => {
                let host = if host.is_empty() || host == "0.0.0.0" {
                    "127.0.0.1"
                } else {
                    host.as_str()
                };
                format!("http://{host}:{port}")
            }
            None => String::new(),
        },
    }
}

fn environment_items(snapshot: &DaemonSnapshot) -> Vec<EnvItem> {
    let windows = snapshot
        .services
        .iter()
        .filter(|service| {
            matches!(
                service.definition.runtime,
                RuntimeConfig::WindowsScript { .. }
            )
        })
        .count();
    let wsl = snapshot
        .services
        .iter()
        .filter(|service| matches!(service.definition.runtime, RuntimeConfig::WslScript { .. }))
        .count();
    let mut items = vec![
        EnvItem {
            key: "Windows 服务".into(),
            name: "Windows 服务".into(),
            meta: format!("{windows} 个脚本服务").into(),
            kind: "windows".into(),
            ok: true,
        },
        EnvItem {
            key: "WSL 脚本服务".into(),
            name: "WSL 脚本服务".into(),
            meta: format!("{wsl} 个服务").into(),
            kind: "wsl".into(),
            ok: true,
        },
    ];
    for distribution in &snapshot.discovery.distributions {
        let label = distribution.docker.message.clone().unwrap_or_else(|| {
            match distribution.docker.state {
                DockerEngineState::Available => "Docker Engine 可用".into(),
                DockerEngineState::NotInstalled => "Docker 未安装".into(),
                DockerEngineState::Stopped => "Docker Engine 未运行".into(),
                DockerEngineState::PermissionDenied => "Docker 权限不足".into(),
                DockerEngineState::NotScanned => "尚未扫描".into(),
                DockerEngineState::Unknown => "Docker 状态未知".into(),
            }
        });
        items.push(EnvItem {
            key: format!("Docker · {}", distribution.name).into(),
            name: format!("Docker · {}", distribution.name).into(),
            meta: format!("{label} · {} 个容器", distribution.containers.len()).into(),
            kind: "container".into(),
            ok: distribution.docker.state == DockerEngineState::Available,
        });
    }
    items
}

fn distro_options(snapshot: &DaemonSnapshot) -> Vec<SegmentOption> {
    snapshot
        .discovery
        .distributions
        .iter()
        .map(|distribution| SegmentOption {
            value: distribution.name.clone().into(),
            label: distribution.name.clone().into(),
        })
        .collect()
}

fn dependency_options(snapshot: &DaemonSnapshot, selected: &str) -> Vec<SegmentOption> {
    snapshot
        .services
        .iter()
        .filter(|service| {
            service.definition.id.as_str() != selected
                && !matches!(
                    service.definition.runtime,
                    RuntimeConfig::DockerContainer { .. }
                )
        })
        .map(|service| SegmentOption {
            value: service.definition.id.as_str().into(),
            label: service.definition.name.clone().into(),
        })
        .collect()
}

fn service_config(
    snapshot: &DaemonSnapshot,
    view: &ServiceView,
    pending: Option<OperationKind>,
) -> ServiceConfig {
    let definition = &view.definition;
    let (
        runtime_kind,
        type_label,
        distribution,
        working_directory,
        shell,
        script,
        detail,
        ports,
        container_id,
        image,
        compose,
    ) = match &definition.runtime {
        RuntimeConfig::WindowsScript {
            working_directory,
            shell,
            script,
            ..
        } => (
            "windows",
            "Windows 脚本服务",
            String::new(),
            working_directory.clone(),
            if *shell == WindowsShell::Cmd {
                "CMD"
            } else {
                "PowerShell"
            }
            .into(),
            script.clone(),
            "Windows Job Object".into(),
            port_label(snapshot, view).unwrap_or_default(),
            String::new(),
            String::new(),
            String::new(),
        ),
        RuntimeConfig::WslScript {
            distribution,
            working_directory,
            script,
            ..
        } => (
            "wsl",
            "WSL 脚本服务",
            distribution.clone(),
            working_directory.clone(),
            "Bash".into(),
            script.clone(),
            format!("{distribution} · Linux 进程组"),
            port_label(snapshot, view).unwrap_or_default(),
            String::new(),
            String::new(),
            String::new(),
        ),
        RuntimeConfig::DockerContainer {
            distribution,
            container_id,
            compose_project,
            ..
        } => {
            let info = find_container(snapshot, distribution, container_id);
            (
                "container",
                "Docker 容器",
                distribution.clone(),
                String::new(),
                String::new(),
                String::new(),
                "Docker stats".into(),
                info.map(|container| container.ports.join(", "))
                    .unwrap_or_default(),
                container_id.clone(),
                info.map(|container| container.image.clone())
                    .unwrap_or_default(),
                compose_project.clone().unwrap_or_default(),
            )
        }
    };
    let (health_check_kind, health_target, health_interval, health_timeout, health_check_label) =
        match &definition.health_check {
            None => (
                "none".to_owned(),
                String::new(),
                10,
                3_000,
                if runtime_kind == "container" {
                    "Docker Healthcheck".to_owned()
                } else {
                    "未配置".to_owned()
                },
            ),
            Some(HealthCheckConfig::Http {
                url,
                interval_seconds,
                timeout_ms,
                ..
            }) => (
                "http".to_owned(),
                url.clone(),
                *interval_seconds,
                *timeout_ms,
                format!("HTTP · {url}"),
            ),
            Some(HealthCheckConfig::Tcp {
                host,
                port,
                interval_seconds,
                timeout_ms,
            }) => (
                "tcp".to_owned(),
                format!("{host}:{port}"),
                *interval_seconds,
                *timeout_ms,
                format!("TCP · {host}:{port}"),
            ),
        };
    let dependencies = dep_rows(snapshot, view);
    let depends_label = if dependencies.is_empty() {
        "无".to_owned()
    } else {
        dependencies
            .iter()
            .map(|row| {
                format!(
                    "{}（{}）",
                    row.name,
                    if row.condition == "healthy" {
                        "健康"
                    } else {
                        "运行"
                    }
                )
            })
            .collect::<Vec<_>>()
            .join("、")
    };
    ServiceConfig {
        id: definition.id.as_str().into(),
        name: definition.name.clone().into(),
        runtime_kind: runtime_kind.into(),
        type_label: type_label.into(),
        origin_label: if definition.origin == ServiceOrigin::Discovered {
            "自动发现"
        } else {
            "手动创建"
        }
        .into(),
        state: effective_state(view, pending).into(),
        health: health_name(view.status.health).into(),
        detail: detail.into(),
        status_message: view
            .status
            .message
            .clone()
            .unwrap_or_else(|| "由守护进程管理".into())
            .into(),
        distribution: distribution.into(),
        working_directory: working_directory.into(),
        shell: shell.into(),
        script: script.into(),
        health_check_kind: health_check_kind.into(),
        health_target: health_target.into(),
        stop_timeout: definition.stop_timeout_seconds.to_string().into(),
        auto_start: definition.auto_start,
        restart_policy: match definition.restart_policy {
            RestartPolicy::Never => "不自动重启".into(),
            RestartPolicy::OnFailure { max_attempts, .. } => {
                format!("失败时重启 · 最多 {max_attempts} 次").into()
            }
        },
        ports: ports.into(),
        pid: view
            .status
            .process_id
            .map(|pid| pid.to_string())
            .or_else(|| view.status.container_id.clone())
            .unwrap_or_else(|| "—".into())
            .into(),
        uptime: "—".into(),
        cpu: "—".into(),
        memory: "—".into(),
        group: definition.group.clone().unwrap_or_default().into(),
        enabled: definition.enabled,
        restart_kind: match definition.restart_policy {
            RestartPolicy::Never => "never".into(),
            RestartPolicy::OnFailure { .. } => "on-failure".into(),
        },
        restart_attempts: match definition.restart_policy {
            RestartPolicy::Never => "3".into(),
            RestartPolicy::OnFailure { max_attempts, .. } => max_attempts.to_string().into(),
        },
        restart_delay: match definition.restart_policy {
            RestartPolicy::Never => "5".into(),
            RestartPolicy::OnFailure { delay_seconds, .. } => delay_seconds.to_string().into(),
        },
        health_interval: health_interval.to_string().into(),
        health_timeout: health_timeout.to_string().into(),
        editable: is_editable(view, pending),
        draft: false,
        container_id: container_id.into(),
        image: image.into(),
        compose: compose.into(),
        exit_code: view
            .status
            .last_exit_code
            .map(|code| code.to_string())
            .unwrap_or_else(|| "—".into())
            .into(),
        started_at: format!(
            "状态更新 {}",
            view.status
                .updated_at
                .with_timezone(&Local)
                .format("%H:%M:%S")
        )
        .into(),
        health_check_label: health_check_label.into(),
        depends_label: depends_label.into(),
        url: open_url(snapshot, view).into(),
    }
}

fn environment_rows(definition: &ServiceDefinition) -> Vec<EnvRow> {
    definition
        .runtime
        .environment()
        .map(|environment| {
            environment
                .iter()
                .map(|(key, value)| EnvRow {
                    key: key.clone().into(),
                    value: value.clone().into(),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn dep_rows(snapshot: &DaemonSnapshot, view: &ServiceView) -> Vec<DepRow> {
    view.definition
        .depends_on
        .iter()
        .map(|dependency| {
            let id = dependency.service_id().as_str();
            let name = snapshot
                .services
                .iter()
                .find(|service| service.definition.id.as_str() == id)
                .map(|service| service.definition.name.clone())
                .unwrap_or_else(|| id.to_owned());
            DepRow {
                id: id.into(),
                name: name.into(),
                condition: match dependency {
                    ServiceDependency::Running { .. } => "running",
                    ServiceDependency::Healthy { .. } => "healthy",
                }
                .into(),
            }
        })
        .collect()
}

fn find_container<'a>(
    snapshot: &'a DaemonSnapshot,
    distribution: &str,
    container_id: &str,
) -> Option<&'a ContainerInfo> {
    snapshot
        .discovery
        .distributions
        .iter()
        .find(|item| item.name == distribution)?
        .containers
        .iter()
        .find(|container| container.id == container_id)
}

fn replace_logs_from_shared(
    window: &AppWindow,
    shared: &Arc<Mutex<SharedState>>,
    selected: &str,
    expected_epoch: i32,
) {
    let (logs, epoch) = {
        let mut shared = shared.lock().unwrap();
        if shared.selected_id != selected || shared.logs.epoch() != expected_epoch {
            return;
        }
        // This snapshot includes pending events. Consume their deltas and
        // invalidate already queued appends so no line is rendered twice.
        let epoch = shared.logs.invalidate();
        (shared.logs.logs().to_vec(), epoch)
    };
    replace_log_models(window, &logs, epoch);
}

fn replace_log_models(window: &AppWindow, logs: &[LogEvent], epoch: i32) {
    let filter = window.get_log_filter().to_string().to_lowercase();
    let stream = window.get_log_stream_filter();
    let lines = logs::filtered_lines(logs, &filter, stream.as_str());
    let recent = logs::recent_tail(&lines);
    set_stream_counts(window, logs::stream_counts(logs));

    let logs_model = window.get_logs();
    let Some(logs_model) = logs_model.as_any().downcast_ref::<VecModel<LogLine>>() else {
        return;
    };
    logs_model.set_vec(lines);
    let recent_model = window.get_recent_logs();
    let Some(recent_model) = recent_model.as_any().downcast_ref::<VecModel<LogLine>>() else {
        return;
    };
    recent_model.set_vec(recent);
    window.set_log_count(logs.len() as i32);
    window.set_log_epoch(epoch);
    window.set_log_new_count(0);
    bump_log_generation(window);
}

fn append_log_delta(window: &AppWindow, delta: &logs::LogDelta) -> bool {
    let filter = window.get_log_filter().to_string().to_lowercase();
    let stream = window.get_log_stream_filter();
    let removed = delta
        .evicted
        .iter()
        .filter(|log| logs::matches(log, &filter, stream.as_str()))
        .count();
    if removed > 64 {
        return false;
    }
    let logs_model = window.get_logs();
    let Some(logs_model) = logs_model.as_any().downcast_ref::<VecModel<LogLine>>() else {
        return false;
    };
    if logs_model.row_count() + delta.pending.len() < removed {
        return false;
    }
    // Continue the last visible row number so appended rows never restart at 1.
    let next = logs_model
        .row_data(logs_model.row_count().saturating_sub(1))
        .map(|line| line.number + 1)
        .unwrap_or(1);
    let appended = logs::filtered_lines_from(&delta.pending, &filter, stream.as_str(), next);
    logs_model.extend(appended);
    for _ in 0..removed {
        logs_model.remove(0);
    }
    update_recent_logs(window)
}

fn update_recent_logs(window: &AppWindow) -> bool {
    let logs_model = window.get_logs();
    let Some(logs_model) = logs_model.as_any().downcast_ref::<VecModel<LogLine>>() else {
        return false;
    };
    let start = logs_model.row_count().saturating_sub(logs::RECENT_CAP);
    let recent = (start..logs_model.row_count())
        .filter_map(|index| logs_model.row_data(index))
        .collect::<Vec<_>>();
    let recent_model = window.get_recent_logs();
    let Some(recent_model) = recent_model.as_any().downcast_ref::<VecModel<LogLine>>() else {
        return false;
    };
    recent_model.set_vec(recent);
    true
}

fn set_stream_counts(window: &AppWindow, counts: (i32, i32, i32)) {
    window.set_log_stdout_count(counts.0);
    window.set_log_stderr_count(counts.1);
    window.set_log_system_count(counts.2);
}

fn bump_log_generation(window: &AppWindow) {
    window.set_log_generation(window.get_log_generation().wrapping_add(1));
}

fn update_tray(tray: &Weak<AppTray>, snapshot: &DaemonSnapshot) {
    if let Some(tray) = tray.upgrade() {
        let running = snapshot
            .services
            .iter()
            .filter(|service| {
                matches!(
                    service.status.state,
                    ServiceState::Running | ServiceState::Degraded
                )
            })
            .count();
        let issues = snapshot
            .services
            .iter()
            .filter(|service| {
                matches!(
                    service.status.state,
                    ServiceState::Failed
                        | ServiceState::Degraded
                        | ServiceState::Unknown
                        | ServiceState::Missing
                )
            })
            .count();
        tray.set_summary(format!("ServerOn · {running} 运行中 · {issues} 需要关注").into());
    }
}

fn selected_log_text(context: &AppContext) -> Option<(String, String, usize)> {
    let window = context.window.upgrade()?;
    let shared = context.shared.lock().unwrap();
    let filter = window.get_log_filter().to_string().to_lowercase();
    let stream = window.get_log_stream_filter().to_string();
    let name = shared
        .snapshot
        .services
        .iter()
        .find(|service| service.definition.id.as_str() == shared.selected_id)
        .map(|service| service.definition.name.clone())
        .unwrap_or_else(|| "logs".into());
    let logs = shared.logs.logs();
    let count = logs
        .iter()
        .filter(|log| logs::matches(log, &filter, &stream))
        .count();
    Some((name, logs::filtered_text(logs, &filter, &stream), count))
}

fn export_logs(context: &AppContext) {
    let Some((name, text, count)) = selected_log_text(context) else {
        return;
    };
    let directory = AppPaths::local().root.join("exports");
    let stamp = Local::now().format("%Y%m%d-%H%M%S");
    let path = directory.join(format!("{}-{stamp}.log", sanitize_file_name(&name)));
    let result = std::fs::create_dir_all(&directory).and_then(|_| std::fs::write(&path, text));
    match result {
        Ok(()) => context.toast(
            "info",
            format!("已导出 {count} 条日志"),
            path.display().to_string(),
            "",
            "",
        ),
        Err(error) => context.toast("error", "导出日志失败", error.to_string(), "", ""),
    }
}

fn sanitize_file_name(name: &str) -> String {
    name.chars()
        .map(|character| {
            if character.is_alphanumeric() || character == '-' || character == '_' {
                character
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg(windows)]
fn set_clipboard_text(text: &str) -> Result<()> {
    use windows::Win32::Foundation::{GlobalFree, HANDLE};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
    use windows::Win32::System::Ole::CF_UNICODETEXT;

    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: the clipboard is opened and closed on this thread, the allocation
    // is large enough for the NUL-terminated UTF-16 buffer, and ownership of
    // the memory moves to the clipboard only when SetClipboardData succeeds.
    unsafe {
        OpenClipboard(None)?;
        let result = (|| -> Result<()> {
            EmptyClipboard()?;
            let handle = GlobalAlloc(GMEM_MOVEABLE, wide.len() * std::mem::size_of::<u16>())?;
            let pointer = GlobalLock(handle) as *mut u16;
            if pointer.is_null() {
                let _ = GlobalFree(Some(handle));
                bail!("无法写入剪贴板");
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr(), pointer, wide.len());
            let _ = GlobalUnlock(handle);
            if let Err(error) = SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(handle.0))) {
                let _ = GlobalFree(Some(handle));
                return Err(error.into());
            }
            Ok(())
        })();
        let _ = CloseClipboard();
        result
    }
}

#[cfg(not(windows))]
fn set_clipboard_text(_text: &str) -> Result<()> {
    bail!("当前平台不支持剪贴板")
}

fn tip_for(message: &str) -> String {
    let lower = message.to_lowercase();
    if lower.contains("正在运行") || lower.contains("已有启动") || lower.contains("running")
    {
        "服务运行中或操作进行中时，daemon 会拒绝修改和删除。请先停止服务并等待操作结束。".into()
    } else if lower.contains("权限") || lower.contains("permission") || lower.contains("denied") {
        "权限不足。请确认当前用户可以执行启动脚本，并且工作目录可访问。".into()
    } else if lower.contains("超时") || lower.contains("timeout") {
        "操作超时。可以调大停止超时，或检查服务是否卡在启动脚本里。".into()
    } else {
        "查看日志了解更多信息；确认启动脚本、工作目录和依赖是否正确。".into()
    }
}

fn first_line(message: &str) -> String {
    message.lines().next().unwrap_or(message).to_owned()
}

fn operation_label(operation: OperationKind) -> &'static str {
    match operation {
        OperationKind::Start => "启动",
        OperationKind::Stop => "停止",
        OperationKind::Restart => "重启",
        OperationKind::RefreshDiscovery => "刷新发现",
    }
}

fn filter_matches(state: &str, filter: &str) -> bool {
    match filter {
        "running" => matches!(state, "running" | "degraded" | "starting" | "stopping"),
        "issues" => matches!(state, "failed" | "degraded" | "unknown" | "missing"),
        "stopped" => state == "stopped",
        _ => true,
    }
}

fn state_name(state: ServiceState) -> &'static str {
    match state {
        ServiceState::Stopped => "stopped",
        ServiceState::Starting => "starting",
        ServiceState::Running => "running",
        ServiceState::Stopping => "stopping",
        ServiceState::Failed => "failed",
        ServiceState::Degraded => "degraded",
        ServiceState::Unknown => "unknown",
        ServiceState::Missing => "missing",
    }
}

fn health_name(health: HealthState) -> &'static str {
    match health {
        HealthState::NotConfigured => "not-configured",
        HealthState::Checking => "checking",
        HealthState::Healthy => "healthy",
        HealthState::Unhealthy => "unhealthy",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(name: &str, group: &str, state: &str) -> ServiceItem {
        ServiceItem {
            name: name.into(),
            group: group.into(),
            state: state.into(),
            matches_search: true,
            ..ServiceItem::default()
        }
    }

    #[test]
    fn filters_match_the_navigation_views() {
        assert!(filter_matches("running", "all"));
        assert!(filter_matches("running", "running"));
        assert!(filter_matches("degraded", "running"));
        assert!(filter_matches("starting", "running"));
        assert!(!filter_matches("stopped", "running"));
        assert!(filter_matches("failed", "issues"));
        assert!(filter_matches("unknown", "issues"));
        assert!(!filter_matches("running", "issues"));
        assert!(filter_matches("stopped", "stopped"));
        assert!(!filter_matches("failed", "stopped"));
    }

    #[test]
    fn groups_are_ordered_by_runtime_then_name() {
        let groups = group_items(vec![
            item("redis", "Docker · Ubuntu", "running"),
            item("worker", "WSL 脚本服务", "running"),
            item("api", "Windows 服务", "running"),
            item("db", "Docker · Debian", "stopped"),
            item("web", "Docker · Ubuntu", "stopped"),
        ]);
        let titles: Vec<&str> = groups.iter().map(|group| group.0.as_str()).collect();
        assert_eq!(
            titles,
            [
                "Windows 服务",
                "WSL 脚本服务",
                "Docker · Debian",
                "Docker · Ubuntu"
            ]
        );
        assert_eq!(groups[3].1.len(), 2);
    }

    #[test]
    fn state_sort_puts_problems_first() {
        let mut items = vec![
            item("a", "Windows 服务", "running"),
            item("b", "Windows 服务", "stopped"),
            item("c", "Windows 服务", "failed"),
            item("d", "Windows 服务", "degraded"),
        ];
        sort_items(&mut items, "state");
        let names: Vec<&str> = items.iter().map(|item| item.name.as_str()).collect();
        assert_eq!(names, ["c", "d", "a", "b"]);
    }

    #[test]
    fn container_ports_are_reduced_to_the_host_port() {
        let container = ContainerInfo {
            id: "id".into(),
            name: "web".into(),
            image: "nginx".into(),
            state: "running".into(),
            health: None,
            started_at: None,
            ports: vec!["0.0.0.0:8080->80/tcp".into()],
            compose_project: None,
            compose_service: None,
        };
        assert_eq!(container_port(&container).as_deref(), Some("8080"));
        assert_eq!(
            container_port(&ContainerInfo {
                ports: Vec::new(),
                ..container
            }),
            None
        );
    }

    #[test]
    fn positive_numbers_are_validated() {
        assert_eq!(parse_positive("10", "停止超时").unwrap(), 10);
        assert!(parse_positive("", "停止超时").is_err());
        assert!(parse_positive("0", "停止超时").is_err());
        assert!(parse_positive("1.5", "停止超时").is_err());
    }

    #[test]
    fn stale_save_completion_does_not_replace_newer_edits_or_selection() {
        let mut shared = SharedState::new();
        shared.selected_id = "service:a".into();
        let (revision, generation) = shared.begin_config_save();
        shared.edit_config();

        assert_eq!(
            shared.complete_config_save(revision, generation, "service:a".into()),
            Some(false)
        );
        assert_eq!(shared.selected_id, "service:a");

        shared.selected_id = "service:b".into();
        shared.edit_config();

        assert_eq!(
            shared.complete_config_save(revision, generation, "service:a".into()),
            Some(false)
        );
        assert_eq!(shared.selected_id, "service:b");
    }

    #[test]
    fn only_latest_save_generation_can_finish() {
        let mut shared = SharedState::new();
        let (_, first_generation) = shared.begin_config_save();
        let (revision, second_generation) = shared.begin_config_save();

        assert_eq!(
            shared.complete_config_save(revision, first_generation, "service:old".into()),
            None
        );
        assert_eq!(
            shared.complete_config_save(revision, second_generation, "service:new".into()),
            Some(true)
        );
        assert_eq!(shared.selected_id, "service:new");
    }

    #[test]
    fn positive_numbers_reject_zero_and_negatives() {
        assert_eq!(parse_positive("10", "停止超时").unwrap(), 10);
        assert!(parse_positive("0", "停止超时").is_err());
        assert!(parse_positive("-1", "停止超时").is_err());
        assert!(parse_positive("", "停止超时").is_err());
        assert!(parse_positive("abc", "停止超时").is_err());
    }

    #[test]
    fn tcp_health_check_rejects_malformed_targets() {
        let config = |target: &str| ServiceConfig {
            health_check_kind: "tcp".into(),
            health_target: target.into(),
            health_interval: "10".into(),
            health_timeout: "3000".into(),
            ..ServiceConfig::default()
        };
        assert!(parse_health_check(&config("127.0.0.1:8080")).is_ok());
        assert!(parse_health_check(&config("127.0.0.1")).is_err());
        assert!(parse_health_check(&config("127.0.0.1:http")).is_err());
        assert!(parse_health_check(&config("127.0.0.1:70000")).is_err());
    }

    #[test]
    fn windows_shell_is_strictly_validated() {
        assert_eq!(
            parse_windows_shell("PowerShell").unwrap(),
            WindowsShell::PowerShell
        );
        assert_eq!(parse_windows_shell("CMD").unwrap(), WindowsShell::Cmd);
        assert!(parse_windows_shell("cmd").is_err());
        assert!(parse_windows_shell("bash").is_err());
    }
}
