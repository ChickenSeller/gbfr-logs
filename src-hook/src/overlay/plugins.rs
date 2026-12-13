//! In-game plugins window: features that act on the game rather than show data. Its options can
//! be changed while the menu is open; otherwise it only shows what the plugins are doing.

use hudhook::imgui::{Ui, WindowFlags};

use super::config::{PluginsConfig, AUTO_REPEAT_COUNT_RANGE};
use crate::hooks::auto_repeat::{self, StopReason};

/// Default layout: under the menu's default place, on the left.
const DEFAULT_POSITION: [f32; 2] = [25.0, 420.0];
const ACTIVE_COLOR: [f32; 4] = [0.45, 0.85, 0.45, 1.0];
const WARNING_COLOR: [f32; 4] = [0.95, 0.75, 0.35, 1.0];

#[derive(Default)]
pub struct PluginsWindow {
    placement: super::placement::Placement,
}

impl PluginsWindow {
    pub fn replace(&mut self) {
        self.placement.replace();
    }

    pub fn render(&mut self, ui: &Ui, interactive: bool, config: &mut PluginsConfig) {
        let mut flags = WindowFlags::NO_COLLAPSE
            | WindowFlags::ALWAYS_AUTO_RESIZE
            | WindowFlags::NO_FOCUS_ON_APPEARING;
        if !interactive {
            flags |= WindowFlags::NO_INPUTS;
        }
        let display = ui.io().display_size;
        let default = super::placement::scaled_default(DEFAULT_POSITION, display);
        let (position, condition) = self
            .placement
            .place(config.position.unwrap_or(default), display);
        let alpha = if interactive { 0.9 } else { 0.6 };
        let mut window_size = [0.0, 0.0];
        ui.window("插件###plugins")
            .position(position, condition)
            .bg_alpha(alpha)
            .flags(flags)
            .build(|| {
                render_auto_repeat(ui, interactive, config);
                ui.separator();
                render_treasure(ui, interactive, config);
                window_size = ui.window_size();
                if interactive {
                    config.position = Some(ui.window_pos());
                }
            });
        if window_size[0] > 0.0 {
            self.placement.set_size(window_size);
        }
    }
}

fn render_auto_repeat(ui: &Ui, interactive: bool, config: &mut PluginsConfig) {
    let options = &mut config.auto_repeat;
    let status = auto_repeat::status();

    ui.text("自动重复任务");
    if !status.installed {
        ui.text_colored(WARNING_COLOR, "当前游戏版本不支持");
        return;
    }

    let mut enabled = status.enabled;
    if ui.checkbox("重复任务", &mut enabled) {
        auto_repeat::set_enabled(enabled);
    }
    if ui.is_item_hovered() {
        ui.tooltip_text(
            "结算时自动选择「再次挑战」并跳过结算，刷完设定局数后自动结束结算。仅单人游玩时生效，联机时不动作。\n游戏重启后默认关闭。",
        );
    }

    if interactive {
        ui.checkbox("共刷", &mut options.limit_count);
        if options.limit_count {
            ui.same_line();
            ui.set_next_item_width(90.0);
            let mut count = options.count as i32;
            if ui.input_int("局##auto_repeat_count", &mut count).build() {
                options.count = (count.max(0) as u32)
                    .clamp(AUTO_REPEAT_COUNT_RANGE.0, AUTO_REPEAT_COUNT_RANGE.1);
            }
        }
    }

    if status.enabled {
        ui.text_colored(ACTIVE_COLOR, format!("运行中：第 {} 局", status.run));
        if status.online {
            ui.text_colored(WARNING_COLOR, "联机中，暂不生效");
        }
    } else {
        let reason = match status.stop_reason {
            StopReason::None => None,
            StopReason::CountReached => Some("已刷完设定局数，已停止"),
        };
        if let Some(reason) = reason {
            ui.text_colored(WARNING_COLOR, reason);
        } else {
            ui.text_disabled("未开启");
        }
    }
    if !interactive {
        ui.text_disabled("打开菜单后可修改");
    }
}

fn render_treasure(ui: &Ui, interactive: bool, config: &mut PluginsConfig) {
    ui.text("宝箱");
    if !crate::hooks::treasure::installed() {
        ui.text_colored(WARNING_COLOR, "当前游戏版本不支持");
        return;
    }
    if interactive {
        ui.checkbox("自动打开任务中的宝箱", &mut config.open_treasure);
        if ui.is_item_hovered() {
            ui.tooltip_text("任务地图里的宝箱出现后直接打开，不用走过去。仅单人游玩时生效。");
        }
    } else if config.open_treasure {
        ui.text_colored(ACTIVE_COLOR, "自动打开宝箱：开");
    } else {
        ui.text_disabled("自动打开宝箱：关");
    }
}
