//! In-game plugins window: features that act on the game rather than show data. Its options can
//! be changed while the menu is open; otherwise it only shows what the plugins are doing.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use hudhook::imgui::{TabItemFlags, Ui, WindowFlags};

use super::config::{PluginsConfig, SaleRule, SigilSaleConfig, AUTO_REPEAT_COUNT_RANGE};
use crate::hooks::auto_repeat::{self, StopReason};
use crate::hooks::sigil_sale::{self, SaleKind};
use crate::hooks::sigils::{self, Names, Rules, Sigil};

/// Default layout: under the menu's default place, on the left.
const DEFAULT_POSITION: [f32; 2] = [25.0, 420.0];
const ACTIVE_COLOR: [f32; 4] = [0.45, 0.85, 0.45, 1.0];
const WARNING_COLOR: [f32; 4] = [0.95, 0.75, 0.35, 1.0];

#[derive(Default)]
pub struct PluginsWindow {
    placement: super::placement::Placement,
    sigil_sale: SigilSaleState,
}

/// The sigil sale rules window and the inventory it was last given.
#[derive(Default)]
struct SigilSaleState {
    open: bool,
    search: String,
    inventory: Vec<Sigil>,
    read_at: Option<Instant>,
    /// A sale waiting for the player to confirm it.
    confirm: Option<SaleKind>,
    /// The rules window just opened: select the tab of the rule in use.
    restore_tab: bool,
    /// Each trait's icon name, read once.
    icons: HashMap<u32, Option<String>>,
    /// Sigils ticked in the preview (by instance) when each is confirmed one by one.
    ticked: HashSet<u32>,
    /// The preview row the keyboard or gamepad is on.
    cursor: usize,
    /// The cursor moved by keyboard or gamepad: scroll it into view.
    scroll_to_cursor: bool,
    gamepad: super::gamepad::Gamepad,
    /// The preview list had focus last frame (gamepad presses count only after that).
    list_focused: bool,
}

impl SigilSaleState {
    /// What a sale sells: the picked sigils, or, confirming one by one, the ticked ones of them.
    fn to_sell<'a>(&self, picked: &[&'a Sigil], confirm_each: bool) -> Vec<&'a Sigil> {
        picked
            .iter()
            .copied()
            .filter(|sigil| !confirm_each || self.ticked.contains(&sigil.instance))
            .collect()
    }
}

/// How often the inventory is read again while the plugins window shows the sale.
const INVENTORY_REFRESH: Duration = Duration::from_secs(2);

impl SigilSaleState {
    fn refresh(&mut self) {
        if self
            .read_at
            .is_some_and(|at| at.elapsed() < INVENTORY_REFRESH)
        {
            return;
        }
        self.read_at = Some(Instant::now());
        if let Some(inventory) = sigils::inventory() {
            self.inventory = inventory;
        }
        let mut new_icons = false;
        for sigil in &self.inventory {
            for id in std::iter::once(sigil.main).chain(sigil.sub) {
                if !self.icons.contains_key(&id) {
                    self.icons.insert(id, sigils::trait_icon(id));
                    new_icons = true;
                }
            }
        }
        if new_icons {
            log_icons(&self.icons);
        }
    }

    fn icon(&self, id: u32) -> Option<&str> {
        self.icons.get(&id).and_then(|icon| icon.as_deref())
    }
}

/// A trait's category, from its icon name (`01_00`, `02_05`, `05_pl0000`, ...): the game colours
/// the icon by it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TraitCategory {
    /// 基础能力: silver grey.
    Basic,
    /// 攻击: orange.
    Attack,
    /// 防御: blue.
    Defense,
    /// 辅助: pink.
    Support,
    /// 特殊: purple.
    Special,
    /// 特殊, one character's own: cyan to blue to purple.
    Character,
}

fn trait_category(icon: &str) -> Option<TraitCategory> {
    Some(match icon.get(..2)? {
        "01" => TraitCategory::Basic,
        "02" => TraitCategory::Attack,
        "03" => TraitCategory::Defense,
        "04" => TraitCategory::Support,
        "05" if icon[2..].starts_with("_pl") => TraitCategory::Character,
        "05" => TraitCategory::Special,
        _ => return None,
    })
}

const UNKNOWN_TRAIT_COLOR: [f32; 4] = [0.4, 0.4, 0.4, 1.0];
/// Behind the preview row the keyboard or gamepad is on.
const CURSOR_ROW_COLOR: [f32; 4] = [0.35, 0.55, 0.95, 0.35];
/// Cyan, white, purple, from the top left to the bottom right.
const CHARACTER_GRADIENT: [[f32; 4]; 3] = [
    [0.20, 0.85, 0.95, 1.0],
    [0.97, 0.97, 1.00, 1.0],
    [0.62, 0.30, 0.95, 1.0],
];

/// The character gradient's colour at `t` (0 top left, 1 bottom right).
fn character_gradient(t: f32) -> [f32; 4] {
    let t = t.clamp(0.0, 1.0);
    if t < 0.5 {
        lerp_color(CHARACTER_GRADIENT[0], CHARACTER_GRADIENT[1], t * 2.0)
    } else {
        lerp_color(CHARACTER_GRADIENT[1], CHARACTER_GRADIENT[2], t * 2.0 - 1.0)
    }
}

fn category_color(category: TraitCategory) -> [f32; 4] {
    match category {
        TraitCategory::Basic => [0.76, 0.78, 0.82, 1.0],
        TraitCategory::Attack => [0.96, 0.56, 0.16, 1.0],
        TraitCategory::Defense => [0.28, 0.56, 0.96, 1.0],
        TraitCategory::Support => [0.96, 0.46, 0.72, 1.0],
        TraitCategory::Special => [0.66, 0.40, 0.92, 1.0],
        TraitCategory::Character => CHARACTER_GRADIENT[1],
    }
}

fn lerp_color(a: [f32; 4], b: [f32; 4], t: f32) -> [f32; 4] {
    std::array::from_fn(|i| a[i] + (b[i] - a[i]) * t)
}

/// A filled circle in the trait's category colour, as the game's icons show it; a character's
/// own traits get a diagonal cyan-white-purple gradient.
fn trait_marker(ui: &Ui, icon: Option<&str>) {
    let size = ui.text_line_height() * 0.75;
    let [x, y] = ui.cursor_screen_pos();
    let radius = size * 0.5;
    let center = [x + radius, y + ui.frame_height() * 0.5];
    let draw = ui.get_window_draw_list();
    match icon.and_then(trait_category) {
        Some(TraitCategory::Character) => {
            // The circle as one-pixel rows; along a row the diagonal gradient is linear, so each
            // row is one or two strips with their ends' colours, split where it turns white.
            let (left, top) = (center[0] - radius, center[1] - radius);
            let at = |px: f32, py: f32| ((px - left) + (py - top)) / (2.0 * size);
            let rows = size.ceil().max(1.0) as i32;
            for row in 0..rows {
                let y0 = top + row as f32;
                let mid_y = y0 + 0.5;
                let dy = mid_y - center[1];
                let half = (radius * radius - dy * dy).max(0.0).sqrt();
                if half <= 0.0 {
                    continue;
                }
                let (x0, x1) = (center[0] - half, center[0] + half);
                let (t0, t1) = (at(x0, mid_y), at(x1, mid_y));
                let mut stops = vec![(x0, t0)];
                if t0 < 0.5 && t1 > 0.5 {
                    stops.push((x0 + (x1 - x0) * (0.5 - t0) / (t1 - t0), 0.5));
                }
                stops.push((x1, t1));
                for pair in stops.windows(2) {
                    let ((a, ta), (b, tb)) = (pair[0], pair[1]);
                    let (ca, cb) = (character_gradient(ta), character_gradient(tb));
                    draw.add_rect_filled_multicolor([a, y0], [b, y0 + 1.0], ca, cb, cb, ca);
                }
            }
        }
        category => {
            let color = category.map_or(UNKNOWN_TRAIT_COLOR, category_color);
            draw.add_circle(center, radius, color).filled(true).build();
        }
    }
    ui.dummy([size, ui.frame_height()]);
}

/// Logs which traits share each icon, to tell the icons' categories apart.
fn log_icons(icons: &HashMap<u32, Option<String>>) {
    let names = Names::get();
    let mut groups: std::collections::BTreeMap<&str, Vec<String>> = Default::default();
    for (id, icon) in icons {
        groups
            .entry(icon.as_deref().unwrap_or("?"))
            .or_default()
            .push(names.trait_name(*id));
    }
    for (icon, mut traits) in groups {
        traits.sort();
        log::debug!("Sigil trait icon {icon}: {}", traits.join("、"));
    }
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
                ui.separator();
                render_assist_unlock(ui, interactive, config);
                ui.separator();
                render_enhanced_ai(ui, interactive, config);
                ui.separator();
                render_sigil_sale(ui, interactive, config, &mut self.sigil_sale);
                window_size = ui.window_size();
                if interactive {
                    config.position = Some(ui.window_pos());
                }
            });
        if window_size[0] > 0.0 {
            self.placement.set_size(window_size);
        }
        if interactive && self.sigil_sale.open {
            render_sigil_rules(ui, &mut config.sigil_sale, &mut self.sigil_sale);
        }
    }
}

/// What the rules pick from the inventory, and why the others are left.
struct SalePreview<'a> {
    picked: Vec<&'a Sigil>,
    locked: usize,
    equipped: usize,
}

fn preview<'a>(inventory: &'a [Sigil], config: &SigilSaleConfig) -> SalePreview<'a> {
    // Only the active rule picks; the other tabs keep their choices for later.
    fn only(active: SaleRule, rule: SaleRule, traits: &[u32]) -> &[u32] {
        if active == rule {
            traits
        } else {
            &[]
        }
    }
    let active = config.active_rule;
    let rules = Rules {
        main: only(active, SaleRule::Main, &config.main_traits),
        sub: only(active, SaleRule::Sub, &config.sub_traits),
        pair: only(active, SaleRule::Pair, &config.pair_traits),
        single: only(active, SaleRule::Single, &config.single_traits),
        single_include_same: config.single_include_same,
        keep_max_level: config.keep_max_level,
    };
    SalePreview {
        picked: inventory.iter().filter(|s| rules.picks(s)).collect(),
        locked: inventory.iter().filter(|s| s.locked).count(),
        equipped: inventory.iter().filter(|s| s.equipped && !s.locked).count(),
    }
}

fn render_sigil_sale(
    ui: &Ui,
    interactive: bool,
    config: &mut PluginsConfig,
    state: &mut SigilSaleState,
) {
    ui.text("因子出售");
    if !sigils::installed() {
        ui.text_colored(WARNING_COLOR, "当前游戏版本不支持");
        return;
    }
    state.refresh();
    let preview = preview(&state.inventory, &config.sigil_sale);
    let confirm_each = config.sigil_sale.confirm_each;
    let to_sell = state.to_sell(&preview.picked, confirm_each);
    ui.text(format!(
        "背包 {} 个，「{}」符合 {} 个",
        state.inventory.len(),
        config.sigil_sale.active_rule.name(),
        preview.picked.len()
    ));
    if confirm_each {
        ui.text(format!("逐个确认：已勾选 {} 个", to_sell.len()));
    }
    if interactive {
        let label = if state.open {
            "关闭筛选条件"
        } else {
            "设置筛选条件"
        };
        if ui.button(label) {
            state.open = !state.open;
            state.restore_tab = state.open;
        }
    }
    if !sigil_sale::installed() {
        ui.text_colored(WARNING_COLOR, "出售：当前游戏版本不支持");
        return;
    }
    let outcome = sigil_sale::outcome();
    if interactive && !outcome.running {
        match state.confirm {
            // A click sells at once; only a sale asked for on the gamepad waits for A.
            None => {
                let instances = || to_sell.iter().map(|sigil| sigil.instance).collect();
                ui.disabled(to_sell.is_empty(), || {
                    if ui.button("卖成金币") {
                        sigil_sale::sell(SaleKind::Rupies, instances());
                    }
                    ui.same_line();
                    if ui.button("换成奖券") {
                        sigil_sale::sell(SaleKind::Vouchers, instances());
                    }
                });
                if ui.is_item_hovered() {
                    ui.tooltip_text(
                        "点击后立即出售，无法撤销。直接按游戏的结算方式出售，不需要打开商店。\n锁定、装备中、用于装备方案的因子会跳过；金币或奖券到达持有上限时停止。",
                    );
                }
            }
            Some(kind) => {
                let what = match kind {
                    SaleKind::Rupies => "卖成金币",
                    SaleKind::Vouchers => "换成奖券",
                };
                ui.text_colored(
                    WARNING_COLOR,
                    format!(
                        "等待手柄确认{what}（{} 个）：A/× 确定，B/○ 取消",
                        to_sell.len()
                    ),
                );
            }
        }
    }
    if !interactive {
        state.confirm = None;
    }
    if let Some(kind) = outcome.kind {
        let unit = match kind {
            SaleKind::Rupies => "金币",
            SaleKind::Vouchers => "张奖券",
        };
        let text = if outcome.running {
            format!(
                "出售中：已卖出 {} 个，获得 {} {unit}",
                outcome.sold, outcome.gained
            )
        } else {
            format!("已卖出 {} 个，获得 {} {unit}", outcome.sold, outcome.gained)
        };
        ui.text_colored(ACTIVE_COLOR, text);
        if outcome.capped {
            ui.text_colored(WARNING_COLOR, format!("{unit}已达持有上限，剩下的没有出售"));
        }
    }
}

fn render_sigil_rules(ui: &Ui, config: &mut SigilSaleConfig, state: &mut SigilSaleState) {
    let display = ui.io().display_size;
    let default = [display[0] * 0.5 - 280.0, display[1] * 0.15];
    let mut open = state.open;
    ui.window("因子出售筛选###sigil_sale")
        .position(
            config.window_position.unwrap_or(default),
            hudhook::imgui::Condition::FirstUseEver,
        )
        .size([560.0, 620.0], hudhook::imgui::Condition::FirstUseEver)
        .opened(&mut open)
        .bg_alpha(0.95)
        .build(|| {
            config.window_position = Some(ui.window_pos());
            let summary = preview(&state.inventory, config);
            ui.text(format!(
                "背包 {} 个 · 「{}」符合 {} 个 · 已排除：锁定 {}、装备中 {}",
                state.inventory.len(),
                config.active_rule.name(),
                summary.picked.len(),
                summary.locked,
                summary.equipped
            ));
            ui.text_disabled(
                "只按当前选中的分类出售，其他分类的勾选会保留但不生效；锁定和装备中的因子永远不会被选中。",
            );
            ui.checkbox("排除最高等级（Lv15）的因子", &mut config.keep_max_level);
            ui.set_next_item_width(240.0);
            ui.input_text("搜索（支持拼音/首字母）", &mut state.search)
                .hint("技能名，预览页也可搜因子名：攻击 / gongji / gj")
                .build();

            if let Some(_bar) = ui.tab_bar("##sigil_rules") {
                // Reopened: start on the rule in use rather than the first tab.
                let restore = std::mem::take(&mut state.restore_tab);
                let active = config.active_rule;
                let rule_tab = |rule: SaleRule| {
                    let flags = if restore && active == rule {
                        TabItemFlags::SET_SELECTED
                    } else {
                        TabItemFlags::empty()
                    };
                    ui.tab_item_with_flags(rule.name(), None, flags)
                };
                let mut chosen = None;
                if let Some(_tab) = rule_tab(SaleRule::Main) {
                    chosen = Some(SaleRule::Main);
                    ui.text_disabled("主技能是所选之一的因子会被出售。");
                    render_trait_list(ui, config, state, SaleRule::Main);
                }
                if let Some(_tab) = rule_tab(SaleRule::Sub) {
                    chosen = Some(SaleRule::Sub);
                    ui.text_disabled("副技能是所选之一的因子会被出售。");
                    render_trait_list(ui, config, state, SaleRule::Sub);
                }
                if let Some(_tab) = rule_tab(SaleRule::Pair) {
                    chosen = Some(SaleRule::Pair);
                    ui.text_disabled(
                        "主技能和副技能都在所选范围内的因子会被出售；没有副技能的只看主技能。",
                    );
                    render_trait_list(ui, config, state, SaleRule::Pair);
                }
                if let Some(_tab) = rule_tab(SaleRule::Single) {
                    chosen = Some(SaleRule::Single);
                    ui.text_disabled("只有一个技能、且是所选之一的因子会被出售。");
                    ui.checkbox("包含主副词条相同的因子", &mut config.single_include_same);
                    if ui.is_item_hovered() {
                        ui.tooltip_text("例如「昏迷抗性 / 昏迷抗性」也按单词条处理。");
                    }
                    render_trait_list(ui, config, state, SaleRule::Single);
                }
                // The preview tab keeps the rule in use.
                if let Some(rule) = chosen.filter(|_| !restore) {
                    config.active_rule = rule;
                }
                if let Some(_tab) =
                    ui.tab_item(format!("预览 ({})###preview", summary.picked.len()))
                {
                    let picked: Vec<Sigil> = summary.picked.iter().map(|sigil| **sigil).collect();
                    render_sale_preview(ui, &picked, state, config);
                }
            }
        });
    state.open = open;
}

/// The traits that occur in the inventory for this rule, with how many sigils have them, each
/// with a checkbox.
fn render_trait_list(
    ui: &Ui,
    config: &mut SigilSaleConfig,
    state: &SigilSaleState,
    list: SaleRule,
) {
    let names = Names::get();
    let mut counts: HashMap<u32, usize> = HashMap::new();
    for sigil in &state.inventory {
        let single = sigil.single_trait(config.single_include_same);
        let traits: &[Option<u32>] = match list {
            SaleRule::Main => &[Some(sigil.main)],
            SaleRule::Sub => &[sigil.sub],
            SaleRule::Pair => &[Some(sigil.main), sigil.sub],
            SaleRule::Single => &[single],
        };
        // A trait twice on one sigil counts the sigil once.
        let mut seen = None;
        for id in traits.iter().flatten() {
            if seen != Some(*id) {
                *counts.entry(*id).or_default() += 1;
            }
            seen = Some(*id);
        }
    }
    let selected = match list {
        SaleRule::Main => &mut config.main_traits,
        SaleRule::Sub => &mut config.sub_traits,
        SaleRule::Pair => &mut config.pair_traits,
        SaleRule::Single => &mut config.single_traits,
    };
    // Chosen traits stay listed even when no sigil has them right now.
    for id in selected.iter() {
        counts.entry(*id).or_default();
    }
    let mut rows: Vec<(u32, String, usize)> = counts
        .into_iter()
        .map(|(id, count)| (id, names.trait_name(id), count))
        .filter(|(_, name, _)| Names::name_matches(name, &state.search))
        .collect();
    rows.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.1.cmp(&b.1)));

    ui.text(format!("已选 {} 项", selected.len()));
    ui.same_line();
    if ui.small_button("清空") {
        selected.clear();
    }
    ui.child_window("##trait_rows").build(|| {
        for (id, name, count) in rows {
            let mut on = selected.contains(&id);
            let icon = state.icon(id);
            trait_marker(ui, icon);
            if ui.is_item_hovered() {
                ui.tooltip_text(icon.unwrap_or("?"));
            }
            ui.same_line();
            if ui.checkbox(format!("{name} ({count})##{id:08x}"), &mut on) {
                if on {
                    selected.push(id);
                } else {
                    selected.retain(|chosen| *chosen != id);
                }
            }
        }
    });
}

/// Keys that move or toggle the preview cursor this frame.
fn keyboard_list_input(ui: &Ui) -> super::gamepad::ListInput {
    use hudhook::imgui::Key;
    let mut input = super::gamepad::ListInput::default();
    if ui.is_key_pressed(Key::UpArrow) {
        input.moved -= 1;
    }
    if ui.is_key_pressed(Key::DownArrow) {
        input.moved += 1;
    }
    if ui.is_key_pressed(Key::PageUp) {
        input.moved -= 10;
    }
    if ui.is_key_pressed(Key::PageDown) {
        input.moved += 10;
    }
    if ui.is_key_pressed_no_repeat(Key::Enter)
        || ui.is_key_pressed_no_repeat(Key::KeypadEnter)
        || ui.is_key_pressed_no_repeat(Key::Space)
    {
        input.toggle = true;
    }
    input
}

/// Whether a sigil matches the search box: its name or either trait's, by characters or pinyin.
fn sigil_matches(sigil: &Sigil, search: &str) -> bool {
    let names = Names::get();
    if search.trim().is_empty() {
        return true;
    }
    Names::name_matches(&names.sigil_name(sigil.id), search)
        || Names::name_matches(&names.trait_name(sigil.main), search)
        || sigil
            .sub
            .is_some_and(|sub| Names::name_matches(&names.trait_name(sub), search))
}

/// The preview: every picked sigil, narrowed to those matching the search box (only what is
/// shown; a sale without one-by-one confirmation still sells all picked).
fn render_sale_preview(
    ui: &Ui,
    all: &[Sigil],
    state: &mut SigilSaleState,
    config: &mut SigilSaleConfig,
) {
    let names = Names::get();
    // The preview may be driven by the gamepad: the game ignores the pads meanwhile.
    super::gamepad::block_game();
    let picked: Vec<Sigil> = all
        .iter()
        .filter(|sigil| sigil_matches(sigil, &state.search))
        .copied()
        .collect();
    let picked = picked.as_slice();
    ui.checkbox("逐个确认", &mut config.confirm_each);
    if ui.is_item_hovered() {
        ui.tooltip_text(
            "勾选后，只出售下面逐个勾上的因子。\n键盘：↑↓ 移动，PgUp/PgDn 翻页，回车或空格勾选。\n手柄：十字键或左摇杆 ↑↓ 移动，LB/RB 翻页，A/× 勾选。\n上方搜索框可按因子名或技能名筛选列表。",
        );
    }
    if picked.len() != all.len() {
        ui.same_line();
        ui.text_disabled(format!("显示 {} / {}", picked.len(), all.len()));
    }
    let confirm_each = config.confirm_each;
    // What □ / △ would sell: all picked, or the ticked ones of them.
    let to_sell: Vec<u32> = all
        .iter()
        .filter(|sigil| !confirm_each || state.ticked.contains(&sigil.instance))
        .map(|sigil| sigil.instance)
        .collect();
    if let Some(kind) = state.confirm {
        let what = match kind {
            SaleKind::Rupies => "卖成金币",
            SaleKind::Vouchers => "换成万事屋抽奖券",
        };
        ui.text_colored(
            WARNING_COLOR,
            format!(
                "确定把 {} 个因子{what}？无法撤销。手柄 A/× 确定，B/○ 取消。",
                to_sell.len()
            ),
        );
    } else {
        ui.text_disabled("手柄：□ 卖成金币，△ 换成奖券（按后再确认）");
    }
    if confirm_each {
        let ticked = all
            .iter()
            .filter(|sigil| state.ticked.contains(&sigil.instance))
            .count();
        ui.same_line();
        ui.text(format!("已勾选 {ticked} / {}", all.len()));
        // Both act on the rows shown.
        ui.same_line();
        if ui.small_button("全选") {
            state
                .ticked
                .extend(picked.iter().map(|sigil| sigil.instance));
        }
        ui.same_line();
        if ui.small_button("全不选") {
            for sigil in picked {
                state.ticked.remove(&sigil.instance);
            }
        }
    }
    state.cursor = state.cursor.min(picked.len().saturating_sub(1));

    let row_height = ui.frame_height_with_spacing();
    ui.child_window("##sale_preview").build(|| {
        if picked.is_empty() {
            ui.text_disabled("没有符合条件的因子。");
        }
        // Keyboard and gamepad drive the cursor while this list (not a text box) has focus.
        let focused = ui.is_window_focused_with_flags(
            hudhook::imgui::WindowFocusedFlags::ROOT_AND_CHILD_WINDOWS,
        ) && !ui.is_any_item_active();
        if focused {
            if !state.list_focused {
                state.gamepad.reset();
            }
            let keys = keyboard_list_input(ui);
            let pad = state.gamepad.list_input();
            if let Some(kind) = state.confirm {
                // A sale asked for by □ or △ waits: A confirms it, B drops it.
                if pad.toggle {
                    sigil_sale::sell(kind, to_sell.clone());
                    state.confirm = None;
                } else if pad.cancel {
                    state.confirm = None;
                }
            } else {
                if confirm_each && !picked.is_empty() {
                    let moved = keys.moved + pad.moved;
                    if moved != 0 {
                        let last = picked.len() as i64 - 1;
                        state.cursor = (state.cursor as i64 + moved as i64).clamp(0, last) as usize;
                        state.scroll_to_cursor = true;
                    }
                    if keys.toggle || pad.toggle {
                        let instance = picked[state.cursor].instance;
                        if !state.ticked.remove(&instance) {
                            state.ticked.insert(instance);
                        }
                    }
                }
                let idle = !sigil_sale::outcome().running && !to_sell.is_empty();
                if idle && pad.west {
                    state.confirm = Some(SaleKind::Rupies);
                } else if idle && pad.north {
                    state.confirm = Some(SaleKind::Vouchers);
                }
            }
        }
        state.list_focused = focused;
        if std::mem::take(&mut state.scroll_to_cursor) {
            let target = state.cursor as f32 * row_height;
            let view = ui.window_size()[1];
            let scroll = ui.scroll_y();
            if target < scroll {
                ui.set_scroll_y(target);
            } else if target + row_height > scroll + view {
                ui.set_scroll_y(target + row_height - view);
            }
        }

        // Only the rows in view are drawn: the list can hold thousands.
        let mut clipper = hudhook::imgui::ListClipper::new(picked.len() as i32)
            .items_height(row_height)
            .begin(ui);
        while clipper.step() {
            for index in clipper.display_start()..clipper.display_end() {
                let index = index as usize;
                let sigil = picked[index];
                if confirm_each {
                    if index == state.cursor {
                        let [x, y] = ui.cursor_screen_pos();
                        let width = ui.content_region_avail()[0];
                        ui.get_window_draw_list()
                            .add_rect(
                                [x - 2.0, y],
                                [x + width, y + ui.frame_height()],
                                CURSOR_ROW_COLOR,
                            )
                            .filled(true)
                            .rounding(3.0)
                            .build();
                    }
                    let mut on = state.ticked.contains(&sigil.instance);
                    if ui.checkbox(format!("##tick{:08x}", sigil.instance), &mut on) {
                        if on {
                            state.ticked.insert(sigil.instance);
                        } else {
                            state.ticked.remove(&sigil.instance);
                        }
                        state.cursor = index;
                    }
                    ui.same_line();
                }
                let trait_text = |id: u32, level: u32| {
                    trait_marker(ui, state.icon(id));
                    ui.same_line();
                    ui.align_text_to_frame_padding();
                    ui.text(format!("{} Lv{level}", names.trait_name(id)));
                };
                ui.align_text_to_frame_padding();
                ui.text(format!(
                    "{} Lv{}  ·",
                    names.sigil_name(sigil.id),
                    sigil.level
                ));
                ui.same_line();
                trait_text(sigil.main, sigil.main_level);
                if let Some(sub) = sigil.sub {
                    ui.same_line();
                    ui.text("/");
                    ui.same_line();
                    trait_text(sub, sigil.sub_level);
                }
            }
        }
    });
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
            "结算时自动选择「再次挑战」并跳过结算，刷完设定局数后自动结束结算。仅单人游玩时生效，联机时不动作。\n重新加载插件后保持原来的开关；游戏重启后默认关闭。",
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

fn render_assist_unlock(ui: &Ui, interactive: bool, config: &mut PluginsConfig) {
    ui.text("托管/辅助战斗");
    if !crate::hooks::assist_unlock::installed() {
        ui.text_colored(WARNING_COLOR, "当前游戏版本不支持");
        return;
    }
    if interactive {
        ui.checkbox("解除托管/辅助战斗限制", &mut config.unlock_assist);
        if ui.is_item_hovered() {
            ui.tooltip_text(
                "在禁止托管/辅助战斗的任务（如无尽挑战）中，也按你在设置里选的托管/辅助模式战斗。\n剧情任务不受影响；仅单人游玩时生效。\n在任务开始前打开；任务中打开后，在设置里切换一次托管/辅助模式即可生效。",
            );
        }
    } else if config.unlock_assist {
        ui.text_colored(ACTIVE_COLOR, "解除托管/辅助限制：开");
    } else {
        ui.text_disabled("解除托管/辅助限制：关");
    }
}

fn render_enhanced_ai(ui: &Ui, interactive: bool, config: &mut PluginsConfig) {
    ui.text("增强AI");
    if interactive {
        ui.checkbox("全自动时自动靠近敌人", &mut config.enhanced_ai);
        if ui.is_item_hovered() {
            ui.tooltip_text(
                "全自动战斗时，角色离目标太远（20 米以上），或站着发呆、闪避和攻击时原地不动又打不中，自动朝目标移动；\n靠近到这个角色平时打中敌人的距离（近战约 3 米，远程更远），或全自动开始攻击、闪避、打中敌人、贴到敌人身上时，再交还给全自动。\n被挡住时先从两侧绕行。\n连着手柄时推左摇杆，否则按 WASD；你自己推摇杆或按移动键时以你为准。",
            );
        }
    } else if config.enhanced_ai {
        ui.text_colored(ACTIVE_COLOR, "增强AI：开");
    } else {
        ui.text_disabled("增强AI：关");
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
            ui.tooltip_text(
                "任务地图里的宝箱出现后直接打开，不用走过去。单人和联机都生效，只打开自己的宝箱。",
            );
        }
    } else if config.open_treasure {
        ui.text_colored(ACTIVE_COLOR, "自动打开宝箱：开");
    } else {
        ui.text_disabled("自动打开宝箱：关");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trait_categories_come_from_icon_names() {
        assert_eq!(trait_category("01_00"), Some(TraitCategory::Basic));
        assert_eq!(trait_category("02_05"), Some(TraitCategory::Attack));
        assert_eq!(trait_category("03_18"), Some(TraitCategory::Defense));
        assert_eq!(trait_category("04_01"), Some(TraitCategory::Support));
        assert_eq!(trait_category("05_00"), Some(TraitCategory::Special));
        assert_eq!(trait_category("05_pl2900"), Some(TraitCategory::Character));
        assert_eq!(trait_category("9"), None);
    }
}
