//! 「数据传输」对话框：选一张源表 → 选一张目标表 → 把数据行搬过去（走
//! [`crate::data_transfer`] 已真库验证的引擎）。v1 聚焦「同结构表整表搬数据」：
//! 按列名大小写不敏感匹配、可选清空目标、后台分批 INSERT + 进度。
//!
//! 未做（留后续向导迭代）：拖拽式列映射编辑、跨默认模式（只取默认模式 dbo/public/owner）、
//! 自动建目标表、类型不兼容时的转换策略。核心读写口径全部复用引擎，界面只管选与跑。

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::*;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::backend::{self, Target};
use crate::catalog;
use crate::data_transfer::{self, TransferOptions};
use crate::menu::{DropdownMenu as _, PopupMenuItem};
use crate::mock::{Connection, DbKind};
use crate::palette::Palette;
use crate::zed_icons::{self, ZedIcon};
use crate::{DaroApp, t, to_hsla, ui};

/// 引擎支持数据传输的连接类型（与结构同步同一批方言）。
fn supported(kind: DbKind) -> bool {
    matches!(
        kind,
        DbKind::MySql
            | DbKind::MariaDb
            | DbKind::PostgreSql
            | DbKind::SQLite
            | DbKind::SqlServer
            | DbKind::Oracle
    )
}

/// 各引擎的默认模式（v1 只搬默认模式下的表）。
fn default_schema(kind: DbKind, user: &str) -> String {
    match kind {
        DbKind::PostgreSql => "public".into(),
        DbKind::SqlServer => "dbo".into(),
        DbKind::Oracle => user.trim().to_ascii_uppercase(),
        _ => String::new(),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Src,
    Dst,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Level {
    Conn,
    Db,
    Schema,
    Table,
}

#[derive(Clone)]
struct Pick {
    conn: usize,
    db: String,
    schema: String,
    table: String,
    dbs: Vec<String>,
    schemas: Vec<String>,
    tables: Vec<String>,
}

impl Default for Pick {
    fn default() -> Self {
        Self { conn: usize::MAX, db: String::new(), schema: String::new(), table: String::new(), dbs: Vec::new(), schemas: Vec::new(), tables: Vec::new() }
    }
}

pub fn open_data_transfer(parent: Entity<DaroApp>, dark: bool, cx: &mut App) -> Option<Entity<DataTransfer>> {
    let mut options = ui::dialog_options();
    options.kind = WindowKind::Normal;
    options.window_bounds = Some(WindowBounds::centered(size(px(560.), px(400.)), cx));
    if let Some(tb) = options.titlebar.as_mut() {
        tb.title = Some(t!("dt.title").into());
    }
    match gpui_kit::open_window(options, cx, move |_window, cx| {
        cx.new(|cx| DataTransfer::new(parent, dark, cx))
    }) {
        Ok((_, view)) => Some(view),
        Err(_) => {
            eprintln!("failed to open data transfer window");
            None
        }
    }
}

pub struct DataTransfer {
    dark: bool,
    conns: Vec<Connection>,
    src: Pick,
    dst: Pick,
    truncate: bool,
    create_if_missing: bool,
    busy: bool,
    cancel: Arc<AtomicBool>,
    progress: Arc<Mutex<(usize, usize)>>,
    done: usize,
    total: usize,
    report: Option<String>,
    error: Option<String>,
}

impl DataTransfer {
    fn new(parent: Entity<DaroApp>, dark: bool, cx: &mut Context<Self>) -> Self {
        let conns: Vec<Connection> = parent
            .read(cx)
            .conns
            .iter()
            .filter(|c| backend::is_real_conn(c) && supported(c.kind))
            .cloned()
            .collect();
        Self {
            dark,
            conns,
            src: Pick::default(),
            dst: Pick::default(),
            truncate: false,
            create_if_missing: false,
            busy: false,
            cancel: Arc::new(AtomicBool::new(false)),
            progress: Arc::new(Mutex::new((0, 0))),
            done: 0,
            total: 0,
            report: None,
            error: None,
        }
    }

    fn pal(&self) -> Palette {
        Palette::of(self.dark)
    }

    fn conn_of(&self, side: Side) -> Option<&Connection> {
        self.conns.get(self.pick(side).conn)
    }

    fn pick(&self, side: Side) -> &Pick {
        if side == Side::Src { &self.src } else { &self.dst }
    }

    fn pick_mut(&mut self, side: Side) -> &mut Pick {
        if side == Side::Src { &mut self.src } else { &mut self.dst }
    }

    fn apply_pick(&mut self, side: Side, level: Level, value: String, cx: &mut Context<Self>) {
        match level {
            Level::Conn => {
                let ix = self.conns.iter().position(|c| c.name == value).unwrap_or(usize::MAX);
                self.pick_mut(side).conn = ix;
                self.load_dbs(side, cx);
            }
            Level::Db => {
                self.pick_mut(side).db = value;
                self.load_schemas(side, cx);
            }
            Level::Schema => {
                self.pick_mut(side).schema = value;
                self.load_tables(side, cx);
            }
            Level::Table => self.pick_mut(side).table = value,
        }
        cx.notify();
    }

    /// 选了连接 → 后台拉库列表。
    fn load_dbs(&mut self, side: Side, cx: &mut Context<Self>) {
        let Some(conn) = self.conn_of(side).cloned() else { return };
        {
            let p = self.pick_mut(side);
            p.db.clear();
            p.schema.clear();
            p.table.clear();
            p.dbs.clear();
            p.schemas.clear();
            p.tables.clear();
        }
        self.error = None;
        cx.spawn(async move |this, cx| {
            let res = cx.background_executor().spawn(async move { catalog::query_databases(&conn) }).await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(mut dbs) => {
                        dbs.sort();
                        this.pick_mut(side).dbs = dbs;
                    }
                    Err(e) => this.error = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 选了库 → 后台拉该库的模式列表（无模式层的引擎直接给一个默认模式）。
    fn load_schemas(&mut self, side: Side, cx: &mut Context<Self>) {
        let (Some(conn), db) = (self.conn_of(side).cloned(), self.pick(side).db.clone()) else { return };
        if db.trim().is_empty() {
            return;
        }
        let default = default_schema(conn.kind, &conn.user);
        let has_layer = matches!(conn.kind, DbKind::PostgreSql | DbKind::SqlServer | DbKind::Oracle);
        {
            let p = self.pick_mut(side);
            p.schema.clear();
            p.table.clear();
            p.schemas.clear();
            p.tables.clear();
        }
        self.error = None;
        // 无模式层（MySQL / SQLite）：直接用空模式，跳过模式查询
        if !has_layer {
            self.pick_mut(side).schema = default;
            self.load_tables(side, cx);
            return;
        }
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { catalog::query_schemas(&conn, &db) })
                .await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(mut s) => {
                        s.sort();
                        this.pick_mut(side).schemas = s;
                    }
                    Err(e) => this.error = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 选了模式 → 后台拉该模式下的表。
    fn load_tables(&mut self, side: Side, cx: &mut Context<Self>) {
        let (Some(conn), db) = (self.conn_of(side).cloned(), self.pick(side).db.clone()) else { return };
        if db.trim().is_empty() {
            return;
        }
        let schema = {
            let s = self.pick(side).schema.clone();
            if s.trim().is_empty() { default_schema(conn.kind, &conn.user) } else { s }
        };
        {
            let p = self.pick_mut(side);
            p.table.clear();
            p.tables.clear();
        }
        self.error = None;
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { catalog::query_objects(&conn, &db, &schema, 0) })
                .await;
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(mut t) => {
                        t.sort();
                        this.pick_mut(side).tables = t;
                    }
                    Err(e) => this.error = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        self.report = None;
        let (Some(src_conn), Some(dst_conn)) = (self.conn_of(Side::Src).cloned(), self.conn_of(Side::Dst).cloned()) else {
            self.error = Some(t!("dt.need_conns"));
            cx.notify();
            return;
        };
        let (sp, dp) = (&self.src, &self.dst);
        if sp.db.trim().is_empty() || sp.table.trim().is_empty() || dp.db.trim().is_empty() || dp.table.trim().is_empty() {
            self.error = Some(t!("dt.need_all"));
            cx.notify();
            return;
        }
        let src_schema = {
            let s = sp.schema.clone();
            if s.trim().is_empty() { default_schema(src_conn.kind, &src_conn.user) } else { s }
        };
        let dst_schema = {
            let s = dp.schema.clone();
            if s.trim().is_empty() { default_schema(dst_conn.kind, &dst_conn.user) } else { s }
        };
        let (src_db, src_table) = (sp.db.clone(), sp.table.clone());
        let (dst_db, dst_table) = (dp.db.clone(), dp.table.clone());
        let src_tg = match Target::of(&src_conn, &src_db, &src_schema) {
            Some(t) => t,
            None => { self.error = Some(t!("dt.no_src_driver")); cx.notify(); return; }
        };
        let dst_tg = match Target::of(&dst_conn, &dst_db, &dst_schema) {
            Some(t) => t,
            None => { self.error = Some(t!("dt.no_dst_driver")); cx.notify(); return; }
        };
        let opts = TransferOptions {
            truncate_target: self.truncate,
            create_target_if_missing: self.create_if_missing,
            ..Default::default()
        };
        self.busy = true;
        self.cancel = Arc::new(AtomicBool::new(false));
        self.progress = Arc::new(Mutex::new((0, 0)));
        self.done = 0;
        self.total = 0;
        cx.notify();
        let cancel = self.cancel.clone();
        let progress = self.progress.clone();
        let (sk, dk) = (src_conn.kind, dst_conn.kind);
        cx.spawn(async move |this, cx| {
            let res = cx.background_executor().spawn(async move {
                data_transfer::transfer_table(
                    &src_tg, &dst_tg, sk, &src_schema, &src_table, dk, &dst_schema, &dst_table, &opts, &progress, &cancel,
                )
            })
            .await;
            let _ = this.update(cx, |this, cx| this.finish(res, cx));
        })
        .detach();
        self.track(cx);
    }

    fn finish(&mut self, res: Result<data_transfer::TransferReport, String>, cx: &mut Context<Self>) {
        self.busy = false;
        match res {
            Ok(r) => {
                self.report = Some(t!(
                    "dt.done",
                    r.rows_read,
                    r.rows_written,
                    r.batches,
                    r.columns.join(", ")
                ));
            }
            Err(e) => self.error = Some(e),
        }
        cx.notify();
    }

    fn track(&mut self, cx: &mut Context<Self>) {
        let progress = self.progress.clone();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(120)).await;
                let stop = this.update(cx, |this, cx| {
                    let (d, t) = *progress.lock().unwrap();
                    this.done = d;
                    this.total = t;
                    cx.notify();
                    !this.busy
                });
                if stop.unwrap_or(true) {
                    break;
                }
            }
        })
        .detach();
    }
}

impl Render for DataTransfer {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.pal();
        let fg = to_hsla(p.foreground);
        let muted = to_hsla(p.muted_foreground);
        let dark = self.dark;
        let conn_names: Vec<String> = self.conns.iter().map(|c| c.name.clone()).collect();
        let me = cx.entity();

        let src = self.src.clone();
        let dst = self.dst.clone();
        let block = |side: Side, title: String, pick: &Pick| -> AnyElement {
            let sel_conn = conn_names.get(pick.conn).cloned().unwrap_or_default();
            v_flex()
                .gap(px(6.))
                .child(div().text_size(px(12.)).text_color(fg).child(title))
                .child(pick_row(dark, side, Level::Conn, side_id(side, Level::Conn), &sel_conn, &t!("dt.pick_conn"), conn_names.clone(), me.clone()))
                .child(pick_row(dark, side, Level::Db, side_id(side, Level::Db), &pick.db, &t!("dt.pick_db"), pick.dbs.clone(), me.clone()))
                .child(pick_row(dark, side, Level::Schema, side_id(side, Level::Schema), &pick.schema, &t!("dt.pick_schema"), pick.schemas.clone(), me.clone()))
                .child(pick_row(dark, side, Level::Table, side_id(side, Level::Table), &pick.table, &t!("dt.pick_table"), pick.tables.clone(), me.clone()))
                .into_any_element()
        };

        let status_text: (String, Hsla) = if let Some(e) = self.error.clone() {
            (e, to_hsla(Palette::error(dark)))
        } else if let Some(r) = self.report.clone() {
            (r, to_hsla(0x1a7f37))
        } else if self.busy {
            (t!("dt.progress", self.done, self.total), muted)
        } else {
            (t!("dt.hint"), muted)
        };

        let start_label = if self.busy { t!("dt.transferring") } else { t!("dt.start") };
        let start = ui::primary_button_enabled("dt-start", start_label, dark, !self.busy, cx)
            .on_click(cx.listener(|this, _, _w, cx| this.start(cx)));
        let close = ui::secondary_button("dt-close", t!("common.close")).on_click(cx.listener(|_, _, window, _| window.remove_window()));

        v_flex()
            .size_full()
            .bg(to_hsla(p.background))
            .child(ui::dialog_title(t!("dt.title"), None, dark))
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .px(px(16.))
                    .py(px(12.))
                    .gap(px(12.))
                    .child(block(Side::Src, t!("dt.source"), &src))
                    .child(div().h(px(ui::HAIRLINE)).w_full().bg(to_hsla(p.dialog_line)))
                    .child(block(Side::Dst, t!("dt.target"), &dst))
                    .child(ui::checkbox(
                        "dt-truncate",
                        t!("dt.truncate"),
                        self.truncate,
                        !self.busy,
                        dark,
                        {
                            let me = me.clone();
                            move |_ev: &ClickEvent, _w: &mut Window, cx: &mut App| {
                                me.update(cx, |this, cx| {
                                    this.truncate = !this.truncate;
                                    cx.notify();
                                });
                            }
                        },
                    ))
                    .child(ui::checkbox(
                        "dt-create",
                        t!("dt.create_if_missing"),
                        self.create_if_missing,
                        !self.busy,
                        dark,
                        {
                            let me = me.clone();
                            move |_ev: &ClickEvent, _w: &mut Window, cx: &mut App| {
                                me.update(cx, |this, cx| {
                                    this.create_if_missing = !this.create_if_missing;
                                    cx.notify();
                                });
                            }
                        },
                    ))
                    .child(div().text_size(px(12.)).flex_none().text_color(status_text.1).child(status_text.0)),
            )
            .child(ui::footer_bar(dark).child(close).child(start))
    }
}

fn side_id(side: Side, level: Level) -> &'static str {
    match (side, level) {
        (Side::Src, Level::Conn) => "dt-src-conn",
        (Side::Src, Level::Db) => "dt-src-db",
        (Side::Src, Level::Schema) => "dt-src-schema",
        (Side::Src, Level::Table) => "dt-src-table",
        (Side::Dst, Level::Conn) => "dt-dst-conn",
        (Side::Dst, Level::Db) => "dt-dst-db",
        (Side::Dst, Level::Schema) => "dt-dst-schema",
        (Side::Dst, Level::Table) => "dt-dst-table",
        _ => "dt-x",
    }
}

/// 一个下拉选择行；选定后回调 [`DataTransfer::apply_pick`] 决定加载下一级。
fn pick_row(
    dark: bool,
    side: Side,
    level: Level,
    id: &'static str,
    value: &str,
    placeholder: &str,
    items: Vec<String>,
    me: Entity<DataTransfer>,
) -> AnyElement {
    let p = Palette::of(dark);
    let fg = to_hsla(p.foreground);
    let muted = to_hsla(p.muted_foreground);
    let shown = value.is_empty();
    let label = if value.is_empty() { placeholder.to_string() } else { value.to_string() };
    Button::new(id)
        .ghost()
        .w_full()
        .h(px(26.))
        .px(px(8.))
        .justify_between()
        .rounded(px(4.))
        .border(px(1.))
        .border_color(to_hsla(p.button_border))
        .text_size(px(12.))
        .text_color(if shown { muted } else { fg })
        .child(div().flex_1().min_w_0().truncate().child(label))
        .child(zed_icons::ic(ZedIcon::ChevronDown, 10., muted))
        .dropdown_menu(move |menu, _window, _cx| {
            let mut menu = menu;
            if items.is_empty() {
                menu = menu.item(PopupMenuItem::new(t!("dt.none_pick_higher")));
            }
            for it in items.clone() {
                let me = me.clone();
                let val = it.clone();
                menu = menu.item(PopupMenuItem::new(it).on_click(move |_, _w, cx| {
                    let v = val.clone();
                    me.update(cx, |this, cx| this.apply_pick(side, level, v, cx));
                }));
            }
            menu
        })
        .into_any_element()
}
