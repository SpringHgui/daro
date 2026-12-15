//! 「编辑数据库」对话框（连接树库节点右键入口）。
//!
//! 打开时 `DbProps` 已在后台读好（当前值 + 候选 + 能力位），本窗只负责按引擎
//! 渲染表单：真能改的字段做成可编辑控件，改不了的（PG 编码 / SQL Server
//! 排序规则）只读展示；`supports_edit=false` 的引擎整窗退化成只读说明框。
//! 确定时只回传用户**真正改动**的字段（`DbEdit`，未改的恒 `None`），交回
//! `DaroApp` 在后台执行 `ALTER DATABASE`。

use gpui_kit::component::button::Button;
use gpui_kit::component::input::InputState;
use gpui_kit::component::*;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::backend::{DbEdit, DbProps};
use crate::menu::{DropdownMenu as _, PopupMenuItem};
use crate::palette::Palette;
use crate::ui;
use crate::{to_hsla, DaroApp};

/// 下拉里被点的字段，用于写回对应的选择态。
#[derive(Clone, Copy)]
enum Field {
    Owner,
    Charset,
    Collation,
    Recovery,
    Compat,
    State,
}

type Submit = Box<dyn Fn(&mut DaroApp, &mut Context<DaroApp>, DbEdit)>;

/// 打开编辑数据库对话框。`props.supports_edit=false` 时渲染只读说明。
pub fn open_db_edit(
    parent: Entity<DaroApp>,
    dark: bool,
    conn_name: String,
    props: DbProps,
    on_submit: impl Fn(&mut DaroApp, &mut Context<DaroApp>, DbEdit) + 'static,
    cx: &mut App,
) {
    let on_submit: Submit = Box::new(on_submit);
    let title: &'static str = if props.supports_edit {
        "编辑数据库"
    } else {
        "数据库信息"
    };
    let mut options = ui::dialog_options();
    options.window_min_size = Some(size(px(420.), px(240.)));
    options.window_bounds = Some(WindowBounds::centered(size(px(520.), px(420.)), cx));
    if let Some(tb) = options.titlebar.as_mut() {
        tb.title = Some(title.into());
    }
    let opened = gpui_kit::open_window(options, cx, move |window, cx| {
        cx.new(|cx| DbEditDialog::new(parent, dark, conn_name, title, props, on_submit, window, cx))
    });
    if opened.is_err() {
        eprintln!("[db_edit_dialog] 打开编辑数据库窗失败");
    }
}

struct DbEditDialog {
    parent: Entity<DaroApp>,
    dark: bool,
    conn_name: String,
    title: &'static str,
    props: DbProps,
    // 表单状态（初值 = 当前库属性）
    name_ed: Entity<InputState>,
    owner_sel: String,
    comment_ed: Entity<InputState>,
    limit_ed: Entity<InputState>,
    allow_conn: bool,
    charset_sel: String,
    collation_sel: String,
    recovery_sel: String,
    compat_sel: String,
    state_sel: String,
    on_submit: Submit,
    submitted: bool,
    _esc: Subscription,
}

impl DbEditDialog {
    fn new(
        parent: Entity<DaroApp>,
        dark: bool,
        conn_name: String,
        title: &'static str,
        props: DbProps,
        on_submit: Submit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let name_ed =
            cx.new(|cx| InputState::new(window, cx).default_value(props.name.clone()));
        let comment_ed =
            cx.new(|cx| InputState::new(window, cx).default_value(props.comment.clone()));
        let limit_ed =
            cx.new(|cx| InputState::new(window, cx).default_value(props.conn_limit.clone()));
        let esc = ui::close_on_escape(window, cx);
        Self {
            parent,
            dark,
            conn_name,
            title,
            owner_sel: props.owner.clone(),
            charset_sel: props.charset.clone(),
            collation_sel: props.collation.clone(),
            recovery_sel: props.recovery.clone(),
            compat_sel: props.compat.clone(),
            state_sel: props.state.clone(),
            allow_conn: props.allow_conn,
            name_ed,
            comment_ed,
            limit_ed,
            on_submit,
            submitted: false,
            props,
            _esc: esc,
        }
    }

    fn pal(&self) -> Palette {
        Palette::of(self.dark)
    }

    fn set_field(&mut self, f: Field, v: String) {
        match f {
            Field::Owner => self.owner_sel = v,
            Field::Charset => self.charset_sel = v,
            Field::Collation => self.collation_sel = v,
            Field::Recovery => self.recovery_sel = v,
            Field::Compat => self.compat_sel = v,
            Field::State => self.state_sel = v,
        }
    }

    /// 收集用户真正改动的字段（与初值不同的才发）。
    fn collect(&self, cx: &App) -> DbEdit {
        let p = &self.props;
        let mut e = DbEdit::default();
        if p.can_rename {
            let n = self.name_ed.read(cx).value().trim().to_string();
            if !n.is_empty() && n != p.name {
                e.name = Some(n);
            }
        }
        match p.engine {
            "PostgreSQL" => {
                if self.owner_sel != p.owner {
                    e.owner = Some(self.owner_sel.clone());
                }
                let c = self.comment_ed.read(cx).value().to_string();
                if c != p.comment {
                    e.comment = Some(c);
                }
                let l = self.limit_ed.read(cx).value().trim().to_string();
                if l != p.conn_limit {
                    e.conn_limit = Some(l);
                }
                if self.allow_conn != p.allow_conn {
                    e.allow_conn = Some(self.allow_conn);
                }
            }
            "MySQL" => {
                if self.charset_sel != p.charset {
                    e.charset = Some(self.charset_sel.clone());
                }
                if self.collation_sel != p.collation {
                    e.collation = Some(self.collation_sel.clone());
                }
            }
            "SQL Server" => {
                if self.recovery_sel != p.recovery {
                    e.recovery = Some(self.recovery_sel.clone());
                }
                if self.compat_sel != p.compat {
                    e.compat = Some(self.compat_sel.clone());
                }
                if self.state_sel != p.state {
                    e.state = Some(self.state_sel.clone());
                }
            }
            _ => {}
        }
        e
    }

    fn dirty(&self, cx: &App) -> bool {
        let e = self.collect(cx);
        e.name.is_some()
            || e.owner.is_some()
            || e.comment.is_some()
            || e.conn_limit.is_some()
            || e.allow_conn.is_some()
            || e.charset.is_some()
            || e.collation.is_some()
            || e.recovery.is_some()
            || e.compat.is_some()
            || e.state.is_some()
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.submitted || !self.dirty(cx) {
            return;
        }
        let edit = self.collect(cx);
        self.submitted = true;
        let parent = self.parent.clone();
        let submit = &self.on_submit;
        parent.update(cx, |app, c| {
            submit(app, c, edit);
            c.notify();
        });
        window.remove_window();
    }

    // ── 渲染小件 ──────────────────────────────────────────────

    fn label_cell(&self, text: &'static str) -> Div {
        let p = self.pal();
        div()
            .w(px(120.))
            .flex_none()
            .text_xs()
            .text_color(to_hsla(p.subtle_foreground))
            .child(text)
    }

    fn read_cell(&self, text: impl Into<SharedString>) -> Div {
        let p = self.pal();
        div()
            .flex_1()
            .text_xs()
            .text_color(to_hsla(p.muted_foreground))
            .child(text.into())
    }

    fn input_row(&self, label: &'static str, ed: &Entity<InputState>, window: &Window, cx: &App) -> Div {
        h_flex()
            .items_center()
            .gap(px(10.))
            .h(px(30.))
            .child(self.label_cell(label))
            .child(
                div()
                    .id("dbe-input")
                    .flex_1()
                    .min_w_0()
                    .child(ui::field_input(ed, self.dark, window, cx)),
            )
    }

    fn read_row(&self, label: &'static str, value: impl Into<SharedString>) -> Div {
        h_flex()
            .items_center()
            .gap(px(10.))
            .h(px(26.))
            .child(self.label_cell(label))
            .child(self.read_cell(value))
    }

    /// 选择按钮（候选列表下拉）。空候选时退化为只读文本。
    fn select_row(
        &self,
        id: &'static str,
        label: &'static str,
        current: &str,
        options: &[String],
        field: Field,
        cx: &mut Context<Self>,
    ) -> Div {
        let p = self.pal();
        if options.is_empty() {
            return self.read_row(label, current);
        }
        let me = cx.entity().clone();
        let cur = current.to_string();
        let opts: Vec<String> = options.to_vec();
        let trigger = Button::new(id)
            .h(px(ui::FIELD_H))
            .flex_1()
            .px(px(6.))
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .child(div().text_size(px(12.)).text_color(to_hsla(p.foreground)).child(cur.clone()))
                    .child(div().text_size(px(10.)).text_color(to_hsla(p.subtle_foreground)).child("▾")),
            );
        let btn = trigger.dropdown_menu(move |menu, _, _| {
            let mut m = menu;
            let list = opts.clone();
            let active = cur.clone();
            for o in list {
                let me2 = me.clone();
                let label = o.clone();
                let chosen = active == o;
                m = m.item(PopupMenuItem::new(label.clone()).checked(chosen).on_click(move |_, _, cx| {
                    me2.update(cx, |this, cx| {
                        this.set_field(field, label.clone());
                        cx.notify();
                    });
                }));
            }
            m
        });
        h_flex()
            .items_center()
            .gap(px(10.))
            .h(px(34.))
            .child(self.label_cell(label))
            .child(btn)
    }

    fn body(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.pal();
        let fg = to_hsla(p.foreground);
        let mut col = v_flex().id("dbe-body").flex_1().min_h_0().overflow_y_scroll().px(px(16.)).py(px(12.)).gap(px(6.));

        if !self.props.supports_edit {
            // 只读说明框：引擎名 + 说明条目 + 库名。
            col = col
                .child(
                    div()
                        .text_sm()
                        .text_color(fg)
                        .child(format!("{} · {}", self.props.engine, self.props.name)),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(to_hsla(p.muted_foreground))
                        .child("该引擎不支持通过客户端修改数据库属性。"),
                );
            for (k, v) in &self.props.facts {
                col = col.child(h_flex().gap(px(8.)).h(px(26.)).child(div().w(px(72.)).text_xs().text_color(to_hsla(p.subtle_foreground)).child(k.clone())).child(div().text_xs().text_color(fg).child(v.clone())));
            }
            return col;
        }

        // 名称：可改名引擎给输入框，否则只读。
        if self.props.can_rename {
            col = col.child(self.input_row("名称", &self.name_ed, window, cx));
        } else {
            col = col.child(self.read_row("名称", self.props.name.clone()));
        }

        match self.props.engine {
            "PostgreSQL" => {
                col = col.child(self.select_row("dbe-owner", "拥有者", &self.owner_sel.clone(), &self.props.owners.clone(), Field::Owner, cx));
                col = col.child(self.input_row("注释", &self.comment_ed, window, cx));
                col = col.child(self.input_row("连接上限", &self.limit_ed, window, cx));
                col = col.child(
                    h_flex()
                        .items_center()
                        .gap(px(10.))
                        .h(px(30.))
                        .child(self.label_cell("允许连接"))
                        .child(ui::checkbox(
                            "dbe-allow",
                            "允许新连接",
                            self.allow_conn,
                            true,
                            self.dark,
                            cx.listener(|this, _, _, cx| {
                                this.allow_conn = !this.allow_conn;
                                cx.notify();
                            }),
                        )),
                );
                col = col.child(self.read_row("编码（不可改）", self.props.charset.clone()));
                col = col.child(self.read_row("排序规则（不可改）", self.props.collation.clone()));
                col = col.child(self.read_row("字符分类（不可改）", self.props.ctype.clone()));
            }
            "MySQL" => {
                col = col.child(self.select_row("dbe-cs", "默认字符集", &self.charset_sel.clone(), &self.props.charsets.clone(), Field::Charset, cx));
                col = col.child(self.select_row("dbe-col", "默认排序规则", &self.collation_sel.clone(), &self.props.collations.clone(), Field::Collation, cx));
                col = col.child(
                    div().text_xs().text_color(to_hsla(p.muted_foreground)).child("MySQL 不支持通过 ALTER DATABASE 改名；如需改名请新建库并迁移数据。"),
                );
            }
            "SQL Server" => {
                col = col.child(self.select_row("dbe-rec", "恢复模型", &self.recovery_sel.clone(), &self.props.recoveries.clone(), Field::Recovery, cx));
                col = col.child(self.select_row("dbe-compat", "兼容级别", &self.compat_sel.clone(), &self.props.compats.clone(), Field::Compat, cx));
                col = col.child(self.select_row("dbe-state", "状态", &self.state_sel.clone(), &self.props.states.clone(), Field::State, cx));
                col = col.child(self.read_row("排序规则（不可改）", self.props.collation.clone()));
            }
            _ => {}
        }
        col
    }
}

impl Render for DbEditDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.pal();
        let fg = to_hsla(p.foreground);
        let can = self.props.supports_edit && self.dirty(cx);

        v_flex()
            .id("dbe-root")
            .test_support()
            .size_full()
            .bg(to_hsla(p.chrome))
            .text_color(fg)
            .child(ui::dialog_title(self.title, None, self.dark))
            .child(self.body(window, cx))
            .child(
                ui::footer_bar(self.dark)
                    .child(
                        ui::secondary_button("dbe-cancel", if self.props.supports_edit { "取消" } else { "关闭" })
                            .on_click(|_, window, _| window.remove_window()),
                    )
                    .child(div().flex_1())
                    .when(self.props.supports_edit, |bar| {
                        bar.child(
                            ui::primary_button_enabled("dbe-ok", "确定", self.dark, can, cx)
                                .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                        )
                    }),
            )
    }
}
