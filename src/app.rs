//! egui 界面：Tab 页（网卡管理 / 路由与脚本 / 性能监控 / 天气 / 系统监控）+ 操作日志区。
//! - 网卡管理：表格（状态/IP/掩码/启停按钮）
//! - 路由与脚本：选用用户维护的脚本来执行「路由刷新」；脚本通过添加/删除维护
//! - 性能监控：各网卡实时上下行速率、累计流量与错误包、近 60 秒速率曲线
//! - 天气：当前天气 + 未来 3 天预报（wttr.in，可自动定位或输入城市）
//! - 系统监控：CPU/内存/磁盘占用、负载、运行时长、进程数
//! - 底部：全局操作日志

use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use eframe::egui;

use crate::log::{AppLogs, Sev};
use crate::net::{list_adapters, physical_adapters, NetAdapter};
use crate::netctl::{self, Op};
use crate::perf::{fmt_bytes, fmt_rate, PerfMonitor, HISTORY_LEN};
use crate::scripts::{self, ScriptItem};
use crate::sysmon::{self, SysSnapshot};
use crate::theme::{self, GREEN, ORANGE, RED, TEXT_MAIN, TEXT_SUB, UP_BLUE};
use crate::weather::{self, WeatherReport};

#[derive(PartialEq, Clone, Copy)]
enum AppTab {
    Net,
    Route,
    Perf,
    Weather,
    Sys,
}

/// 一次待确认的操作。
enum ConfirmReq {
    /// 网卡启停
    Toggle { name: String, op: Op, multi: bool },
    /// 删除脚本
    DeleteScript { name: String },
}

/// 「添加脚本」弹窗表单。
struct AddScriptDlg {
    name: String,
    content: String,
    needs_root: bool,
}

/// 天气 Tab 状态：请求在后台线程执行，结果经 channel 回传。
struct WeatherState {
    /// 城市输入（空 = 按出口 IP 自动定位）
    city: String,
    report: Option<WeatherReport>,
    error: Option<String>,
    loading: bool,
    rx: Option<Receiver<Result<WeatherReport, String>>>,
    updated: Option<Instant>,
}

impl Default for WeatherState {
    fn default() -> Self {
        Self {
            city: String::new(),
            report: None,
            error: None,
            loading: false,
            rx: None,
            updated: None,
        }
    }
}

/// 系统监控 Tab 状态：每 2 秒后台采样一次。
struct SysState {
    snap: Option<SysSnapshot>,
    error: Option<String>,
    loading: bool,
    rx: Option<Receiver<Result<SysSnapshot, String>>>,
    last: Option<Instant>,
}

impl Default for SysState {
    fn default() -> Self {
        Self {
            snap: None,
            error: None,
            loading: false,
            rx: None,
            last: None,
        }
    }
}

pub struct NetApp {
    adapters: Vec<NetAdapter>,
    show_all: bool,
    logs: AppLogs,
    last_refresh: Instant,
    confirm: Option<ConfirmReq>,
    tab: AppTab,
    scripts: Vec<ScriptItem>,
    /// 路由刷新下拉选中的脚本名（None = 未选中/无脚本）
    selected_script: Option<String>,
    add_script: Option<AddScriptDlg>,
    /// 查看脚本弹窗（脚本名, 内容）
    view_script: Option<(String, String)>,
    /// 性能监控：速率为零表示尚未完成第二次采样。
    perf: PerfMonitor,
    /// 性能监控曲线选中的接口名。
    perf_selected: Option<String>,
    /// 天气 Tab 状态。
    weather: WeatherState,
    /// 系统监控 Tab 状态。
    sys: SysState,
}

impl Default for NetApp {
    fn default() -> Self {
        Self {
            adapters: Vec::new(),
            show_all: false,
            logs: AppLogs::default(),
            last_refresh: Instant::now() - Duration::from_secs(10),
            confirm: None,
            tab: AppTab::Net,
            scripts: Vec::new(),
            selected_script: None,
            add_script: None,
            view_script: None,
            perf: PerfMonitor::new(),
            perf_selected: None,
            weather: WeatherState::default(),
            sys: SysState::default(),
        }
    }
}

impl NetApp {
    pub fn new() -> Self {
        let mut app = Self::default();
        app.refresh();
        app.load_scripts();
        app
    }

    pub fn new_with_logs(logs: AppLogs) -> Self {
        let mut app = Self::new();
        app.logs = logs;
        app
    }

    fn refresh(&mut self) {
        let all = list_adapters();
        self.adapters = all;
        self.last_refresh = Instant::now();
    }

    fn load_scripts(&mut self) {
        self.scripts = scripts::list_scripts();
        // 选中项失效则重置
        if let Some(sel) = &self.selected_script {
            if !self.scripts.iter().any(|s| &s.name == sel) {
                self.selected_script = None;
            }
        }
        if self.selected_script.is_none() {
            self.selected_script = self.scripts.first().map(|s| s.name.clone());
        }
    }

    /// 请求一次网卡启停（二次确认）。
    fn request_toggle(&mut self, name: &str, op: Op) {
        if self.confirm.is_none() {
            self.confirm = Some(ConfirmReq::Toggle {
                name: name.to_string(),
                op,
                multi: false,
            });
        }
    }

    /// 请求一次批量启停（二次确认）。
    fn request_toggle_all(&mut self, op: Op) {
        if self.confirm.is_none() {
            self.confirm = Some(ConfirmReq::Toggle {
                name: String::new(),
                op,
                multi: true,
            });
        }
    }

    /// 请求删除脚本（二次确认）。
    fn request_delete_script(&mut self, name: &str) {
        if self.confirm.is_none() {
            self.confirm = Some(ConfirmReq::DeleteScript {
                name: name.to_string(),
            });
        }
    }

    /// 真正执行单个接口启停。
    fn do_toggle(&mut self, name: &str, op: Op) {
        self.logs.push(Sev::Info, format!("{} {}…", op.action_label(), name));
        match netctl::set_interface(name, op) {
            Ok(desc) => self.success(desc),
            Err(e) => self.failure(e),
        }
        self.refresh();
    }

    /// 真正执行批量启停。
    fn do_toggle_all(&mut self, op: Op) {
        let targets: Vec<String> = self
            .shown_adapters()
            .iter()
            .map(|a| a.name.clone())
            .collect();
        let n = targets.len();
        for name in &targets {
            let _ = netctl::set_interface(name, op);
        }
        self.logs.push(
            Sev::Info,
            format!("已对 {} 个接口执行{}", n, op.action_label()),
        );
        self.refresh();
    }

    /// 真正执行删除脚本。
    fn do_delete_script(&mut self, name: &str) {
        match scripts::delete_script(name) {
            Ok(desc) => self.success(desc),
            Err(e) => self.failure(e),
        }
        self.load_scripts();
    }

    /// 运行指定脚本（由名称查找）。
    fn run_script_by_name(&mut self, name: &str) {
        let Some(item) = self.scripts.iter().find(|s| s.name == name).cloned() else {
            self.failure(format!("脚本 {} 不存在（已删除？）", name));
            self.load_scripts();
            return;
        };
        self.logs.push(Sev::Info, format!("执行脚本 {}…", item.name));
        match scripts::run_script(&item) {
            Ok(desc) => self.success(desc),
            Err(e) => self.failure(e),
        }
        // 脚本可能修改了路由/网络状态，刷新网卡列表
        self.refresh();
    }

    /// 「路由刷新」：运行当前下拉选中的脚本。
    fn route_refresh(&mut self) {
        let name = self.selected_script.clone();
        match name {
            Some(n) => self.run_script_by_name(&n),
            None => {
                self.logs
                    .push(Sev::Warn, "没有可用的脚本，请先在「脚本管理」中添加。".to_string());
            }
        }
    }

    /// 打开「添加脚本」弹窗（带模板预填）。
    fn open_add_script(&mut self) {
        if self.add_script.is_none() {
            self.add_script = Some(AddScriptDlg {
                name: String::new(),
                content: "# 路由刷新脚本模板 —— 请按需编辑（每行一条命令）\n# 常用示例（去掉 # 启用）：\n#   /usr/sbin/dscacheutil -flushcache          # 刷新 DNS 缓存（需 root）\n#   /usr/bin/killall -HUP mDNSResponder        # 刷新 mDNS（需 root）\n#   /sbin/route -n flush                       # 清空路由表（危险，需 root）\necho \"路由刷新脚本已执行\"\n".to_string(),
                needs_root: false,
            });
        }
    }

    fn success(&mut self, msg: String) {
        self.logs.push(Sev::Info, msg);
    }

    fn failure(&mut self, msg: String) {
        self.logs.push(Sev::Error, msg);
    }

    fn shown_adapters(&self) -> Vec<NetAdapter> {
        if self.show_all {
            self.adapters.clone()
        } else {
            physical_adapters(&self.adapters)
        }
    }

    /// 渲染待确认弹窗；返回 true 表示已处理完毕（用户点了确认或取消）。
    fn show_confirm_window(&mut self, ctx: &egui::Context) -> bool {
        let Some(req) = self.confirm.as_ref() else {
            return false;
        };
        let mut decided: Option<bool> = None;
        egui::Window::new("确认操作")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| match req {
                ConfirmReq::Toggle { name, op, multi } => {
                    ui.label(if *multi {
                        format!(
                            "确定要对当前显示的全部接口执行「{}」吗？",
                            op.action_label()
                        )
                    } else {
                        format!("确定要「{}」接口 {} 吗？", op.action_label(), name)
                    });
                    if *op == Op::Stop {
                        ui.colored_label(RED, "警告：关闭将断开该接口的网络连接。");
                    }
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.add(theme::plain_button("取消")).clicked() {
                            decided = Some(false);
                        }
                        if *op == Op::Stop {
                            if ui.add(theme::danger_button("确认")).clicked() {
                                decided = Some(true);
                            }
                        } else if ui.add(theme::primary_button("确认")).clicked() {
                            decided = Some(true);
                        }
                    });
                }
                ConfirmReq::DeleteScript { name } => {
                    ui.label(format!("确定要删除脚本 {} 吗？", name));
                    ui.colored_label(RED, "删除后不可恢复。");
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.add(theme::plain_button("取消")).clicked() {
                            decided = Some(false);
                        }
                        if ui.add(theme::danger_button("删除")).clicked() {
                            decided = Some(true);
                        }
                    });
                }
            });

        if let Some(ok) = decided {
            let req = self.confirm.take().unwrap();
            if ok {
                match req {
                    ConfirmReq::Toggle { name, op, multi } => {
                        if multi {
                            self.do_toggle_all(op);
                        } else {
                            self.do_toggle(&name, op);
                        }
                    }
                    ConfirmReq::DeleteScript { name } => self.do_delete_script(&name),
                }
            } else {
                let label = match &req {
                    ConfirmReq::Toggle { op, .. } => op.action_label().to_string(),
                    ConfirmReq::DeleteScript { name } => format!("删除脚本 {}", name),
                };
                self.logs.push(Sev::Info, format!("已取消{}操作", label));
            }
            return true;
        }
        false
    }

    fn show_add_script_window(&mut self, ctx: &egui::Context) {
        let Some(dlg) = self.add_script.as_mut() else {
            return;
        };
        let mut save: Option<bool> = None;
        let name_valid = !dlg.name.trim().is_empty() && !dlg.content.trim().is_empty();
        egui::Window::new("添加脚本")
            .collapsible(false)
            .resizable(false)
            .default_width(520.0)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label("脚本名：");
                    ui.add(egui::TextEdit::singleline(&mut dlg.name).desired_width(200.0));
                    ui.label(format!(".{}", if cfg!(target_os = "windows") { "bat" } else { "sh" }));
                });
                ui.add_space(4.0);
                ui.label("脚本内容（执行时以 sh 运行）：");
                egui::ScrollArea::vertical()
                    .max_height(200.0)
                    .show(ui, |ui| {
                        ui.add(
                            egui::TextEdit::multiline(&mut dlg.content)
                                .desired_rows(9)
                                .code_editor()
                                .desired_width(f32::INFINITY),
                        );
                    });
                ui.checkbox(&mut dlg.needs_root, "需要管理员权限（root）执行");
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.add(theme::plain_button("取消")).clicked() {
                        save = Some(false);
                    }
                    if ui
                        .add_enabled(name_valid, theme::primary_button("保存"))
                        .clicked()
                    {
                        save = Some(true);
                    }
                });
            });

        if let Some(ok) = save {
            let dlg = self.add_script.take().unwrap();
            if ok {
                match scripts::add_script(&dlg.name, &dlg.content, dlg.needs_root) {
                    Ok(desc) => self.success(desc),
                    Err(e) => self.failure(e),
                }
            } else {
                self.logs.push(Sev::Info, "已取消添加脚本".to_string());
            }
            self.load_scripts();
        }
    }

    fn show_view_script_window(&mut self, ctx: &egui::Context) {
        let Some((name, content)) = self.view_script.clone() else {
            return;
        };
        let mut close = false;
        egui::Window::new(format!("查看脚本 {}", name))
            .collapsible(false)
            .resizable(false)
            .default_width(520.0)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .max_height(280.0)
                    .show(ui, |ui| {
                        ui.add(
                            egui::TextEdit::multiline(&mut content.as_str())
                                .code_editor()
                                .desired_rows(12)
                                .interactive(false),
                        );
                    });
                ui.add_space(6.0);
                if ui.add(theme::plain_button("关闭")).clicked() {
                    close = true;
                }
            });
        if close {
            self.view_script = None;
        }
    }

    /// 网卡管理 Tab。
    fn ui_net(&mut self, ui: &mut egui::Ui) {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            if ui.add(theme::primary_button("刷新")).clicked() {
                self.refresh();
                self.logs.push(Sev::Info, "手动刷新网卡列表".to_string());
            }
            ui.separator();
            ui.checkbox(&mut self.show_all, "显示全部接口（含虚拟）");
            ui.separator();
            if self.show_all {
                if ui.add(theme::green_button("启动全部(显示中)")).clicked() {
                    self.request_toggle_all(Op::Start);
                }
                if ui.add(theme::danger_button("关闭全部(显示中)")).clicked() {
                    self.request_toggle_all(Op::Stop);
                }
            }
        });
        ui.add_space(4.0);

        let shown = self.shown_adapters();
        egui::ScrollArea::both()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                egui::Grid::new("adapters")
                    .striped(true)
                    .min_col_width(60.0)
                    .spacing([12.0, 6.0])
                    .show(ui, |ui| {
                        ui.strong("名称");
                        ui.strong("类型");
                        ui.strong("友好名");
                        ui.strong("状态");
                        ui.strong("IPv4");
                        ui.strong("子网掩码");
                        ui.strong("操作");
                        ui.end_row();

                        for a in &shown {
                            ui.monospace(&a.name);
                            if a.is_physical {
                                ui.label("物理");
                            } else {
                                ui.colored_label(TEXT_SUB, "虚拟");
                            }
                            ui.label(&a.friendly);

                            let (label, color) = match a.status_label() {
                                "已连接" => ("已连接", GREEN),
                                "up" => ("up", UP_BLUE),
                                _ => ("down", RED),
                            };
                            ui.colored_label(color, label);

                            match a.ipv4 {
                                Some(ip) => ui.monospace(ip.to_string()),
                                None => ui.colored_label(TEXT_SUB, "-"),
                            };
                            match a.netmask_v4 {
                                Some(m) => ui.monospace(m.to_string()),
                                None => ui.colored_label(TEXT_SUB, "-"),
                            };

                            let name = a.name.clone();
                            ui.horizontal(|ui| {
                                if ui
                                    .add_enabled(a.is_physical, theme::green_button("启动"))
                                    .clicked()
                                {
                                    let n = name.clone();
                                    self.request_toggle(&n, Op::Start);
                                }
                                if ui
                                    .add_enabled(a.is_physical, theme::danger_button("关闭"))
                                    .clicked()
                                {
                                    let n = name.clone();
                                    self.request_toggle(&n, Op::Stop);
                                }
                            });
                            ui.end_row();
                        }
                    });
            });
        ui.add_space(4.0);
    }

    /// 路由与脚本 Tab。
    fn ui_route(&mut self, ui: &mut egui::Ui) {
        ui.add_space(4.0);

        // —— 路由刷新区 ——
        ui.strong("路由刷新");
        ui.label("通过执行下方选中的管理脚本来刷新路由/网络状态；脚本可继续在下方维护。");
        ui.add_space(4.0);

        let mut sel = self.selected_script.clone();
        let ready = !self.scripts.is_empty() && sel.is_some();
        ui.horizontal(|ui| {
            egui::ComboBox::from_id_salt("route_script")
                .width(260.0)
                .selected_text(sel.clone().unwrap_or_else(|| "选择脚本…".to_string()))
                .show_ui(ui, |ui| {
                    for s in &self.scripts {
                        ui.selectable_value(&mut sel, Some(s.name.clone()), &s.name);
                    }
                });
            // 注意：先完成下拉交互，再借 self 执行。
            if ui
                .add_enabled(ready, theme::primary_button("刷新路由"))
                .clicked()
            {
                self.logs.push(Sev::Info, "触发路由刷新".to_string());
                self.route_refresh();
            }
        });
        if !ready {
            ui.colored_label(ORANGE, "暂无可执行脚本，请先在下方「脚本管理」中添加。");
        }
        self.selected_script = sel;

        ui.add_space(8.0);
        ui.separator();

        // —— 脚本管理区 ——
        ui.horizontal(|ui| {
            ui.strong("脚本管理");
            ui.add_space(8.0);
            if ui.add(theme::primary_button("添加脚本")).clicked() {
                self.open_add_script();
            }
        });
        ui.add_space(4.0);

        if self.scripts.is_empty() {
            ui.colored_label(TEXT_SUB, "（暂无脚本）");
        } else {
            // 克隆副本再迭代：渲染期间需要 &mut self（运行/删除），避免与 self.scripts 借用冲突。
            let items = self.scripts.clone();
            egui::Grid::new("scripts")
                .striped(true)
                .min_col_width(60.0)
                .spacing([12.0, 6.0])
                .show(ui, |ui| {
                    ui.strong("名称");
                    ui.strong("需要 root");
                    ui.strong("路径");
                    ui.strong("操作");
                    ui.end_row();

                    for s in &items {
                        ui.monospace(&s.name);
                        if s.needs_root {
                            ui.colored_label(ORANGE, "是");
                        } else {
                            ui.colored_label(TEXT_SUB, "否");
                        }
                        ui.monospace(s.path.display().to_string());

                        let name = s.name.clone();
                        ui.horizontal(|ui| {
                            if ui.add(theme::plain_button("查看")).clicked() {
                                let content = scripts::script_content(s);
                                self.view_script = Some((name.clone(), content));
                            }
                            if ui.add(theme::primary_button("运行")).clicked() {
                                let n = name.clone();
                                self.run_script_by_name(&n);
                            }
                            if ui.add(theme::danger_button("删除")).clicked() {
                                let n = name.clone();
                                self.request_delete_script(&n);
                            }
                        });
                        ui.end_row();
                    }
                });
        }
        ui.add_space(4.0);
    }

    /// 性能监控 Tab：系统整体速率 + 各网卡速率/累计/错误 + 选中网卡 60 秒速率曲线。
    fn ui_perf(&mut self, ui: &mut egui::Ui) {
        ui.add_space(4.0);

        // 采样节拍由 update() 驱动，这里只消费结果。
        let shown = physical_adapters(&self.adapters);
        if self.perf_selected.is_none() {
            self.perf_selected = shown.first().map(|a| a.name.clone());
        }

        let total = self.perf.total_rate();
        ui.horizontal(|ui| {
            ui.strong("系统整体");
            ui.colored_label(UP_BLUE, format!("↓ {}", fmt_rate(total.rx_bps)));
            ui.colored_label(ORANGE, format!("↑ {}", fmt_rate(total.tx_bps)));
        });
        ui.colored_label(
            TEXT_SUB,
            "每秒采样一次（仅物理网卡）；速率由系统累计计数按时间差分得出。",
        );
        ui.add_space(6.0);

        egui::ScrollArea::vertical()
            .max_height(240.0)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                egui::Grid::new("perf")
                    .striped(true)
                    .min_col_width(60.0)
                    .spacing([12.0, 6.0])
                    .show(ui, |ui| {
                        ui.strong("名称");
                        ui.strong("友好名");
                        ui.strong("下行速率");
                        ui.strong("上行速率");
                        ui.strong("接收累计");
                        ui.strong("发送累计");
                        ui.strong("错误包");
                        ui.end_row();

                        for a in &shown {
                            let r = self.perf.rate(&a.name);
                            let t = self.perf.totals(&a.name);
                            let selected = self.perf_selected.as_deref() == Some(a.name.as_str());
                            if ui
                                .selectable_label(selected, egui::RichText::new(&a.name).monospace())
                                .on_hover_text("点击查看该接口速率曲线")
                                .clicked()
                            {
                                self.perf_selected = Some(a.name.clone());
                            }
                            ui.label(&a.friendly);
                            ui.colored_label(UP_BLUE, fmt_rate(r.rx_bps));
                            ui.colored_label(ORANGE, fmt_rate(r.tx_bps));
                            ui.monospace(fmt_bytes(t.rx_bytes));
                            ui.monospace(fmt_bytes(t.tx_bytes));
                            let errs = t.errors();
                            if errs > 0 {
                                ui.colored_label(RED, errs.to_string());
                            } else {
                                ui.colored_label(TEXT_SUB, "0");
                            }
                            ui.end_row();
                        }
                    });
            });

        if shown.is_empty() {
            ui.colored_label(ORANGE, "未发现物理网卡，无法监控。");
            return;
        }

        let Some(name) = self.perf_selected.clone() else {
            return;
        };
        ui.add_space(8.0);
        ui.separator();
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.strong(format!("速率曲线 · {}（最近 60 秒）", name));
            ui.colored_label(UP_BLUE, "— 下行");
            ui.colored_label(ORANGE, "— 上行");
        });
        self.draw_sparkline(ui, &name);
    }

    /// 绘制指定接口最近 60 秒的上下行速率曲线（自绘，避免引入绘图库）。
    fn draw_sparkline(&self, ui: &mut egui::Ui, name: &str) {
        let (resp, painter) =
            ui.allocate_painter(egui::vec2(ui.available_width(), 140.0), egui::Sense::hover());
        let rect = resp.rect;
        painter.rect_filled(rect, 6.0, theme::BG_CARD);
        painter.rect_stroke(rect, 6.0, egui::Stroke::new(1.0_f32, theme::BORDER));

        let history = match self.perf.history(name) {
            Some(h) if !h.is_empty() => h,
            _ => {
                painter.text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "等待采样…（首个 1 秒后出现）",
                    egui::FontId::proportional(12.0),
                    TEXT_SUB,
                );
                return;
            }
        };

        let max = history
            .iter()
            .map(|(rx, tx)| rx.max(*tx))
            .fold(1.0_f64, f64::max);

        // 1/4、1/2、3/4 高度水平参考线。
        let grid = egui::Stroke::new(1.0_f32, theme::BORDER);
        for i in 1..4 {
            let y = rect.top() + rect.height() * i as f32 / 4.0;
            painter.line_segment(
                [egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)],
                grid,
            );
        }

        let plot = rect.shrink(6.0);
        let x_of = |i: usize| -> f32 {
            plot.left() + plot.width() * i as f32 / (HISTORY_LEN - 1) as f32
        };
        let y_of = |v: f64| -> f32 {
            plot.bottom() - (v / max).clamp(0.0, 1.0) as f32 * plot.height()
        };
        let down: Vec<egui::Pos2> = history
            .iter()
            .enumerate()
            .map(|(i, (rx, _))| egui::pos2(x_of(i), y_of(*rx)))
            .collect();
        let up: Vec<egui::Pos2> = history
            .iter()
            .enumerate()
            .map(|(i, (_, tx))| egui::pos2(x_of(i), y_of(*tx)))
            .collect();
        if down.len() >= 2 {
            painter.add(egui::Shape::line(down, egui::Stroke::new(1.5_f32, UP_BLUE)));
            painter.add(egui::Shape::line(up, egui::Stroke::new(1.5_f32, ORANGE)));
        }

        painter.text(
            egui::pos2(plot.left(), plot.top()),
            egui::Align2::LEFT_TOP,
            format!("峰值 {}", fmt_rate(max)),
            egui::FontId::proportional(11.0),
            TEXT_SUB,
        );
    }

    /// 触发一次天气拉取（后台线程 + channel，避免阻塞 UI）。
    fn fetch_weather(&mut self) {
        if self.weather.loading {
            return;
        }
        let city = self.weather.city.trim().to_string();
        let city_for_fetch = city.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(weather::fetch(&city_for_fetch));
        });
        self.weather.rx = Some(rx);
        self.weather.loading = true;
        self.weather.error = None;
        self.logs.push(
            Sev::Info,
            format!(
                "拉取天气（{}）…",
                if city.is_empty() { "自动定位" } else { &city }
            ),
        );
    }

    /// 轮询天气请求结果（每帧调用，完成后写回状态）。
    fn poll_weather(&mut self) {
        let Some(rx) = self.weather.rx.take() else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(rep)) => {
                self.logs.push(
                    Sev::Info,
                    format!(
                        "天气已更新：{} {}°C {}",
                        rep.location, rep.current.temp_c, rep.current.desc
                    ),
                );
                self.weather.report = Some(rep);
                self.weather.error = None;
                self.weather.updated = Some(Instant::now());
                self.weather.loading = false;
            }
            Ok(Err(e)) => {
                self.logs.push(Sev::Error, format!("天气获取失败：{}", e));
                self.weather.error = Some(e);
                self.weather.loading = false;
            }
            Err(TryRecvError::Empty) => {
                self.weather.rx = Some(rx);
            }
            Err(TryRecvError::Disconnected) => {
                self.weather.error = Some("天气请求线程异常退出".to_string());
                self.weather.loading = false;
            }
        }
    }

    /// 天气 Tab：城市输入 + 当前天气 + 未来 3 天预报。
    fn ui_weather(&mut self, ui: &mut egui::Ui) {
        ui.add_space(4.0);

        // 首次进入自动拉取一次。
        if self.weather.updated.is_none() && !self.weather.loading && self.weather.rx.is_none() {
            self.fetch_weather();
        }

        ui.horizontal(|ui| {
            ui.label("城市：");
            let resp = ui.add(
                egui::TextEdit::singleline(&mut self.weather.city)
                    .hint_text("留空 = 自动定位")
                    .desired_width(160.0),
            );
            if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                self.fetch_weather();
            }
            let btn = if self.weather.loading { "加载中…" } else { "刷新" };
            if ui
                .add_enabled(!self.weather.loading, theme::primary_button(btn))
                .clicked()
            {
                self.fetch_weather();
            }
            if let Some(t) = self.weather.updated {
                ui.colored_label(TEXT_SUB, format!("更新于 {} 秒前", t.elapsed().as_secs()));
            }
        });
        ui.add_space(6.0);

        if self.weather.loading {
            ui.colored_label(TEXT_SUB, "正在从 wttr.in 获取天气…");
        }
        if let Some(err) = &self.weather.error {
            ui.colored_label(RED, err);
        }

        let Some(rep) = self.weather.report.as_ref() else {
            ui.colored_label(TEXT_SUB, "（暂无天气数据，点击「刷新」获取）");
            return;
        };

        // —— 当前天气 ——
        ui.horizontal(|ui| {
            ui.heading(format!("{}°C", rep.current.temp_c));
            ui.add_space(8.0);
            ui.vertical(|ui| {
                ui.strong(&rep.current.desc);
                ui.colored_label(
                    TEXT_SUB,
                    format!("{} · 观测时间 {}", rep.location, rep.current.observed),
                );
                ui.label(format!(
                    "体感 {}°C ｜ 湿度 {}% ｜ 风 {}",
                    rep.current.feels_like_c, rep.current.humidity, rep.current.wind
                ));
            });
        });

        // —— 未来 3 天 ——
        ui.add_space(10.0);
        ui.separator();
        ui.add_space(4.0);
        ui.strong("未来 3 天");
        ui.add_space(4.0);
        egui::Grid::new("weather_days")
            .striped(true)
            .min_col_width(70.0)
            .spacing([16.0, 6.0])
            .show(ui, |ui| {
                ui.strong("日期");
                ui.strong("天气");
                ui.strong("温度");
                ui.strong("降雨概率");
                ui.end_row();
                for d in &rep.daily {
                    ui.monospace(&d.date);
                    ui.label(&d.desc);
                    ui.monospace(format!("{}°C ~ {}°C", d.min_c, d.max_c));
                    ui.monospace(format!("{}%", d.rain_chance));
                    ui.end_row();
                }
            });
    }

    /// 到采样节拍时在后台线程采集一次系统快照。
    fn tick_sys(&mut self) {
        if self.sys.rx.is_some() {
            return;
        }
        if let Some(t) = self.sys.last {
            if t.elapsed() < Duration::from_secs(2) {
                return;
            }
        }
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(sysmon::snapshot());
        });
        self.sys.rx = Some(rx);
        self.sys.loading = true;
    }

    /// 轮询系统监控采样结果。
    fn poll_sys(&mut self) {
        let Some(rx) = self.sys.rx.take() else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(snap)) => {
                self.sys.snap = Some(snap);
                self.sys.error = None;
                self.sys.last = Some(Instant::now());
                self.sys.loading = false;
            }
            Ok(Err(e)) => {
                self.sys.error = Some(e);
                self.sys.last = Some(Instant::now());
                self.sys.loading = false;
            }
            Err(TryRecvError::Empty) => {
                self.sys.rx = Some(rx);
            }
            Err(TryRecvError::Disconnected) => {
                self.sys.error = Some("系统监控采样线程异常退出".to_string());
                self.sys.loading = false;
            }
        }
    }

    /// 系统监控 Tab：CPU/内存/磁盘进度条 + 负载、运行时长、进程数。
    fn ui_sys(&mut self, ui: &mut egui::Ui) {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.strong("系统监控");
            if self.sys.loading {
                ui.colored_label(TEXT_SUB, "采样中…");
            }
            if let Some(t) = self.sys.last {
                ui.colored_label(
                    TEXT_SUB,
                    format!("更新于 {} 秒前（每 2 秒自动采样）", t.elapsed().as_secs()),
                );
            }
        });
        if let Some(err) = &self.sys.error {
            ui.colored_label(RED, err);
        }
        let Some(s) = self.sys.snap.as_ref() else {
            ui.colored_label(TEXT_SUB, "（等待首次采样…）");
            return;
        };
        ui.add_space(6.0);

        let bar = |ui: &mut egui::Ui, label: &str, ratio: f32, text: String| {
            ui.label(label);
            ui.add(
                egui::ProgressBar::new(ratio.clamp(0.0, 1.0))
                    .text(text)
                    .desired_width(360.0),
            );
            ui.add_space(4.0);
        };

        bar(
            ui,
            "CPU 使用率",
            (s.cpu_pct / 100.0) as f32,
            format!("{:.1}%", s.cpu_pct),
        );
        let mem_ratio = if s.mem_total > 0 {
            s.mem_used as f32 / s.mem_total as f32
        } else {
            0.0
        };
        bar(
            ui,
            "内存占用",
            mem_ratio,
            format!(
                "{} / {}（{:.0}%）",
                fmt_bytes(s.mem_used),
                fmt_bytes(s.mem_total),
                mem_ratio * 100.0
            ),
        );
        let disk_ratio = if s.disk_total > 0 {
            s.disk_used as f32 / s.disk_total as f32
        } else {
            0.0
        };
        bar(
            ui,
            "磁盘占用（/）",
            disk_ratio,
            format!(
                "{} / {}（{:.0}%）",
                fmt_bytes(s.disk_used),
                fmt_bytes(s.disk_total),
                disk_ratio * 100.0
            ),
        );

        ui.add_space(6.0);
        egui::Grid::new("sys_info")
            .striped(true)
            .min_col_width(140.0)
            .spacing([16.0, 6.0])
            .show(ui, |ui| {
                ui.strong("负载（1 / 5 / 15 分钟）");
                ui.monospace(format!(
                    "{:.2} / {:.2} / {:.2}",
                    s.load1, s.load5, s.load15
                ));
                ui.end_row();
                ui.strong("运行时长");
                ui.monospace(sysmon::fmt_uptime(s.uptime_secs));
                ui.end_row();
                ui.strong("进程数");
                ui.monospace(s.procs.to_string());
                ui.end_row();
            });
    }
}

impl eframe::App for NetApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // 每 2s 自动刷新网卡列表状态
        if self.last_refresh.elapsed() >= Duration::from_secs(2) {
            self.refresh();
        }

        // 性能监控采样：每 1s 一次（tick 内部按间隔节流）
        self.perf.tick(Duration::from_secs(1));

        // 天气请求结果回填（后台线程）
        self.poll_weather();

        // 系统监控：结果回填 + 每 2 秒后台采样
        self.poll_sys();
        self.tick_sys();

        egui::TopBottomPanel::top("header").show(ctx, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.heading("网卡管理器");
                ui.separator();
                ui.selectable_value(&mut self.tab, AppTab::Net, "网卡管理");
                ui.selectable_value(&mut self.tab, AppTab::Route, "路由与脚本");
                ui.selectable_value(&mut self.tab, AppTab::Perf, "性能监控");
                ui.selectable_value(&mut self.tab, AppTab::Weather, "天气");
                ui.selectable_value(&mut self.tab, AppTab::Sys, "系统监控");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if is_root_shim() {
                        ui.colored_label(ORANGE, "管理员模式");
                    } else {
                        ui.colored_label(
                            TEXT_SUB,
                            "普通模式（启停/root 脚本可能需管理员权限）",
                        );
                    }
                });
            });
            ui.add_space(6.0);
        });

        egui::TopBottomPanel::bottom("logs")
            .resizable(true)
            .default_height(160.0)
            .show(ctx, |ui| {
                ui.add_space(4.0);
                ui.heading(format!(
                    "操作日志（{} 条，文件见 {}）",
                    self.logs.len(),
                    AppLogs::log_file().display()
                ));
                ui.add_space(2.0);
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        ui.add_space(2.0);
                        for e in self.logs.latest_first() {
                            let color = match e.sev {
                                Sev::Info => TEXT_MAIN,
                                Sev::Warn => ORANGE,
                                Sev::Error => RED,
                            };
                            ui.horizontal(|ui| {
                                ui.monospace(
                                    egui::RichText::new(format!("[{}]", e.ts)).color(TEXT_SUB),
                                );
                                ui.monospace(
                                    egui::RichText::new(format!("[{}]", e.sev.label()))
                                        .color(color),
                                );
                                ui.monospace(egui::RichText::new(&e.msg).color(color));
                            });
                        }
                    });
            });

        egui::CentralPanel::default().show(ctx, |ui| {
            match self.tab {
                AppTab::Net => self.ui_net(ui),
                AppTab::Route => self.ui_route(ui),
                AppTab::Perf => self.ui_perf(ui),
                AppTab::Weather => self.ui_weather(ui),
                AppTab::Sys => self.ui_sys(ui),
            }
        });

        // 弹窗最后渲染，避免交互冲突
        self.show_confirm_window(ctx);
        self.show_add_script_window(ctx);
        self.show_view_script_window(ctx);

        ctx.request_repaint_after(Duration::from_secs(1));
    }
}

/// root 检测：与 netctl 共用的判断，置于界面以显示当前权限模式。
fn is_root_shim() -> bool {
    unsafe { libc::geteuid() == 0 }
}