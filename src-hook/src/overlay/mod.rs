//! In-game overlay rendered with Dear ImGui through a DX11 `IDXGISwapChain::Present` hook.
//!
//! The game only links `d3d11.dll`, so the DX11 backend of `hudhook` is the only one enabled.
//! The overlay runs entirely on the game's render thread; anything it displays must be read
//! from shared state without blocking.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use hudhook::hooks::dx11::ImguiDx11Hooks;
use hudhook::imgui::{self, Condition, WindowFlags};
use hudhook::mh::{MH_ApplyQueued, MH_Initialize, MH_Uninitialize, MH_STATUS};
use hudhook::{Hooks, ImguiRenderLoop, MessageFilter, RenderContext};
use log::{info, warn};
use protocol::{Message, OverlaySettings, OverlayUiState, OverlayWindow};

mod combat_log;
mod config;
mod cursor;
mod damage_taken;
pub(crate) mod debug_view;
mod dinput;
mod enemy_hp;
mod feed;
mod fps;
mod fonts;
pub(crate) mod gamepad;
mod hotkey;
mod keyboard;
mod message_loop;
mod meter;
mod placement;
mod plugins;
mod settings_menu;

/// Presence of this file in the log directory disables the overlay at startup, so users can
/// recover from a renderer incompatibility without a new build.
const DISABLE_FILE_NAME: &str = "overlay-disabled";

fn is_disabled_by_user() -> bool {
    config::data_dir().is_some_and(|dir| dir.join(DISABLE_FILE_NAME).exists())
}

/// Installs the Present hook. Errors are logged and never propagate: damage tracking must keep
/// working even when the overlay cannot attach.
pub fn setup(tx: crate::event::Tx) {
    // Meter snapshots and commands (including unload) from the desktop app. `setup` runs
    // inside the hook's tokio runtime.
    feed::spawn();

    if is_disabled_by_user() {
        info!("Overlay disabled by {DISABLE_FILE_NAME} marker file");
        return;
    }

    // Each group releases one part of the game's input while the menu is open. A failure only
    // costs that part; the overlay and damage tracking keep working.
    let input_hooks: [(&str, fn() -> anyhow::Result<()>); 5] = [
        ("cursor", cursor::install),
        ("keyboard", keyboard::install),
        ("message", message_loop::install),
        ("DirectInput", dinput::install),
        ("gamepad", gamepad::install),
    ];
    for (name, install) in input_hooks {
        if let Err(error) = install() {
            warn!("Overlay {name} hooks unavailable: {error:#}");
        }
    }

    // `get_target_addrs` inside hudhook creates a dummy device and panics if that fails.
    // Isolate it on its own thread so a panic can only take the overlay down.
    let result = std::thread::Builder::new()
        .name("overlay-setup".into())
        .spawn(|| unsafe { install_present(tx) })
        .map(|handle| handle.join());

    match result {
        Ok(Ok(Ok(()))) => info!("Overlay Present hook installed"),
        Ok(Ok(Err(status))) => warn!("Overlay hook could not be applied: {status:?}"),
        Ok(Err(_)) => warn!("Overlay setup panicked; overlay disabled"),
        Err(error) => warn!("Could not spawn overlay setup thread: {error}"),
    }
}

/// The Present hook, kept here rather than inside hudhook so it can be removed again.
struct PresentHook(ImguiDx11Hooks);
// Only touched under the mutex, from setup and unload.
unsafe impl Send for PresentHook {}

static PRESENT: std::sync::Mutex<Option<PresentHook>> = std::sync::Mutex::new(None);

/// What `Hudhook::apply` does, keeping the hook object for [`shutdown`].
unsafe fn install_present(tx: crate::event::Tx) -> Result<(), MH_STATUS> {
    match MH_Initialize() {
        MH_STATUS::MH_OK | MH_STATUS::MH_ERROR_ALREADY_INITIALIZED => {}
        status => return Err(status),
    }
    let hooks = ImguiDx11Hooks::new(OverlayRenderLoop::new(tx));
    for hook in hooks.hooks() {
        hook.queue_enable()?;
    }
    match MH_ApplyQueued() {
        MH_STATUS::MH_OK => {}
        status => return Err(status),
    }
    *PRESENT.lock().unwrap_or_else(|e| e.into_inner()) = Some(PresentHook(hooks));
    Ok(())
}

/// Removes the overlay from the game, for unloading: input hooks first, then Present. The
/// overlay's state is freed once frames already inside Present have finished.
pub fn shutdown() {
    fn off<T: retour::Function>(name: &str, detour: &retour::StaticDetour<T>) {
        if detour.is_enabled() {
            if let Err(error) = unsafe { detour.disable() } {
                warn!("Could not remove the {name} hook: {error}");
            }
        }
    }
    off("ClipCursor", &cursor::ClipCursorHook);
    off("SetCursorPos", &cursor::SetCursorPosHook);
    off("GetCursorPos", &cursor::GetCursorPosHook);
    off("XInputGetState", &gamepad::XInputGetStateHook);
    off("GetAsyncKeyState", &keyboard::GetAsyncKeyStateHook);
    off("GetKeyState", &keyboard::GetKeyStateHook);
    off("GetKeyboardState", &keyboard::GetKeyboardStateHook);
    off("PeekMessageA", &message_loop::PeekMessageAHook);
    off("GetRawInputData", &message_loop::GetRawInputDataHook);
    dinput::uninstall();

    let present = PRESENT.lock().unwrap_or_else(|e| e.into_inner()).take();
    let Some(mut present) = present else {
        return;
    };
    unsafe {
        for hook in present.0.hooks() {
            if let Err(status) = hook.queue_disable() {
                warn!("Could not queue removing the Present hook: {status:?}");
            }
        }
        if MH_ApplyQueued() != MH_STATUS::MH_OK {
            warn!("Could not remove the Present hook; leaving the overlay state in place");
            return;
        }
    }
    // A few frames: any Present that entered the hook before it was removed returns.
    std::thread::sleep(Duration::from_millis(300));
    unsafe {
        // Restores the game's window procedure and frees the ImGui and D3D resources.
        present.0.unhook();
        let _ = MH_Uninitialize();
    }
    info!("Overlay removed");
}

/// In-game font selection. Changes are applied by rebuilding the atlas before a frame.
#[derive(Default)]
struct FontState {
    /// What the atlas currently uses, shown in the menu.
    description: String,
    /// Last problem with a chosen font.
    error: Option<String>,
    /// Rebuild the atlas before the next frame.
    reload: bool,
    /// Size shown by the slider; applied when the slider is released.
    size_draft: f32,
    /// Font files offered in the combo, listed when the menu first needs them.
    choices: Option<Vec<fonts::FontChoice>>,
    /// Pending "Open" dialog.
    browse: Option<fonts::FontBrowser>,
}

/// How often the overlay state is re-sent even without changes, so an app that connected later
/// still learns it.
const UI_STATE_RESEND: Duration = Duration::from_secs(2);
/// Where the settings menu opens until the player moves it.
const MENU_DEFAULT_POSITION: [f32; 2] = [40.0, 30.0];

/// Keeps the menu's title bar reachable after a resolution change.
fn menu_on_screen(position: [f32; 2], display: [f32; 2]) -> [f32; 2] {
    if display[0] <= 0.0 || display[1] <= 0.0 {
        return position;
    }
    [
        position[0].clamp(0.0, (display[0] - 120.0).max(0.0)),
        position[1].clamp(0.0, (display[1] - 40.0).max(0.0)),
    ]
}

/// How long the config must stay unchanged while the menu is open before it is saved.
const SAVE_DELAY: Duration = Duration::from_secs(1);

struct OverlayRenderLoop {
    menu_open: bool,
    /// Reports the overlay state to the app (tray check marks).
    tx: crate::event::Tx,
    last_ui_state: Option<(OverlayUiState, Instant)>,
    menu_hotkey: hotkey::HotkeyWatcher,
    /// Recording a new menu hotkey.
    key_capture: Option<hotkey::KeyCapture>,
    font: FontState,
    meter: meter::MeterWindow,
    enemy_hp: enemy_hp::EnemyHpWindow,
    damage_taken: damage_taken::DamageTakenWindow,
    combat_log: combat_log::CombatLogWindow,
    plugins: plugins::PluginsWindow,
    settings_editor: settings_menu::SettingsEditor,
    /// Latest snapshot from the app; `None` until it connects.
    snapshot: Option<feed::Snapshot>,
    config: config::OverlayConfig,
    /// What is on disk; compared against `config` to save only real changes.
    saved_config: config::OverlayConfig,
    /// Menu sections whose saved folding has been applied this session.
    applied_sections: std::collections::HashSet<&'static str>,
    /// When the config last differed from the previous frame, to save shortly after edits.
    last_config_change: Option<(config::OverlayConfig, Instant)>,
}

impl OverlayRenderLoop {
    fn new(tx: crate::event::Tx) -> Self {
        let config = config::load();
        Self {
            // Open on start, so the menu (and its hotkey) is easy to discover.
            menu_open: true,
            tx: tx.clone(),
            last_ui_state: None,
            menu_hotkey: hotkey::HotkeyWatcher::default(),
            key_capture: None,
            font: FontState {
                size_draft: config.font.size,
                ..FontState::default()
            },
            meter: meter::MeterWindow::new(tx.clone()),
            enemy_hp: enemy_hp::EnemyHpWindow::default(),
            damage_taken: damage_taken::DamageTakenWindow::default(),
            combat_log: combat_log::CombatLogWindow::default(),
            plugins: plugins::PluginsWindow::default(),
            settings_editor: settings_menu::SettingsEditor::new(tx),
            snapshot: None,
            saved_config: config.clone(),
            last_config_change: None,
            applied_sections: Default::default(),
            config,
        }
    }

    fn apply_style(ctx: &mut imgui::Context) {
        let style = ctx.style_mut();
        style.use_dark_colors();
        style.window_rounding = 6.0;
        style.frame_rounding = 4.0;
        style.grab_rounding = 4.0;
        style.window_border_size = 0.0;
        style.window_padding = [8.0, 6.0];
        style.item_spacing = [6.0, 4.0];
    }

    fn render_menu(&mut self, ui: &imgui::Ui, settings: Option<&OverlaySettings>) {
        let mut open = self.menu_open;
        let position = menu_on_screen(
            self.config.menu_position.unwrap_or(MENU_DEFAULT_POSITION),
            ui.io().display_size,
        );
        ui.window("GBFR Logs 设置")
            .position(position, Condition::FirstUseEver)
            .flags(WindowFlags::ALWAYS_AUTO_RESIZE)
            .opened(&mut open)
            .build(|| {
                // Remembered like the other windows' positions.
                self.config.menu_position = Some(ui.window_pos());
                self.render_hotkey_settings(ui);
                ui.separator();
                self.render_window_toggles(ui);
                if ui.button("清空数据") {
                    self.clear_data();
                }
                if ui.is_item_hovered() {
                    ui.tooltip_text(
                        "清空各窗口的统计，从下一次命中重新开始。已有数据会先保存为一条日志。",
                    );
                }
                ui.separator();
                // Each part folds on its own; what is folded is remembered in overlay.json.
                if self.section(ui, "meter", "伤害统计") {
                    self.render_meter_settings(ui);
                }
                if self.section(ui, "enemy_hp", "敌人血量") {
                    self.render_enemy_hp_settings(ui);
                }
                if self.section(ui, "damage_taken", "战犯榜") {
                    self.render_damage_taken_settings(ui);
                }
                if self.section(ui, "combat_log", "战斗日志") {
                    self.render_combat_log_settings(ui);
                }

                let settings_title = settings
                    .map(|settings| settings.labels.title.clone())
                    .filter(|title| !title.is_empty())
                    .unwrap_or_else(|| "统计设置".into());
                if self.section(ui, "meter_settings", &settings_title) {
                    self.settings_editor.render(ui, settings);
                }
                if self.section(ui, "font", "字体") {
                    self.render_font_settings(ui);
                }
                if self.section(ui, "debug_view", "调试视图") {
                    self.render_debug_view_settings(ui);
                }
                ui.separator();
                ui.text_disabled(format!(
                    "按 {} 关闭菜单，也可在托盘菜单中打开/关闭",
                    self.config.menu_hotkey.label()
                ));
            });
        self.menu_open = open;
    }

    /// Sliders apply on the next frame, so the meter resizes while they are dragged.
    fn render_meter_settings(&mut self, ui: &imgui::Ui) {
        let meter = &mut self.config.meter;
        ui.checkbox("伤害条按攻击类型分段", &mut meter.segment_by_attack_type);
        let (min_width, max_width) = config::METER_WIDTH_RANGE;
        ui.slider_config("宽度", min_width, max_width)
            .display_format("%.0f px")
            .build(&mut meter.width);
        let (min_scale, max_scale) = config::METER_SCALE_RANGE;
        ui.slider_config("缩放", min_scale, max_scale)
            .display_format("%.2fx")
            .build(&mut meter.scale);
        if ui.button("重置位置和大小") {
            *meter = config::MeterConfig {
                sort: meter.sort,
                segment_by_attack_type: meter.segment_by_attack_type,
                ..config::MeterConfig::default()
            };
            self.meter.reset_position();
        }
        ui.text_disabled("菜单打开时可直接拖动伤害统计窗口");
    }

    /// One checkbox per part of the debug view, two per row.
    fn render_debug_view_settings(&mut self, ui: &imgui::Ui) {
        ui.checkbox("启用调试视图", &mut self.config.debug_view);
        let debug = &mut self.config.debug;
        let toggles: [(&str, &mut bool); 11] = [
            ("状态行", &mut debug.status_line),
            ("敌人标记", &mut debug.enemies),
            ("受击判定框", &mut debug.hurtboxes),
            ("敌人朝向", &mut debug.facing),
            ("命中点", &mut debug.hit_points),
            ("队员与玩家", &mut debug.party),
            ("NPC", &mut debug.npcs),
            ("道具与宝箱", &mut debug.items),
            ("场景物件", &mut debug.objects),
            ("身体碰撞", &mut debug.body_collision),
            ("地形碰撞", &mut debug.terrain),
        ];
        for (i, (label, value)) in toggles.into_iter().enumerate() {
            if i % 2 == 1 {
                ui.same_line_with_pos(160.0);
            }
            ui.checkbox(label, value);
        }
        ui.checkbox("画面按 16:9 显示（有黑边时）", &mut debug.fit_16_9);
        if ui.is_item_hovered() {
            ui.tooltip_text("游戏画面四周有黑边时打开；带鱼屏等画面铺满窗口时关闭，标记才能对准。");
        }
        if ui.button("全部显示") {
            *debug = config::DebugViewConfig::default();
        }
    }

    /// A collapsible menu section; returns whether it is open. The saved folding is applied the
    /// first time the section is drawn, after that ImGui keeps it and changes are saved back.
    fn section(&mut self, ui: &imgui::Ui, id: &'static str, label: &str) -> bool {
        let collapsed = self.config.collapsed_sections.iter().any(|s| s == id);
        if self.applied_sections.insert(id) {
            unsafe {
                imgui::sys::igSetNextItemOpen(!collapsed, imgui::sys::ImGuiCond_Always as i32)
            };
        }
        let open = ui.collapsing_header(format!("{label}###{id}"), imgui::TreeNodeFlags::empty());
        if open == collapsed {
            if open {
                self.config.collapsed_sections.retain(|s| s != id);
            } else {
                self.config.collapsed_sections.push(id.to_string());
            }
        }
        open
    }

    /// Asks the app to start counting again and forgets the enemies tracked in game.
    fn clear_data(&mut self) {
        crate::hooks::enemy_hp::reset();
        let _ = self.tx.send(Message::OverlayClearRequest);
    }

    /// One checkbox per independent window; the tray mirrors them.
    fn render_window_toggles(&mut self, ui: &imgui::Ui) {
        ui.text("显示的窗口");
        for (i, window) in OverlayWindow::ALL.into_iter().enumerate() {
            if i > 0 {
                ui.same_line();
            }
            ui.checkbox(window_label(window), self.config.window_shown_mut(window));
        }

    }

    fn render_combat_log_settings(&mut self, ui: &imgui::Ui) {
        let log = &mut self.config.combat_log;
        let (min_width, max_width) = config::ENEMY_HP_WIDTH_RANGE;
        ui.slider_config("宽度##combat_log", min_width, max_width)
            .display_format("%.0f px")
            .build(&mut log.width);
        let (min_height, max_height) = config::COMBAT_LOG_HEIGHT_RANGE;
        ui.slider_config("高度##combat_log", min_height, max_height)
            .display_format("%.0f px")
            .build(&mut log.height);
        let (min_scale, max_scale) = config::METER_SCALE_RANGE;
        ui.slider_config("缩放##combat_log", min_scale, max_scale)
            .display_format("%.2fx")
            .build(&mut log.scale);
        if ui.button("重置位置和大小##combat_log") {
            *log = config::CombatLogConfig::default();
            self.combat_log.reset_position();
        }
        ui.text_disabled("菜单打开时可上下滚动查看");
    }

    fn render_damage_taken_settings(&mut self, ui: &imgui::Ui) {
        let taken = &mut self.config.damage_taken;
        let (min_width, max_width) = config::ENEMY_HP_WIDTH_RANGE;
        ui.slider_config("宽度##damage_taken", min_width, max_width)
            .display_format("%.0f px")
            .build(&mut taken.width);
        let (min_scale, max_scale) = config::METER_SCALE_RANGE;
        ui.slider_config("缩放##damage_taken", min_scale, max_scale)
            .display_format("%.2fx")
            .build(&mut taken.scale);
        if ui.button("重置位置和大小##damage_taken") {
            *taken = config::DamageTakenConfig::default();
            self.damage_taken.reset_position();
        }
    }

    fn render_enemy_hp_settings(&mut self, ui: &imgui::Ui) {
        let enemy = &mut self.config.enemy_hp;
        let (min_width, max_width) = config::ENEMY_HP_WIDTH_RANGE;
        ui.slider_config("宽度##enemy_hp", min_width, max_width)
            .display_format("%.0f px")
            .build(&mut enemy.width);
        let (min_scale, max_scale) = config::METER_SCALE_RANGE;
        ui.slider_config("缩放##enemy_hp", min_scale, max_scale)
            .display_format("%.2fx")
            .build(&mut enemy.scale);
        let (min_count, max_count) = config::ENEMY_HP_COUNT_RANGE;
        ui.slider_config("显示数量##enemy_hp", min_count, max_count)
            .build(&mut enemy.max_enemies);
        if ui.button("重置位置和大小##enemy_hp") {
            *enemy = config::EnemyHpConfig::default();
            self.enemy_hp.reset_position();
        }
    }

    /// Shows the menu hotkey and lets the user record a new one.
    fn render_hotkey_settings(&mut self, ui: &imgui::Ui) {
        ui.text(format!("菜单快捷键: {}", self.config.menu_hotkey.label()));
        ui.same_line();
        if self.key_capture.is_some() {
            if ui.button("取消") {
                self.key_capture = None;
            }
            ui.text_colored(
                [1.0, 0.85, 0.4, 1.0],
                "请按下新的快捷键（可加 Ctrl/Shift/Alt，Esc 取消）",
            );
        } else if ui.button("更改") {
            self.key_capture = Some(hotkey::KeyCapture::start());
        }
    }

    /// Font picker: system/user font files, a file browser and the glyph size.
    fn render_font_settings(&mut self, ui: &imgui::Ui) {
        ui.text_disabled(format!("当前: {}", self.font.description));

        let choices = self.font.choices.get_or_insert_with(fonts::discover_fonts);
        let current = self.config.font.path.as_deref();
        let preview = match current {
            None => "系统默认 (微软雅黑)".to_string(),
            Some(path) => Path::new(path).file_name().map_or_else(
                || path.to_string(),
                |name| name.to_string_lossy().into_owned(),
            ),
        };
        let mut picked: Option<Option<PathBuf>> = None;
        if let Some(_combo) = ui.begin_combo("字体文件", &preview) {
            if ui
                .selectable_config("系统默认 (微软雅黑)")
                .selected(current.is_none())
                .build()
            {
                picked = Some(None);
            }
            for choice in choices.iter() {
                let selected = current.is_some_and(|path| Path::new(path) == choice.path);
                if ui
                    .selectable_config(&choice.label)
                    .selected(selected)
                    .build()
                {
                    picked = Some(Some(choice.path.clone()));
                }
            }
        }
        ui.same_line();
        if self.font.browse.is_none() && ui.button("浏览…") {
            self.font.browse = Some(fonts::FontBrowser::open());
        }
        if let Some(browser) = &self.font.browse {
            match browser.poll() {
                Some(result) => {
                    self.font.browse = None;
                    if let Some(path) = result {
                        picked = Some(Some(path));
                    }
                }
                None => ui.text_disabled("请在弹出的对话框中选择字体文件…"),
            }
        }
        if let Some(path) = picked {
            self.choose_font(path);
        }

        let (min_size, max_size) = fonts::FONT_SIZE_RANGE;
        ui.slider_config("字号", min_size, max_size)
            .display_format("%.0f px")
            .build(&mut self.font.size_draft);
        // Rebuilding the atlas takes a moment, so only apply once the slider is released.
        if ui.is_item_deactivated_after_edit() && self.font.size_draft != self.config.font.size {
            self.config.font.size = self.font.size_draft;
            self.font.reload = true;
        }

        if let Some(error) = &self.font.error {
            ui.text_colored([1.0, 0.45, 0.45, 1.0], error);
        }
    }

    /// Validates a chosen font before using it: stb_truetype aborts the game on fonts it
    /// cannot read, so unsupported files never reach the atlas.
    fn choose_font(&mut self, path: Option<PathBuf>) {
        if let Some(path) = &path {
            match std::fs::read(path) {
                Ok(bytes) if fonts::is_supported_font(&bytes) => {}
                Ok(_) => {
                    self.font.error = Some(format!(
                        "无法使用 {}: 仅支持 TrueType 轮廓的 .ttf / .ttc 字体",
                        path.display()
                    ));
                    return;
                }
                Err(error) => {
                    self.font.error = Some(format!("无法读取 {}: {error}", path.display()));
                    return;
                }
            }
        }
        self.font.error = None;
        self.config.font.path = path.map(|path| path.to_string_lossy().into_owned());
        self.font.reload = true;
    }

    /// Fills the atlas with the configured font (or the system default) and its fallbacks.
    fn fill_font_atlas(&mut self, ctx: &mut imgui::Context) {
        let custom = self.config.font.path.as_deref().map(Path::new);
        let (set, error) = fonts::FontSet::load(custom, self.config.font.size);
        if error.is_some() {
            self.font.error = error;
        }
        self.font.description = set.description.clone();
        let atlas = ctx.fonts();
        atlas.clear();
        atlas.add_font(&set.sources());
    }

    /// Rebuilds the atlas with the current font settings and uploads it as a new texture.
    fn rebuild_fonts(&mut self, ctx: &mut imgui::Context, render_context: &mut dyn RenderContext) {
        self.fill_font_atlas(ctx);
        let atlas = ctx.fonts();
        let texture = atlas.build_rgba32_texture();
        match render_context.load_texture(texture.data, texture.width, texture.height) {
            Ok(id) => ctx.fonts().tex_id = id,
            Err(error) => {
                warn!("Could not upload the rebuilt font atlas: {error:?}");
                self.font.error = Some("字体纹理上传失败".to_string());
            }
        }
    }

    /// Sends the visible state to the app when it changes, and periodically so a newly
    /// connected app catches up.
    fn report_ui_state(&mut self) {
        let state = OverlayUiState {
            visible_windows: OverlayWindow::ALL
                .into_iter()
                .filter(|window| *self.config.window_shown(*window))
                .collect(),
            menu_open: self.menu_open,
            menu_hotkey: self.config.menu_hotkey.label(),
            tracked_enemies: {
                let mut hashes: Vec<u32> = crate::hooks::enemy_hp::instances()
                    .into_iter()
                    .map(|(hash, _)| hash)
                    .collect();
                hashes.sort_unstable();
                hashes.dedup();
                hashes
            },
        };
        let due = self.last_ui_state.as_ref().map_or(true, |(last, sent)| {
            *last != state || sent.elapsed() >= UI_STATE_RESEND
        });
        if due {
            // Fails only while no app is connected.
            let _ = self.tx.send(Message::OverlayUiState(state.clone()));
            self.last_ui_state = Some((state, Instant::now()));
        }
    }

    /// Settings only change while the menu is open, so saving once it is closed writes each
    /// round of edits a single time.
    fn save_if_changed(&mut self) {
        if self.config == self.saved_config {
            self.last_config_change = None;
            return;
        }
        // Track when the config last moved, so a drag or slider writes once it settles.
        let settled = match &self.last_config_change {
            Some((seen, since)) if *seen == self.config => since.elapsed() >= SAVE_DELAY,
            _ => {
                self.last_config_change = Some((self.config.clone(), Instant::now()));
                false
            }
        };
        // Saved right away once the menu closes, and while it is open once edits settle, so
        // changes survive the game or the app closing with the menu still open.
        if !self.menu_open || settled {
            config::save(&self.config);
            self.saved_config = self.config.clone();
            self.last_config_change = None;
        }
    }
}

impl ImguiRenderLoop for OverlayRenderLoop {
    fn initialize<'a>(
        &'a mut self,
        ctx: &mut imgui::Context,
        _render_context: &'a mut dyn RenderContext,
    ) {
        // Never write imgui.ini into the game directory.
        ctx.set_ini_filename(None::<PathBuf>);
        Self::apply_style(ctx);

        // hudhook builds and uploads the atlas right after `initialize`.
        self.fill_font_atlas(ctx);

        info!("Overlay render loop initialized");
    }

    fn before_render<'a>(
        &'a mut self,
        ctx: &mut imgui::Context,
        render_context: &'a mut dyn RenderContext,
    ) {
        // Fonts can only change between frames.
        if std::mem::take(&mut self.font.reload) {
            self.rebuild_fonts(ctx, render_context);
        }
        if let Some(capture) = &mut self.key_capture {
            match capture.poll() {
                Some(hotkey::CaptureResult::Captured(combo)) => {
                    self.config.menu_hotkey = combo;
                    // The new key is still down; don't let it close the menu right away.
                    self.menu_hotkey.suppress_until_released();
                    self.key_capture = None;
                }
                Some(hotkey::CaptureResult::Cancelled) => self.key_capture = None,
                None => {}
            }
        } else if self.menu_hotkey.pressed(&self.config.menu_hotkey) {
            self.menu_open = !self.menu_open;
        }
        // The tray menu can toggle both, e.g. for keyboards without the hotkey.
        if feed::take_menu_toggle() {
            self.menu_open = !self.menu_open;
            self.key_capture = None;
        }
        for window in feed::take_window_toggles() {
            let shown = self.config.window_shown_mut(window);
            *shown = !*shown;
        }
        if !self.menu_open {
            self.key_capture = None;
        }
        // Also covers the menu being closed through its title-bar button during `render`.
        cursor::set_captured(self.menu_open);
        dinput::set_blocked(self.menu_open);
        keyboard::set_blocked(self.menu_open);
        message_loop::set_blocked(self.menu_open);
        keyboard::sync_modifiers(ctx.io_mut());
        // The game usually hides the OS cursor; let ImGui draw one while the menu takes input,
        // unless Windows already shows its own (two cursors otherwise).
        ctx.io_mut().mouse_draw_cursor = self.menu_open && !cursor::os_cursor_shown();
    }

    fn render(&mut self, ui: &mut imgui::Ui) {
        feed::refresh(&mut self.snapshot);
        crate::hooks::enhanced_ai::tick();

        // Another resolution than the windows were laid out for: scale their positions and sizes
        // (saved with the rest of the settings) and place them again.
        if self.config.adapt_to_display(ui.io().display_size) {
            info!("Overlay layout scaled to {:?}", ui.io().display_size);
            self.meter.replace();
            self.enemy_hp.replace();
            self.damage_taken.replace();
            self.combat_log.replace();
            self.plugins.replace();
        }
        fps::frame();

        if self.config.show_meter {
            let state = self.snapshot.as_ref().map(|snapshot| &snapshot.state);
            let values = state.map(|state| self.settings_editor.effective(&state.settings).clone());
            let view = state
                .zip(values.as_ref())
                .map(|(state, values)| meter::MeterView { state, values });
            self.meter
                .render(ui, self.menu_open, &mut self.config.meter, view);
        }
        // Under the windows: the background draw list, independent of the windows' lists.
        if self.config.debug_view {
            if let Some(base) = crate::diagnostics::game_base() {
                let state = self.snapshot.as_ref().map(|snapshot| &snapshot.state);
                debug_view::render(ui, base, state, &self.config.debug);
            }
        }
        if self.config.show_combat_log {
            let state = self.snapshot.as_ref().map(|snapshot| &snapshot.state);
            let lines = state.map_or(&[][..], |state| state.combat_log.as_slice());
            let transparency = state.map_or(0.35, |state| {
                self.settings_editor.effective(&state.settings).transparency
            });
            self.combat_log.render(
                ui,
                self.menu_open,
                &mut self.config.combat_log,
                lines,
                transparency,
            );
        }
        if self.config.show_damage_taken {
            let state = self.snapshot.as_ref().map(|snapshot| &snapshot.state);
            let transparency = state.map_or(0.35, |state| {
                self.settings_editor.effective(&state.settings).transparency
            });
            self.damage_taken.render(
                ui,
                self.menu_open,
                &mut self.config.damage_taken,
                state,
                transparency,
            );
        }
        if self.config.show_enemy_hp {
            let state = self.snapshot.as_ref().map(|snapshot| &snapshot.state);
            let names = state.map_or(&[][..], |state| state.enemies.as_slice());
            let transparency = state.map_or(0.35, |state| {
                self.settings_editor.effective(&state.settings).transparency
            });
            self.enemy_hp.render(
                ui,
                self.menu_open,
                &mut self.config.enemy_hp,
                names,
                transparency,
            );
        }
        // The plugins run whether their window is shown or not.
        let repeat = &self.config.plugins.auto_repeat;
        crate::hooks::auto_repeat::set_options(repeat.limit_count.then_some(repeat.count));
        crate::hooks::treasure::set_enabled(self.config.plugins.open_treasure);
        crate::hooks::assist_unlock::set_enabled(self.config.plugins.unlock_assist);
        crate::hooks::enhanced_ai::set_enabled(self.config.plugins.enhanced_ai);
        if self.config.show_plugins {
            self.plugins
                .render(ui, self.menu_open, &mut self.config.plugins);
        }
        if self.menu_open {
            // A copy, so the menu can borrow the loop mutably while editing.
            let settings = self
                .snapshot
                .as_ref()
                .map(|snapshot| snapshot.state.settings.clone());
            self.render_menu(ui, settings.as_ref());
        }
        self.save_if_changed();
        self.report_ui_state();
    }

    fn message_filter(&self, _io: &imgui::Io) -> MessageFilter {
        if self.menu_open {
            MessageFilter::InputAll
        } else {
            MessageFilter::empty()
        }
    }
}

/// Menu label of a window's visibility checkbox.
fn window_label(window: OverlayWindow) -> &'static str {
    match window {
        OverlayWindow::Meter => "伤害统计",
        OverlayWindow::EnemyHp => "敌人血量",
        OverlayWindow::DamageTaken => "战犯榜",
        OverlayWindow::CombatLog => "战斗日志",
        OverlayWindow::Plugins => "插件",
    }
}
