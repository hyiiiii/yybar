//! 任务栏托盘（对应 Mac 菜单栏 `StatusItemController`）。
//!
//! - 默认合并模式（`TrayIconMode::Single`）：所有勾选了「任务栏」的账号合并为一个 yybar 图标（不显示额度数字；
//!   任一账号额度 `<20%` 或 `=0%` 时右下角叠加橙/红状态点），悬停显示合并后的账号摘要与今日花费，左键弹出全部账号额度。
//! - 分图标模式（`TrayIconMode::Separate`）：每个勾选了「任务栏」的账号各一个带剩余百分比的图标，顺序 Codex → Claude → Grok → Antigravity；
//!   勾了「任务栏」的其他账号排在同服务本机账号后面（只显示额度，不呼吸，和 Mac 一样）。
//!   一个都没勾时保留一个 yybar 图标，避免托盘完全消失。
//! - 左键：弹出额度浮窗（再点一次或点别处收起）。右键：立即刷新 / 打开统计 / 设置… / 退出 yybar。

use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;
use std::time::Instant;

use tauri::image::Image;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, Rect};

use yybar_core::storage::settings::{MenuBarWindow, TrayIconMode};
use yybar_core::usage::activity::ActivitySnapshot;
use yybar_core::{now_secs, tr, UsageApp};

use crate::app_state::{self, AppState};
use crate::tray_render;

const PLACEHOLDER: &str = "tray-yybar";
const BREATH_PERIOD: f32 = 1.6;

#[derive(Default)]
pub struct TrayState {
    /// 图标 id → 上次画的 (剩余整数, 呼吸相位档)，没变就不重画。
    drawn: Mutex<HashMap<String, (Option<i32>, u8)>>,
    tooltips: Mutex<HashMap<String, String>>,
    /// 最近一次点击的托盘图标位置（浮窗贴着它弹出）。
    pub anchor: Mutex<Option<Rect>>,
    ticker_running: Mutex<bool>,
    last_activity: Mutex<ActivitySnapshot>,
    started: Mutex<Option<Instant>>,
    language: Mutex<Option<bool>>,
}

fn tray_id(app: UsageApp) -> String {
    format!("tray-{}", app.key())
}

/// 其他账号的图标 id（账号 id 里有邮箱等字符，取个短哈希）。
fn other_tray_id(account_id: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in account_id.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("tray-other-{h:016x}")
}

/// 托盘上的一个图标：本机账号（name 为 None）或其他账号。
struct Entry {
    id: String,
    app: UsageApp,
    snapshot: Option<yybar_core::quota::QuotaSnapshot>,
    name: Option<String>,
}

fn build_menu(handle: &AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    let refresh = MenuItem::with_id(handle, "refresh", tr("Refresh now", "立即刷新"), true, None::<&str>)?;
    let stats = MenuItem::with_id(handle, "stats", tr("Open Statistics", "打开统计"), true, None::<&str>)?;
    let settings = MenuItem::with_id(handle, "settings", tr("Settings…", "设置…"), true, None::<&str>)?;
    let quit = MenuItem::with_id(handle, "quit", tr("Quit yybar", "退出 yybar"), true, None::<&str>)?;
    Menu::with_items(handle, &[&refresh, &stats, &settings, &PredefinedMenuItem::separator(handle)?, &quit])
}

fn on_menu(handle: &AppHandle, id: &str) {
    match id {
        "refresh" => {
            let h = handle.clone();
            tauri::async_runtime::spawn(async move { app_state::refresh_now(&h).await });
        }
        "stats" => crate::windows::open_main(handle, Some("overview")),
        "settings" => crate::windows::open_main(handle, Some("services")),
        "quit" => crate::quit(handle),
        _ => {}
    }
}

fn create_icon(handle: &AppHandle, id: &str, image: Image<'static>) {
    let Ok(menu) = build_menu(handle) else { return };
    let result = TrayIconBuilder::with_id(id)
        .icon(image)
        .tooltip("yybar")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| on_menu(app, event.id.as_ref()))
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, rect, .. } = event {
                let app = tray.app_handle();
                *app.state::<TrayState>().anchor.lock().unwrap() = Some(rect);
                crate::windows::toggle_popover(app);
            }
        })
        .build(handle);
    if let Err(e) = result {
        log::warn!("tray icon {id}: {e}");
    }
}

fn placeholder_image() -> Image<'static> {
    Image::from_bytes(include_bytes!("../icons/32x32.png")).expect("tray placeholder icon")
}

/// 合并模式图标：yybar 原图标；`alert_level` 为 1（`<20%`）叠橙点、2（`=0%`）叠红点、0 为纯原图标。
fn single_icon_image(alert_level: u8) -> Image<'static> {
    let base = placeholder_image();
    let dot = match alert_level {
        2 => Some([0xFF, 0x4D, 0x6D]),
        1 => Some([0xFF, 0x7A, 0x2F]),
        _ => None,
    };
    if dot.is_none() {
        return base;
    }
    let rgba = tray_render::overlay_status_dot(base.rgba(), base.width(), base.height(), dot);
    Image::new_owned(rgba, base.width(), base.height())
}

/// 合并模式下的告警等级：任一账号用完（`=0%`）返回 2（红），任一账号 `<20%` 返回 1（橙），其余返回 0。
fn single_alert_level(entries: &[Entry], choice: MenuBarWindow, now: i64) -> u8 {
    let mut level = 0u8;
    for entry in entries {
        let Some(s) = entry.snapshot.as_ref() else { continue };
        if s.is_exhausted(now) {
            return 2;
        }
        if let Some(rem) = headline(s, choice) {
            if rem <= 0.0 {
                return 2;
            }
            if rem < 20.0 {
                level = level.max(1);
            }
        }
    }
    level
}

/// 托盘上显示的那个数：Grok 取周期额度；其他按设置 5H / WK / 都显示（取剩余更少的那个）。
fn headline(snapshot: &yybar_core::quota::QuotaSnapshot, choice: MenuBarWindow) -> Option<f64> {
    if snapshot.app.has_single_period() {
        return snapshot.primary.as_ref().or(snapshot.weekly.as_ref()).map(|w| w.remaining_percent());
    }
    let five = snapshot.five_hour.as_ref().map(|w| w.remaining_percent());
    let week = snapshot.weekly.as_ref().map(|w| w.remaining_percent());
    match choice {
        MenuBarWindow::FiveHour => five.or(week),
        MenuBarWindow::Weekly => week.or(five),
        MenuBarWindow::Both => match (five, week) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        },
    }
}

fn tooltip(app: UsageApp, name: Option<&str>, snapshot: Option<&yybar_core::quota::QuotaSnapshot>, today_cost: Option<f64>) -> String {
    let mut lines = vec![match name {
        Some(n) => format!("{} · {n}", app.display_name()),
        None => app.display_name().to_string(),
    }];
    if let Some(s) = snapshot {
        let mut parts = Vec::new();
        if app.has_single_period() {
            if let Some(w) = s.primary.as_ref() {
                parts.push(format!("WK {:.0}%", w.remaining_percent()));
            }
        } else if let Some(pools) = &s.pools {
            for p in pools {
                let five = p.five_hour.as_ref().map(|w| format!("5H {:.0}%", w.remaining_percent()));
                let week = p.weekly.as_ref().map(|w| format!("WK {:.0}%", w.remaining_percent()));
                let v: Vec<String> = [five, week].into_iter().flatten().collect();
                if !v.is_empty() {
                    lines.push(format!("{} {}", p.label, v.join(" · ")));
                }
            }
        } else {
            if let Some(w) = s.five_hour.as_ref() {
                parts.push(format!("5H {:.0}%", w.remaining_percent()));
            }
            if let Some(w) = s.weekly.as_ref() {
                parts.push(format!("WK {:.0}%", w.remaining_percent()));
            }
        }
        if !parts.is_empty() {
            lines.push(parts.join(" · "));
        }
    } else {
        lines.push(tr("Waiting for data", "等待数据"));
    }
    if let Some(cost) = today_cost {
        lines.push(format!("{} ${cost:.2}", tr("Today", "今日")));
    }
    // Windows 托盘提示最多 127 个字符
    lines.join("\n").chars().take(127).collect()
}

/// 合并模式下单条账号的详细文本（账号少时优先用）。
fn merged_line_full(entry: &Entry, choice: MenuBarWindow) -> String {
    let label = match &entry.name {
        Some(n) => format!("{} · {n}", entry.app.display_name()),
        None => entry.app.display_name().to_string(),
    };
    let Some(s) = entry.snapshot.as_ref() else {
        return format!("{label}: {}", tr("Waiting", "等待数据"));
    };
    if entry.app.has_single_period() {
        if let Some(w) = s.primary.as_ref() {
            return format!("{label}: WK {:.0}%", w.remaining_percent());
        }
    } else if let Some(pools) = &s.pools {
        let parts: Vec<String> = pools
            .iter()
            .filter_map(|p| {
                let five = p.five_hour.as_ref().map(|w| w.remaining_percent());
                let week = p.weekly.as_ref().map(|w| w.remaining_percent());
                let pct = match choice {
                    MenuBarWindow::FiveHour => five.or(week),
                    MenuBarWindow::Weekly => week.or(five),
                    MenuBarWindow::Both => match (five, week) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        (a, b) => a.or(b),
                    },
                }?;
                Some(format!("{} {:.0}%", p.label, pct))
            })
            .collect();
        if !parts.is_empty() {
            return format!("{label}: {}", parts.join(" · "));
        }
    } else {
        let mut parts = Vec::new();
        if let Some(w) = s.five_hour.as_ref() {
            parts.push(format!("5H {:.0}%", w.remaining_percent()));
        }
        if let Some(w) = s.weekly.as_ref() {
            parts.push(format!("WK {:.0}%", w.remaining_percent()));
        }
        if !parts.is_empty() {
            return format!("{label}: {}", parts.join(" · "));
        }
    }
    format!("{label}: —")
}

/// 合并模式下单条账号的紧凑文本（超出 127 字符时自动降级）。
fn merged_line_compact(entry: &Entry, choice: MenuBarWindow) -> String {
    let label = match &entry.name {
        Some(n) => format!("{}·{n}", entry.app.display_name()),
        None => entry.app.display_name().to_string(),
    };
    match entry.snapshot.as_ref().and_then(|s| headline(s, choice)) {
        Some(pct) => format!("{label} {pct:.0}%"),
        None => format!("{label} —"),
    }
}

/// 合并托盘图标的悬停提示（不超过 Windows 127 字符限制，尽量按完整行展示）。
fn merged_tooltip(entries: &[Entry], choice: MenuBarWindow, today_total: Option<f64>) -> String {
    const LIMIT: usize = 127;
    if entries.is_empty() {
        return "yybar".to_string();
    }
    let footer = today_total.map(|c| format!("{} ${c:.2}", tr("Today", "今日")));

    let mut full: Vec<String> = entries.iter().map(|e| merged_line_full(e, choice)).collect();
    if let Some(f) = &footer {
        full.push(f.clone());
    }
    let joined = full.join("\n");
    if joined.chars().count() <= LIMIT {
        return joined;
    }

    let compact: Vec<String> = entries.iter().map(|e| merged_line_compact(e, choice)).collect();
    let mut compact_all = compact.clone();
    if let Some(f) = &footer {
        compact_all.push(f.clone());
    }
    let joined = compact_all.join("\n");
    if joined.chars().count() <= LIMIT {
        return joined;
    }

    let mut tail: Vec<String> = vec![tr(
        &format!("… {} accounts total", entries.len()),
        &format!("… 共 {} 个账号", entries.len()),
    )];
    if let Some(f) = footer {
        tail.push(f);
    }
    let tail_str = tail.join("\n");
    let tail_len = tail_str.chars().count();
    let mut out: Vec<String> = Vec::new();
    let mut used = 0usize;
    for line in compact {
        let add = line.chars().count() + 1;
        if used + add + tail_len <= LIMIT {
            used += add;
            out.push(line);
        } else {
            break;
        }
    }
    out.push(tail_str);
    out.join("\n").chars().take(LIMIT).collect()
}

/// 状态变了（额度、设置、使用中）时调用：增删图标、重画数字。可以在任何线程调用，实际重画放到主线程做。
///
/// 托盘图标的 set_icon / set_tooltip 在后台线程调用时会把活交给主线程并原地等它做完；以前后台线程
/// 拿着 drawn 锁这样等，主线程恰好也在重画（呼吸节拍每 100 毫秒一次）、在等同一把锁，两边互等，
/// 整个程序就卡死了（开着久了、CLI 用得多时容易碰上）。现在只在主线程重画，并且调用托盘接口时不拿锁。
pub fn update(handle: &AppHandle) {
    let h = handle.clone();
    // 已经在主线程时 run_on_main_thread 直接执行
    let _ = handle.run_on_main_thread(move || redraw(&h));
}

/// 重画托盘图标（只在主线程调用）。
fn redraw(handle: &AppHandle) {
    let tray = handle.state::<TrayState>();
    let state = handle.state::<AppState>();
    let (settings, entries) = {
        let g = state.inner.lock().unwrap();
        let mut entries: Vec<Entry> = Vec::new();
        for app in UsageApp::ALL {
            if g.settings.tray_shows(app) && g.local_shown(app) {
                entries.push(Entry { id: tray_id(app), app, snapshot: g.quota(app), name: None });
            }
            for other in g.shown_others(app, true) {
                entries.push(Entry { id: other_tray_id(&other.id), app, snapshot: g.other_quota(other), name: Some(other.display_name()) });
            }
        }
        (g.settings.clone(), entries)
    };
    // 语言变了：菜单文字要换，全部重建。
    let chinese = yybar_core::l10n::is_chinese();
    let rebuild: Vec<String> = {
        let mut lang = tray.language.lock().unwrap();
        let changed = lang.is_some_and(|l| l != chinese);
        *lang = Some(chinese);
        if changed {
            tray.tooltips.lock().unwrap().clear();
            tray.drawn.lock().unwrap().drain().map(|(id, _)| id).collect()
        } else {
            Vec::new()
        }
    };
    for id in rebuild {
        let _ = handle.remove_tray_by_id(&id);
    }

    let single = settings.tray_icon_mode == TrayIconMode::Single;
    let wanted: Vec<String> = if single || entries.is_empty() {
        vec![PLACEHOLDER.into()]
    } else {
        entries.iter().map(|e| e.id.clone()).collect()
    };
    // 删掉不要的
    let stale: Vec<String> = {
        let mut drawn = tray.drawn.lock().unwrap();
        let stale: Vec<String> = drawn.keys().filter(|k| !wanted.contains(k)).cloned().collect();
        let mut tips = tray.tooltips.lock().unwrap();
        for id in &stale {
            drawn.remove(id);
            tips.remove(id);
        }
        stale
    };
    for id in stale {
        let _ = handle.remove_tray_by_id(&id);
    }

    let now = now_secs();
    let today = today_costs(&state);
    if single || entries.is_empty() {
        let alert = if entries.is_empty() { 0 } else { single_alert_level(&entries, settings.menu_bar_window, now) };
        let key = (None, alert);
        let previous = tray.drawn.lock().unwrap().insert(PLACEHOLDER.into(), key);
        if previous != Some(key) {
            let image = single_icon_image(alert);
            if previous.is_some() {
                if let Some(t) = handle.tray_by_id(PLACEHOLDER) {
                    let _ = t.set_icon(Some(image));
                }
            } else {
                create_icon(handle, PLACEHOLDER, image);
            }
        }
        let total_cost = (!today.is_empty()).then(|| today.values().copied().sum());
        let tip = merged_tooltip(&entries, settings.menu_bar_window, total_cost);
        let tip_changed = tray.tooltips.lock().unwrap().insert(PLACEHOLDER.into(), tip.clone()).as_ref() != Some(&tip);
        if tip_changed {
            if let Some(t) = handle.tray_by_id(PLACEHOLDER) {
                let _ = t.set_tooltip(Some(&tip));
            }
        }
        if state.activity.needs_ticking() {
            ensure_ticker(handle);
        }
        return;
    }

    let activity = state.activity.snapshot();
    let elapsed = tray.started.lock().unwrap().get_or_insert_with(Instant::now).elapsed().as_secs_f32();
    let breath = (1.0 - (std::f32::consts::TAU * elapsed / BREATH_PERIOD).cos()) / 2.0;
    let mut breathing = false;
    for Entry { id, app, snapshot, name } in &entries {
        let id = id.clone();
        let remaining = snapshot.as_ref().and_then(|s| headline(s, settings.menu_bar_window));
        let exhausted = snapshot.as_ref().is_some_and(|s| s.is_exhausted(now));
        // 其他账号只显示额度，不跟着本机 CLI 呼吸
        let local = name.is_none();
        let phase = if local && settings.menu_bar_hold_color_while_waiting && activity.waiting.contains(app) {
            1.0
        } else if local && settings.menu_bar_breathe_when_active && activity.active.contains(app) && !exhausted {
            breathing = true;
            breath
        } else {
            0.0
        };
        let key = (remaining.map(|r| r.round() as i32), (phase * 12.0).round() as u8);
        // 先在锁里记下新状态、判断要不要重画，放开锁再调托盘接口
        let previous = tray.drawn.lock().unwrap().insert(id.clone(), key);
        if previous != Some(key) {
            let image = Image::new_owned(tray_render::render(*app, remaining, phase), tray_render::SIZE, tray_render::SIZE);
            if previous.is_some() {
                if let Some(t) = handle.tray_by_id(&id) {
                    let _ = t.set_icon(Some(image));
                }
            } else {
                create_icon(handle, &id, image);
            }
        }
        let tip = tooltip(*app, name.as_deref(), snapshot.as_ref(), if local { today.get(app).copied() } else { None });
        let tip_changed = tray.tooltips.lock().unwrap().insert(id.clone(), tip.clone()).as_ref() != Some(&tip);
        if tip_changed {
            if let Some(t) = handle.tray_by_id(&id) {
                let _ = t.set_tooltip(Some(&tip));
            }
        }
    }
    if breathing || state.activity.needs_ticking() {
        ensure_ticker(handle);
    }
}

/// 今日花费（只算有价格的部分；Grok 费用来自日志）。
fn today_costs(state: &AppState) -> HashMap<UsageApp, f64> {
    state.usage.lock().unwrap().costs_on(chrono::Local::now().date_naive())
}

/// 日志写入（监听线程）→ 立即重画，并在有活动时保持节拍。
pub fn activity_changed(handle: &AppHandle) {
    let h = handle.clone();
    let _ = handle.run_on_main_thread(move || {
        redraw(&h);
        publish_if_activity_changed(&h);
    });
}

fn publish_if_activity_changed(handle: &AppHandle) {
    let snap = handle.state::<AppState>().activity.snapshot();
    let tray = handle.state::<TrayState>();
    let mut last = tray.last_activity.lock().unwrap();
    if *last != snap {
        *last = snap;
        drop(last);
        app_state::publish(handle);
    }
}

/// 有服务在呼吸时每 100 毫秒重画一次；只需要等「使用中」过期时每秒检查一次；都没有就停。
fn ensure_ticker(handle: &AppHandle) {
    let tray = handle.state::<TrayState>();
    let mut running = tray.ticker_running.lock().unwrap();
    if *running {
        return;
    }
    *running = true;
    let h = handle.clone();
    tauri::async_runtime::spawn(async move {
        loop {
            let (breathing, needs) = {
                let state = h.state::<AppState>();
                let (settings, shown) = {
                    let g = state.inner.lock().unwrap();
                    let shown: BTreeSet<UsageApp> = UsageApp::ALL.into_iter().filter(|a| g.settings.tray_shows(*a) && g.local_shown(*a)).collect();
                    (g.settings.clone(), shown)
                };
                let snap = state.activity.snapshot();
                let breathing = settings.tray_icon_mode == TrayIconMode::Separate
                    && settings.menu_bar_breathe_when_active
                    && snap.active.iter().any(|a| shown.contains(a));
                (breathing, state.activity.needs_ticking())
            };
            if !breathing && !needs {
                let h2 = h.clone();
                let _ = h.run_on_main_thread(move || {
                    redraw(&h2);
                    publish_if_activity_changed(&h2);
                });
                *h.state::<TrayState>().ticker_running.lock().unwrap() = false;
                return;
            }
            let h2 = h.clone();
            let _ = h.run_on_main_thread(move || {
                redraw(&h2);
                publish_if_activity_changed(&h2);
            });
            tokio::time::sleep(std::time::Duration::from_millis(if breathing { 100 } else { 1000 })).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use yybar_core::quota::{QuotaSnapshot, QuotaWindow};

    fn snap(app: UsageApp, five_rem: f64, week_rem: f64) -> QuotaSnapshot {
        let mut s = QuotaSnapshot::empty(app, 0);
        s.five_hour = Some(QuotaWindow { used_percent: 100.0 - five_rem, resets_at: None, window_seconds: Some(18000) });
        s.weekly = Some(QuotaWindow { used_percent: 100.0 - week_rem, resets_at: None, window_seconds: Some(604800) });
        s
    }

    #[test]
    fn merged_tooltip_fits_limit_and_degrades_gracefully() {
        yybar_core::l10n::set_chinese(true);
        let two = vec![
            Entry { id: "a".into(), app: UsageApp::Codex, snapshot: Some(snap(UsageApp::Codex, 71.0, 87.0)), name: None },
            Entry { id: "b".into(), app: UsageApp::Claude, snapshot: Some(snap(UsageApp::Claude, 64.0, 90.0)), name: Some("work".into()) },
        ];
        let t2 = merged_tooltip(&two, MenuBarWindow::FiveHour, Some(2.47));
        assert!(t2.chars().count() <= 127);
        assert!(t2.contains("Codex: 5H 71% · WK 87%"));
        assert!(t2.contains("Claude Code · work: 5H 64% · WK 90%"));
        assert!(t2.ends_with("今日 $2.47"));

        let many: Vec<Entry> = (0..10)
            .map(|i| Entry {
                id: format!("id-{i}"),
                app: UsageApp::Codex,
                snapshot: Some(snap(UsageApp::Codex, 50.0, 80.0)),
                name: Some(format!("account-{i}")),
            })
            .collect();
        let tm = merged_tooltip(&many, MenuBarWindow::FiveHour, Some(12.34));
        assert!(tm.chars().count() <= 127);
        assert!(tm.contains("共 10 个账号"));
        assert!(tm.ends_with("今日 $12.34"));
    }

    #[test]
    fn single_alert_levels() {
        let ok = vec![Entry { id: "a".into(), app: UsageApp::Codex, snapshot: Some(snap(UsageApp::Codex, 50.0, 80.0)), name: None }];
        assert_eq!(single_alert_level(&ok, MenuBarWindow::FiveHour, 0), 0);
        let low = vec![Entry { id: "a".into(), app: UsageApp::Codex, snapshot: Some(snap(UsageApp::Codex, 15.0, 80.0)), name: None }];
        assert_eq!(single_alert_level(&low, MenuBarWindow::FiveHour, 0), 1);
        let zero = vec![Entry { id: "a".into(), app: UsageApp::Codex, snapshot: Some(snap(UsageApp::Codex, 0.0, 80.0)), name: None }];
        assert_eq!(single_alert_level(&zero, MenuBarWindow::FiveHour, 0), 2);
    }
}
