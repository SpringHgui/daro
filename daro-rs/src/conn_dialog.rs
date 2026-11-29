//! 新建连接向导。参考界面里这是独立的顶层窗口，这里同样开新窗口，
//! 而不是在主窗口内叠一层遮罩。

use gpui_kit::component::button::Button;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::*;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::DaroApp;
use crate::art;
use crate::db_icons;
use crate::menu::{DropdownMenu as _, PopupMenuItem};
use crate::ui;
use crate::mock::{Connection, DbKind, OracleOpts, SfAuth, SnowflakeOpts};
use crate::palette::Palette;
use crate::to_hsla;
use crate::zed_icons::ZedIcon;

const LEFT_W: f32 = 180.;
const TILE_W: f32 = 96.;
const TILE_H: f32 = 92.;
const COLS: usize = 5;

/// 表单页（参考界面「常规」页）的布局常量。数值来自参考截图（900×700 内容区）。
const TABS: [&str; 7] = ["常规", "高级", "数据库", "SSL", "SSH", "HTTP", "备注"];
const TABS_SQLITE: [&str; 5] = ["常规", "高级", "附加的数据库", "HTTP", "备注"];
const TABS_ACCESS: [&str; 3] = ["常规", "高级", "备注"];
const SQLITE_TYPES: [&str; 3] = ["现有的数据库文件", "新建 SQLite 3", "新建 SQLite 2"];
const LABEL_COL_W: f32 = 172.;
const FORM_W: f32 = 624.;
const WIDE_W: f32 = 428.;
const MID_W: f32 = 198.;
const BROWSE_W: f32 = 20.;

pub(crate) struct TypeTile {
    pub(crate) name: &'static str,
    pub(crate) kind: Option<DbKind>,
    /// 老版 daro 的引擎图标资源名
    pub(crate) icon: &'static str,
}

/// 摆出来的类型都已接入驱动（`kind` 为 `None` 的条目会置灰，留给以后的引擎）。
/// 连接树底部的筛选弹层复用同一份清单（见 main.rs）。
pub(crate) const TILES: [TypeTile; 11] = [
    TypeTile { name: "MySQL", kind: Some(DbKind::MySql), icon: "mysql" },
    TypeTile { name: "PostgreSQL", kind: Some(DbKind::PostgreSql), icon: "postgresql" },
    TypeTile { name: "SQL Server", kind: Some(DbKind::SqlServer), icon: "sqlserver" },
    TypeTile { name: "Oracle", kind: Some(DbKind::Oracle), icon: "oracle" },
    TypeTile { name: "SQLite", kind: Some(DbKind::SQLite), icon: "sqlite" },
    TypeTile { name: "MariaDB", kind: Some(DbKind::MariaDb), icon: "mariadb" },
    TypeTile { name: "MongoDB", kind: Some(DbKind::MongoDb), icon: "mongodb" },
    TypeTile { name: "Redis", kind: Some(DbKind::Redis), icon: "redis" },
    TypeTile { name: "Snowflake", kind: Some(DbKind::Snowflake), icon: "snowflake" },
    TypeTile { name: "Access", kind: Some(DbKind::Access), icon: "access" },
    TypeTile { name: "ClickHouse", kind: Some(DbKind::ClickHouse), icon: "clickhouse" },
];

#[derive(Clone, Copy, PartialEq)]
enum Step {
    Choose,
    Form,
}

/// 同一个窗口承担「新建」和「编辑」：参考界面的连接属性对话框与向导共用一套表单，
/// 编辑态只是跳过类型选择、并在保存时回写原连接。
#[derive(Clone, Copy)]
pub enum ConnDialogMode {
    Create,
    /// 类型已定（「扩展」页按驱动开），跳过类型选择直接进表单
    CreateWithKind(DbKind),
    Edit(usize),
}

pub fn open_new_connection(parent: Entity<DaroApp>, dark: bool, cx: &mut App) {
    open_connection_dialog(parent, dark, ConnDialogMode::Create, cx);
}

pub fn open_new_connection_of_kind(
    parent: Entity<DaroApp>,
    dark: bool,
    kind: DbKind,
    cx: &mut App,
) {
    open_connection_dialog(parent, dark, ConnDialogMode::CreateWithKind(kind), cx);
}

pub fn open_connection_dialog(
    parent: Entity<DaroApp>,
    dark: bool,
    mode: ConnDialogMode,
    cx: &mut App,
) {
    let editing = matches!(mode, ConnDialogMode::Edit(_));
    let title = if editing { "编辑连接" } else { "新建连接" };
    let mut options = ui::dialog_options();
    // 自绘栏只有 24 高，红绿灯要跟着对齐（issue #25）
    ui::align_traffic_lights(&mut options, ui::TITLE_H);
    // 参考图内容区 900×700，另加 24 的自绘标题栏
    options.window_min_size = Some(size(px(900.), px(724.)));
    options.window_bounds = Some(WindowBounds::centered(size(px(900.), px(724.)), cx));
    if let Some(titlebar) = options.titlebar.as_mut() {
        titlebar.title = Some(title.into());
    }
    let opened = gpui_kit::open_window(options, cx, move |window, cx| {
        cx.new(|cx| NewConnectionDialog::new(parent, dark, mode, window, cx))
    });
    if opened.is_err() {
        eprintln!("failed to open connection window");
    }
}

pub struct NewConnectionDialog {
    parent: Entity<DaroApp>,
    dark: bool,
    /// 红绿灯位置是否已在窗口激活后重设过（issue #25，mac 专属，其余平台恒真）。
    tl_aligned: bool,
    mode: ConnDialogMode,
    _esc: Subscription,
    step: Step,
    selected: Option<usize>,
    list_mode: bool,
    type_filters: [bool; TILES.len()],
    kind: DbKind,
    uri_mode: bool,
    /// SQLite 页的「类型」单选：0 现有文件 / 1 新建 SQLite 3 / 2 新建 SQLite 2。
    /// rusqlite 只认 SQLite 3 格式，选 2 时明确告知并阻止保存。
    sqlite_new: u8,
    /// SQL Server 的「验证」：true = Windows 验证（用当前 Windows 账号，不填
    /// 用户名密码）；false = SQL Server 验证。其它引擎恒为 false。
    windows_auth: bool,
    /// Snowflake 的认证方式：false = 密钥对（私钥只填路径，不填口令）；
    /// true = 现成令牌（走通用口令栏，掩码输入）。其它引擎恒为 false。
    sf_token_auth: bool,
    /// Oracle 的寻址方式：false = 服务名（监听器的 SERVICE_NAME，默认）；
    /// true = SID。老库（11g XE、只有静态 REGISTER 的实例）只认 SID，
    /// 两者的登录描述符不同。其它引擎恒为 false。
    ora_sid: bool,
    /// Snowflake 专属三栏：私钥路径 / 计算仓库 / 会话角色。其它引擎闲置不用。
    sf_key_path: Entity<InputState>,
    sf_warehouse: Entity<InputState>,
    sf_role: Entity<InputState>,
    last_title: Option<String>,
    save_password: bool,
    status: Option<SharedString>,
    /// 探针在后台跑：期间按钮置灰，避免连点堆出多个探测连接。
    testing: bool,
    search: Entity<InputState>,
    uri: Entity<InputState>,
    name: Entity<InputState>,
    host: Entity<InputState>,
    port: Entity<InputState>,
    database: Entity<InputState>,
    user: Entity<InputState>,
    password: Entity<InputState>,
}

impl NewConnectionDialog {
    fn new(
        parent: Entity<DaroApp>,
        dark: bool,
        mode: ConnDialogMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let editing = match mode {
            ConnDialogMode::Create | ConnDialogMode::CreateWithKind(_) => None,
            ConnDialogMode::Edit(ix) => parent.read(cx).conns.get(ix).cloned(),
        };
        let initial = |pick: fn(&Connection) -> String, fallback: String| match &editing {
            Some(conn) => pick(conn),
            None => fallback,
        };
        let kind = match mode {
            ConnDialogMode::CreateWithKind(kind) => kind,
            _ => editing.as_ref().map(|c| c.kind).unwrap_or(DbKind::MySql),
        };
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("搜索"));
        let uri = cx.new(|cx| {
            InputState::new(window, cx).placeholder("mysql://user:password@localhost:3306/db")
        });
        let name = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(initial(|c| c.name.clone(), String::new()))
        });
        // 按类型直开表单时，空字段先补上该类型的默认值（与 goto_form 同口径）
        let preset = matches!(mode, ConnDialogMode::CreateWithKind(_)).then_some(kind);
        let host = cx.new(|cx| {
            InputState::new(window, cx).default_value(initial(
                |c| c.host.clone(),
                preset.map(|_| "localhost".to_string()).unwrap_or_default(),
            ))
        });
        let port = cx.new(|cx| {
            InputState::new(window, cx).default_value(initial(
                |c| c.port.to_string(),
                preset
                    .map(|kind| kind.default_port().to_string())
                    .unwrap_or_default(),
            ))
        });
        let database = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(initial(|c| c.database.clone(), String::new()))
        });
        let user = cx.new(|cx| {
            InputState::new(window, cx).default_value(initial(
                |c| c.user.clone(),
                if preset.is_some_and(|k| k.is_mysql_flavor()) {
                    "root".to_string()
                } else {
                    String::new()
                },
            ))
        });
        let password = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(initial(|c| c.password.clone(), String::new()))
                .masked(true)
        });
        // Snowflake 的三栏从已存参数还原；没有小节就是默认「密钥对 + 全空」
        let sf = editing.as_ref().and_then(|c| c.snowflake.clone());
        let sf_token_auth = sf.as_ref().is_some_and(|o| o.auth == SfAuth::Token);
        let sf_pick = |pick: fn(&SnowflakeOpts) -> String| {
            sf.as_ref().map(pick).unwrap_or_default()
        };
        let sf_key_path = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("C:\\keys\\rsakey.p8")
                .default_value(sf_pick(|o| o.key_path.clone()))
        });
        let sf_warehouse = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("计算仓库（SELECT 必需）")
                .default_value(sf_pick(|o| o.warehouse.clone()))
        });
        let sf_role = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("留空用账号默认角色")
                .default_value(sf_pick(|o| o.role.clone()))
        });
        let ora_sid = editing
            .as_ref()
            .and_then(|c| c.oracle)
            .is_some_and(|o| o.sid);
        // 参考界面新建连接时「保存密码」默认勾选
        let save_password = editing
            .as_ref()
            .map(|c| !c.password.is_empty())
            .unwrap_or(true);
        let selected = TILES.iter().position(|t| t.kind == Some(kind));

        let notify = |_: &mut Self, _: Entity<InputState>, _: &InputEvent, cx: &mut Context<Self>| {
            cx.notify();
        };
        cx.subscribe(&search, notify).detach();
        cx.subscribe(&uri, notify).detach();
        cx.subscribe(&name, notify).detach();
        cx.subscribe(&host, notify).detach();
        cx.subscribe(&port, notify).detach();
        cx.subscribe(&database, notify).detach();
        cx.subscribe(&user, notify).detach();
        // Snowflake 令牌模式的「确定」要跟着口令栏走，口令栏也得订阅
        cx.subscribe(&password, notify).detach();
        cx.subscribe(&sf_key_path, notify).detach();
        cx.subscribe(&sf_warehouse, notify).detach();
        cx.subscribe(&sf_role, notify).detach();

        // 编辑态 / 按类型直开都直接从表单起步，同样把焦点落在连接名称上
        if editing.is_some() || preset.is_some() {
            let name = name.clone();
            cx.defer_in(window, move |_, window, cx| {
                name.update(cx, |state, cx| state.focus(window, cx));
            });
        }

        // 空用户名就是 Windows 验证：驱动按「用户名为空 ⇒ 集成认证」处理，
        // 编辑已有连接时照这个口径还原下拉选项。
        let windows_auth =
            kind == DbKind::SqlServer && editing.as_ref().is_some_and(|c| c.user.trim().is_empty());
        let esc = ui::close_on_escape(window, cx);
        Self {
            parent,
            dark,
            tl_aligned: !cfg!(target_os = "macos"),
            mode,
            _esc: esc,
            step: if editing.is_some() || matches!(mode, ConnDialogMode::CreateWithKind(_)) {
                Step::Form
            } else {
                Step::Choose
            },
            selected,
            list_mode: false,
            type_filters: [false; TILES.len()],
            kind,
            uri_mode: false,
            sqlite_new: 0,
            windows_auth,
            ora_sid,
            sf_token_auth,
            sf_key_path,
            sf_warehouse,
            sf_role,
            last_title: None,
            save_password,
            status: None,
            testing: false,
            search,
            uri,
            name,
            host,
            port,
            database,
            user,
            password,
        }
    }

    fn pal(&self) -> Palette {
        Palette::of(self.dark)
    }

    /// 参考界面在选定类型后把类型名并进窗口标题（新建连接 (MySQL)）；编辑态不带类型。
    fn title_text(&self) -> String {
        let base = match self.mode {
            ConnDialogMode::Create | ConnDialogMode::CreateWithKind(_) => "新建连接",
            ConnDialogMode::Edit(_) => "编辑连接",
        };
        match self.step {
            Step::Choose => base.to_string(),
            Step::Form => match TILES.iter().find(|t| t.kind == Some(self.kind)) {
                Some(tile) => format!("{base} ({})", tile.name),
                None => base.to_string(),
            },
        }
    }

    fn sync_title(&mut self, window: &mut Window) {
        let text = self.title_text();
        if self.last_title.as_deref() != Some(text.as_str()) {
            window.set_window_title(&text);
            self.last_title = Some(text);
        }
    }

    fn tile_visible(&self, ix: usize, needle: &str) -> bool {
        if self.type_filters.iter().any(|on| *on) && !self.type_filters[ix] {
            return false;
        }
        let tile = &TILES[ix];
        needle.is_empty() || tile.name.to_lowercase().contains(needle)
    }

    fn choose_tile(&mut self, ix: usize) {
        if TILES[ix].kind.is_some() {
            self.selected = Some(ix);
        }
    }

    fn goto_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(kind) = self.selected.and_then(|ix| TILES[ix].kind) else {
            return;
        };
        let old_kind = self.kind;
        self.kind = kind;
        // 换引擎等于重开表单：验证方式回默认（SQL Server 验证）
        self.windows_auth = false;
        // 参考界面的习惯：进表单时空字段补上该类型的默认值
        // （主机 localhost、端口按类型，MySQL 再补用户名 root）。
        let port_value = self.port.read(cx).value().to_string();
        if port_value.is_empty() || port_value == old_kind.default_port().to_string() {
            let port = kind.default_port().to_string();
            self.port.update(cx, |s, cx| s.set_value(port, window, cx));
        }
        if self.host.read(cx).value().trim().is_empty() {
            let host = "localhost".to_string();
            self.host.update(cx, |s, cx| s.set_value(host, window, cx));
        }
        if kind.is_mysql_flavor() && self.user.read(cx).value().trim().is_empty() {
            let user = "root".to_string();
            self.user.update(cx, |s, cx| s.set_value(user, window, cx));
        }
        self.uri_mode = false;
        self.status = None;
        self.step = Step::Form;
        // 参考界面打开表单时把焦点放在连接名称上（聚焦底线为蓝）
        let name = self.name.clone();
        cx.defer_in(window, move |_, window, cx| {
            name.update(cx, |state, cx| state.focus(window, cx));
        });
        cx.notify();
    }

    fn goto_uri_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.uri_mode = true;
        self.status = None;
        self.step = Step::Form;
        let uri = self.uri.clone();
        cx.defer_in(window, move |_, window, cx| {
            uri.update(cx, |state, cx| state.focus(window, cx));
        });
        cx.notify();
    }

    fn can_save(&self, cx: &Context<Self>) -> bool {
        if self.name.read(cx).value().trim().is_empty() {
            return false;
        }
        if self.uri_mode {
            return !self.uri.read(cx).value().trim().is_empty();
        }
        if self.kind == DbKind::SQLite {
            // rusqlite 只支持 SQLite 3 文件格式，选 2 时不给保存
            return self.sqlite_new != 2 && !self.database.read(cx).value().trim().is_empty();
        }
        if self.kind == DbKind::Access {
            return !self.database.read(cx).value().trim().is_empty();
        }
        if self.host.read(cx).value().trim().is_empty() {
            return false;
        }
        if self.kind == DbKind::Snowflake {
            // 主机是账号标识符、端口固定走 443，不校验；但用户名和一种凭据必须齐
            if self.user.read(cx).value().trim().is_empty() {
                return false;
            }
            return if self.sf_token_auth {
                !self.password.read(cx).value().trim().is_empty()
            } else {
                !self.sf_key_path.read(cx).value().trim().is_empty()
            };
        }
        if self.kind == DbKind::Oracle {
            // 驱动只支持口令认证：用户名和「初始数据库」栏里的服务名 / SID
            // 缺一不可，留空点保存只会换来一次登录失败
            return !self.user.read(cx).value().trim().is_empty()
                && !self.database.read(cx).value().trim().is_empty()
                && self.port.read(cx).value().trim().parse::<u16>().is_ok();
        }
        if self.kind == DbKind::SqlServer {
            // SQL Server 验证必须有用户名；Windows 验证用当前账号，不拦
            if !self.windows_auth && self.user.read(cx).value().trim().is_empty() {
                return false;
            }
            if self.port.read(cx).value().trim().parse::<u16>().is_ok() {
                return true;
            }
            // 端口可以不填：主机写了 `\实例` 时端口由 SQL Browser 报，
            // 写了 `,端口` 时端口已经在主机串里
            let t = crate::sqlserver_driver::split_host(&self.host.read(cx).value());
            return t.instance.is_some() || t.port.is_some();
        }
        self.port.read(cx).value().trim().parse::<u16>().is_ok()
    }

    /// 口令行要不要摆。Snowflake 走密钥对时没有口令可填——JWT 由私钥现签，
    /// 口令栏留着只会让人误以为填了有用。
    fn shows_password_row(&self) -> bool {
        !(self.kind == DbKind::Snowflake && !self.sf_token_auth)
    }

    /// Oracle 专属小节：其它引擎返回 `None`，不往 connections.json 里塞空节。
    fn oracle_opts(&self) -> Option<OracleOpts> {
        (self.kind == DbKind::Oracle).then(|| OracleOpts { sid: self.ora_sid })
    }

    /// Snowflake 专属小节：其它引擎返回 `None`，不往 connections.json 里塞空节。
    fn snowflake_opts(&self, cx: &Context<Self>) -> Option<SnowflakeOpts> {
        (self.kind == DbKind::Snowflake).then(|| SnowflakeOpts {
            // URI 页只解析得出账号 / 用户 / 口令，带不出私钥：有连接串就当令牌
            auth: if self.sf_token_auth || self.uri_mode {
                SfAuth::Token
            } else {
                SfAuth::KeyPair
            },
            key_path: self.sf_key_path.read(cx).value().trim().to_string(),
            warehouse: self.sf_warehouse.read(cx).value().trim().to_string(),
            role: self.sf_role.read(cx).value().trim().to_string(),
        })
    }

    /// 表单 → 连接参数：「确定」和「测试连接」共用一套取字段口径。
    fn form_parts(&self, cx: &Context<Self>) -> Option<UriParts> {
        if self.uri_mode {
            return parse_uri(self.uri.read(cx).value().trim());
        }
        // Windows 验证不给用户名/密码：驱动见到空用户名就走集成认证
        let (user, password) = if self.windows_auth {
            (String::new(), String::new())
        } else {
            (
                self.user.read(cx).value().trim().to_string(),
                self.password.read(cx).value().to_string(),
            )
        };
        // 密钥对模式不摆口令栏，编辑态里残留的口令不该继续留档
        let password = if self.kind == DbKind::Snowflake && !self.sf_token_auth {
            String::new()
        } else {
            password
        };
        Some((
            self.kind,
            self.host.read(cx).value().trim().to_string(),
            self.port.read(cx).value().parse::<u16>().unwrap_or(self.kind.default_port()),
            self.database.read(cx).value().trim().to_string(),
            user,
            password,
        ))
    }

    /// 「测试连接」：按当前表单临时连一次，跑一条探针语句就走。
    /// 探针会阻塞（TCP 超时 / 认证往返），必须丢后台，否则整个窗口白屏。
    /// 不注册进驱动的连接表，也不写回列表——点了测试不保存同样不留痕。
    fn test_connection(&mut self, cx: &mut Context<Self>) {
        if self.testing {
            return;
        }
        let say = |this: &mut Self, text: String, cx: &mut Context<Self>| {
            this.status = Some(text.into());
            cx.notify();
        };
        let Some((kind, host, port, database, user, password)) = self.form_parts(cx) else {
            say(self, "无法识别的连接字符串".into(), cx);
            return;
        };
        if !crate::backend::is_real(kind) {
            say(self, "尚未接入数据库驱动，无法测试连接".into(), cx);
            return;
        }
        if matches!(kind, DbKind::SQLite | DbKind::Access) && database.trim().is_empty() {
            say(self, "请填写数据库文件路径".into(), cx);
            return;
        }
        let mut conn = Connection::new(
            String::new(),
            kind,
            host,
            port,
            database,
            user,
            password,
            "",
            false,
        );
        conn.snowflake = self.snowflake_opts(cx);
        // 约定：先把「测试中」推上屏，再去后台占线程
        self.testing = true;
        say(self, "测试中…".into(), cx);
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { crate::backend::probe(&conn) })
                .await;
            let text = match res {
                Ok(()) => "连接成功".to_string(),
                Err(e) => format!("连接失败：{e}"),
            };
            let _ = this.update(cx, |this, cx| {
                this.testing = false;
                this.status = Some(text.into());
                cx.notify();
            });
        })
        .detach();
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_save(cx) {
            return;
        }
        let name = self.name.read(cx).value().trim().to_string();
        let (kind, host, port, database, user, password) = match self.form_parts(cx) {
            Some(parts) => parts,
            None => {
                self.status = Some("无法识别的连接字符串".into());
                cx.notify();
                return;
            }
        };
        match self.mode {
            ConnDialogMode::Create | ConnDialogMode::CreateWithKind(_) => {
                let mut conn =
                    Connection::new(name, kind, host, port, database, user, password, "", false);
                conn.save_password = self.save_password;
                conn.snowflake = self.snowflake_opts(cx);
                conn.oracle = self.oracle_opts();
                self.parent.update(cx, |app, cx| {
                    app.push_connection(conn);
                    cx.notify();
                });
            }
            ConnDialogMode::Edit(ix) => {
                let sf = self.snowflake_opts(cx);
                let ora = self.oracle_opts();
                self.parent.update(cx, |app, cx| {
                    app.apply_connection_edit(
                        ix, name, kind, host, port, database, user, password, false,
                    );
                    // 引擎专属小节不在通用编辑签名里，落库后单独覆盖一次
                    if let Some(c) = app.conns.get_mut(ix) {
                        c.save_password = self.save_password;
                        c.snowflake = sf;
                        c.oracle = ora;
                    }
                    cx.notify();
                });
            }
        }
        window.remove_window();
    }

    fn title_bar(&self) -> impl IntoElement {
        let p = self.pal();
        let title = self.title_text();
        crate::ui::dialog_title(title, Some(crate::art::icon(crate::art::Glyph::Db, 14., to_hsla(p.accent))), self.dark)
    }

    fn choose(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.pal();
        let needle = self.search.read(cx).value().to_lowercase();
        let visible: Vec<usize> = (0..TILES.len())
            .filter(|ix| self.tile_visible(*ix, &needle))
            .collect();
        let recent: Vec<usize> = visible.iter().copied().filter(|ix| *ix == 0).collect();
        let me = cx.entity().clone();

        v_flex()
            .flex_1()
            .min_h_0()
            .child(
                ui::dialog_surface(self.dark)
                    .child(
                        h_flex()
                            .size_full()
                            .min_h_0()
                            .items_stretch()
                            .child(self.filters(cx))
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .min_h_0()
                                    .child(self.choose_header(&me))
                                    .child(
                                        div()
                                            .id("type-scroll")
                                            .flex_1()
                                            .min_h_0()
                                            .overflow_y_scrollbar()
                                            .child(
                                                v_flex()
                                                    .p(px(14.))
                                                    .gap(px(16.))
                                                    .when(!recent.is_empty(), |s| {
                                                        s.child(self.section(
                                                            "最近使用过的",
                                                            &recent,
                                                            cx,
                                                        ))
                                                    })
                                                    .when(visible.is_empty(), |s| {
                                                        s.child(
                                                            div()
                                                                .py(px(24.))
                                                                .text_xs()
                                                                .text_color(to_hsla(
                                                                    p.muted_foreground,
                                                                ))
                                                                .child("没有匹配的连接类型"),
                                                        )
                                                    })
                                                    .when(!visible.is_empty(), |s| {
                                                        s.child(self.section("全部", &visible, cx))
                                                    }),
                                            ),
                                    ),
                            ),
                    ),
            )
            .child(self.choose_footer(cx))
    }

    fn section(&self, title: &str, indexes: &[usize], cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.pal();
        v_flex()
            .gap(px(8.))
            .child(
                div()
                    .text_size(px(13.))
                    .text_color(to_hsla(p.foreground))
                    .child(title.to_string()),
            )
            .child(self.grid(indexes, cx))
    }

    fn grid(&self, indexes: &[usize], cx: &mut Context<Self>) -> impl IntoElement {
        if self.list_mode {
            return v_flex()
                .gap(px(1.))
                .children(indexes.iter().map(|ix| self.list_row(*ix, cx)))
                .into_any_element();
        }
        let mut rows: Vec<AnyElement> = Vec::new();
        for chunk in indexes.chunks(COLS) {
            rows.push(
                h_flex()
                    .gap(px(10.))
                    .children(chunk.iter().map(|ix| self.tile(*ix, cx)))
                    .into_any_element(),
            );
        }
        v_flex().gap(px(10.)).children(rows).into_any_element()
    }

    fn tile(&self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let p = self.pal();
        let tile = &TILES[ix];
        let enabled = tile.kind.is_some();
        let selected = self.selected == Some(ix);
        let me = cx.entity().clone();
        let me2 = me.clone();
        v_flex()
            .id(("tile", ix))
            .w(px(TILE_W))
            .h(px(TILE_H))
            .items_center()
            .justify_center()
            .gap(px(6.))
            .rounded(px(3.))
            .border_1()
            .border_color(if selected {
                to_hsla(p.accent)
            } else {
                transparent_black()
            })
            .when(selected, |s| s.bg(to_hsla(p.selection)))
            .when(!selected && enabled, {
                let hover = to_hsla(p.hover);
                move |s| s.hover(move |s| s.bg(hover))
            })
            .when(!enabled, |s| s.opacity(0.38))
            .cursor_pointer()
            .on_click(move |_, _, cx| {
                me.update(cx, |this, cx| {
                    this.choose_tile(ix);
                    cx.notify();
                });
            })
            .on_double_click(move |_, window, cx| {
                me2.update(cx, |this, cx| {
                    this.choose_tile(ix);
                    this.goto_form(window, cx);
                });
            })
            .child(db_icons::vector_tile(tile.icon, 42.))
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(to_hsla(p.foreground))
                    .child(tile.name),
            )
            .into_any_element()
    }

    fn list_row(&self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let p = self.pal();
        let tile = &TILES[ix];
        let enabled = tile.kind.is_some();
        let selected = self.selected == Some(ix);
        let me = cx.entity().clone();
        let me2 = me.clone();
        h_flex()
            .id(("type-row", ix))
            // Zed `ListItem`（Dense + inset）：行 22 高、盒外留白 4、盒内 6、
            // 圆角 4，hover / selected 两档底色
            .h(px(22.))
            .mx(px(ui::ROW_INSET))
            .px(px(ui::ROW_PAD_X))
            .gap(px(ui::CONTROL_GAP))
            .items_center()
            .rounded(px(ui::ROW_RADIUS))
            .when(selected, |s| s.bg(to_hsla(p.selection)))
            .when(!selected && enabled, {
                let hover = to_hsla(p.hover);
                move |s| s.hover(move |s| s.bg(hover))
            })
            .when(!enabled, |s| s.opacity(0.38))
            .cursor_pointer()
            .on_click(move |_, _, cx| {
                me.update(cx, |this, cx| {
                    this.choose_tile(ix);
                    cx.notify();
                });
            })
            .on_double_click(move |_, window, cx| {
                me2.update(cx, |this, cx| {
                    this.choose_tile(ix);
                    this.goto_form(window, cx);
                });
            })
            .child(db_icons::vector_tile(tile.icon, 16.))
            .child(
                div()
                    .text_size(px(ui::UI_TEXT_SIZE))
                    .text_color(to_hsla(p.foreground))
                    .child(tile.name),
            )
            .into_any_element()
    }

    fn filters(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.pal();
        let me = cx.entity().clone();
        let (filters, dark) = (self.type_filters, self.dark);
        let type_rows = TILES.iter().enumerate().map({
            let me = me.clone();
            move |(ix, tile)| {
                let me = me.clone();
                ui::checkbox(
                    ("type-filter", ix),
                    tile.name,
                    filters[ix],
                    true,
                    dark,
                    move |_, _, cx| {
                        me.update(cx, |this, cx| {
                            this.type_filters[ix] = !this.type_filters[ix];
                            cx.notify();
                        });
                    },
                )
            }
        });

        v_flex()
            .w(px(LEFT_W))
            .h_full()
            .px(px(12.))
            .py(px(10.))
            .gap(px(6.))
            .border_r(px(ui::HAIRLINE))
            .border_color(to_hsla(p.dialog_line))
            .child(self.filter_title("连接筛选"))
            .child(v_flex().gap(px(1.)).children(type_rows))
    }

    fn filter_title(&self, title: &str) -> impl IntoElement {
        let p = self.pal();
        div()
            .py(px(3.))
            .text_size(px(12.))
            .text_color(to_hsla(p.foreground))
            .child(title.to_string())
    }

    fn choose_header(&self, me: &Entity<Self>) -> impl IntoElement {
        let p = self.pal();
        let (fg, muted, border, hover) = (
            to_hsla(p.foreground),
            to_hsla(p.muted_foreground),
            to_hsla(p.border_soft),
            to_hsla(p.hover),
        );
        let toggle = |id: &'static str, icon: ZedIcon, active: bool, list: bool| {
            let me = me.clone();
            div()
                .id(id)
                .size(px(22.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(ui::RADIUS))
                .cursor_pointer()
                // 选中态用「内部填充更实」那张图表达，不铺底色（Zed 状态栏口径）。
                .when(!active, move |s| s.hover(move |s| s.bg(hover)))
                .on_click(move |_, _, cx| {
                    me.update(cx, |this, cx| {
                        this.list_mode = list;
                        cx.notify();
                    });
                })
                .child(art::icon(
                    art::Glyph::Zed(icon.for_state(active)),
                    13.,
                    if active { to_hsla(p.foreground) } else { muted },
                ))
        };

        h_flex()
            .h(px(44.))
            .px(px(14.))
            .gap(px(8.))
            .items_center()
            .border_b_1()
            .border_color(border)
            .child(
                div()
                    .text_size(px(13.))
                    .text_color(fg)
                    .child("选择一个连接类型:"),
            )
            .child(div().flex_1())
            .child(toggle("view-grid", ZedIcon::GridView, !self.list_mode, false))
            .child(toggle("view-list", ZedIcon::ListView, self.list_mode, true))
            .child(
                div()
                    .w(px(210.))
                    .child(Input::new(&self.search).h(px(24.))),
            )
    }

    fn choose_footer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let enabled = self.selected.and_then(|ix| TILES[ix].kind).is_some();
        ui::footer_bar(self.dark)
            .child(
                ui::link_button("uri", "通过 URI 新建连接...", self.dark)
                    .on_click(cx.listener(|this, _, window, cx| this.goto_uri_form(window, cx))),
            )
            .child(div().flex_1())
            .child(
                ui::primary_button_enabled("next", "下一步", self.dark, enabled, cx)
                    .on_click(cx.listener(|this, _, window, cx| this.goto_form(window, cx))),
            )
            .child(
                ui::secondary_button("cancel", "取消")
                    .on_click(|_, window, _| window.remove_window()),
            )
    }

    fn tabs(&self) -> &'static [&'static str] {
        if self.uri_mode {
            return &TABS;
        }
        match self.kind {
            DbKind::SQLite => &TABS_SQLITE,
            DbKind::Access => &TABS_ACCESS,
            _ => &TABS,
        }
    }

    /// 标签列（172）+ 控件；冒号随标签一起给出。
    fn form_line(&self, label: &'static str, control: impl IntoElement) -> Div {
        h_flex()
            .items_center()
            .child(ui::dialog_label(format!("{label}:"), self.dark, LABEL_COL_W))
            .child(control)
    }

    /// 与输入列对齐的缩进行（复选框 / 提示）。
    fn indent(&self, child: impl IntoElement) -> Div {
        h_flex()
            .items_center()
            .child(div().w(px(LABEL_COL_W)))
            .child(child)
    }

    fn browse_button(&self, cx: &mut Context<Self>) -> Button {
        ui::secondary_button("browse-db", "...")
            .h(px(BROWSE_W))
            .w(px(BROWSE_W))
            .min_w(px(BROWSE_W))
            .px(px(0.))
            .text_size(px(12.))
            .on_click(cx.listener(|this, _, window, cx| {
                // Access 只读、不能新建库文件，永远只挑现有文件
                let dialog = if this.kind == DbKind::Access {
                    rfd::AsyncFileDialog::new()
                        .set_title("选择 Access 数据库文件")
                        .add_filter("Access 数据库", &["accdb", "mdb"])
                } else {
                    rfd::AsyncFileDialog::new()
                        .set_title("选择 SQLite 数据库文件")
                        .add_filter("SQLite 数据库", &["db", "sqlite", "sqlite3"])
                };
                let set_path = |this: &mut Self,
                                window: &mut Window,
                                cx: &mut Context<Self>,
                                path: std::path::PathBuf| {
                    let text = path.display().to_string();
                    this.database
                        .update(cx, |s, cx| s.set_value(text, window, cx));
                    cx.notify();
                };
                if this.kind != DbKind::Access && this.sqlite_new != 0 {
                    let dialog = dialog.set_file_name("新建数据库.db");
                    ui::save_file(window, dialog, cx, set_path);
                } else {
                    ui::pick_file(window, dialog, cx, set_path);
                }
            }))
    }

    /// Snowflake 私钥选择：只填路径，密钥内容既不读也不落 connections.json。
    fn sf_browse_button(&self, cx: &mut Context<Self>) -> Button {
        ui::secondary_button("browse-key", "...")
            .h(px(BROWSE_W))
            .w(px(BROWSE_W))
            .min_w(px(BROWSE_W))
            .px(px(0.))
            .text_size(px(12.))
            .on_click(cx.listener(|this, _, window, cx| {
                let dialog = rfd::AsyncFileDialog::new()
                    .set_title("选择 Snowflake 私钥（未加密 PKCS#8）")
                    .add_filter("私钥", &["p8", "pem", "key"]);
                ui::pick_file(window, dialog, cx, |this, window, cx, path| {
                    let text = path.display().to_string();
                    this.sf_key_path
                        .update(cx, |s, cx| s.set_value(text, window, cx));
                    cx.notify();
                });
            }))
    }

    /// Snowflake 的「认证方式」：密钥对（官方推荐，SQL API 不认用户名 + 口令）
    /// 与现成令牌两条路，都是驱动真实现的，没有第三种选项。
    fn sf_auth_radios(&self, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex().gap(px(16.)).items_center().children(
            [(false, "密钥对（私钥文件）"), (true, "访问令牌")]
                .into_iter()
                .map(|(token, label)| {
                    ui::radio(
                        ("sf-auth", usize::from(token)),
                        label,
                        self.sf_token_auth == token,
                        true,
                        self.dark,
                        cx.listener(move |this, _, _, cx| {
                            this.sf_token_auth = token;
                            cx.notify();
                        }),
                    )
                }),
        )
    }

    /// Oracle 的「连接类型」：服务名（默认）/ SID，驱动按两种登录描述符分别拼。
    fn ora_sid_radios(&self, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex().gap(px(16.)).items_center().children(
            [(false, "服务名"), (true, "SID (instance_name)")]
                .into_iter()
                .map(|(sid, label)| {
                    ui::radio(
                        ("ora-sid", usize::from(sid)),
                        label,
                        self.ora_sid == sid,
                        true,
                        self.dark,
                        cx.listener(move |this, _, _, cx| {
                            this.ora_sid = sid;
                            cx.notify();
                        }),
                    )
                }),
        )
    }

    fn sqlite_types(&self, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex().gap(px(8.)).children((0..3u8).map(|ix| {
            ui::radio(
                ("sqlite-type", ix as usize),
                SQLITE_TYPES[ix as usize],
                self.sqlite_new == ix,
                true,
                self.dark,
                cx.listener(move |this, _, _, cx| {
                    this.sqlite_new = ix;
                    this.status = if ix == 2 {
                        Some("SQLite 2 文件格式已不再支持，请选择「新建 SQLite 3」".into())
                    } else {
                        None
                    };
                    cx.notify();
                }),
            )
        }))
    }

    /// 「验证」下拉。参考界面这一栏还有一串 Entra 方式，这里只摆驱动真能做的
    /// 两条：SQL Server 验证（用户名 + 密码）和 Windows 验证（当前 Windows 账号）。
    fn auth_select(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.pal();
        let me = cx.entity().clone();
        let windows = self.windows_auth;
        Button::new("conn-auth")
            .h(px(ui::FIELD_H))
            .w_full()
            .px(px(6.))
            .bg(to_hsla(p.background))
            .border(px(ui::HAIRLINE))
            .border_color(to_hsla(p.field_border))
            .rounded(px(ui::RADIUS))
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(to_hsla(p.foreground))
                            .child(if windows { "Windows 验证" } else { "SQL Server 验证" }),
                    )
                    .child(
                        div()
                            .text_size(px(10.))
                            .text_color(to_hsla(p.subtle_foreground))
                            .child("▾"),
                    ),
            )
            .dropdown_menu(move |menu, _, _| {
                let me_sql = me.clone();
                let me_win = me.clone();
                menu.item(
                    PopupMenuItem::new("SQL Server 验证")
                        .checked(!windows)
                        .on_click(move |_, _, cx| {
                            me_sql.update(cx, |this, cx| {
                                this.windows_auth = false;
                                cx.notify();
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new("Windows 验证")
                        .checked(windows)
                        .on_click(move |_, _, cx| {
                            me_win.update(cx, |this, cx| {
                                this.windows_auth = true;
                                cx.notify();
                            });
                        }),
                )
            })
    }

    /// 表单页：参考图的 900×700 内容区 —— 页签条、
    /// 标签列 + 428 宽输入列、底部动作栏。
    fn form(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.pal();
        let subtle = to_hsla(p.subtle_foreground);

        let mut body = v_flex()
            .w(px(FORM_W))
            .pt(px(24.))
            .child(self.form_line(
                "连接名称",
                div()
                    .w(px(WIDE_W))
                    .child(ui::field_input(&self.name, self.dark, window, cx)),
            ));

        if self.uri_mode {
            body = body.child(
                self.form_line(
                    "连接字符串",
                    div()
                        .w(px(WIDE_W))
                        .child(ui::field_input(&self.uri, self.dark, window, cx)),
                )
                .mt(px(38.)),
            );
        } else if self.kind == DbKind::SQLite {
            body = body
                .child(
                    h_flex()
                        .items_start()
                        .mt(px(38.5))
                        .child(ui::dialog_label("类型:", self.dark, LABEL_COL_W))
                        .child(self.sqlite_types(cx)),
                )
                .child(
                    self.form_line(
                        "数据库文件",
                        h_flex()
                            .items_center()
                            .gap(px(4.))
                            .w(px(WIDE_W + 4. + BROWSE_W))
                            .child(
                                div()
                                    .w(px(WIDE_W))
                                    .child(ui::field_input(&self.database, self.dark, window, cx)),
                            )
                            .child(self.browse_button(cx)),
                    )
                    .mt(px(5.5)),
                )
                .child(
                    self.form_line(
                        "用户名",
                        div()
                            .w(px(MID_W))
                            .child(ui::field_input(&self.user, self.dark, window, cx)),
                    )
                    .mt(px(8.)),
                )
                .child(
                    self.form_line(
                        "密码",
                        div()
                            .w(px(MID_W))
                            .child(ui::field_input(&self.password, self.dark, window, cx)),
                    )
                    .mt(px(8.)),
                )
                .child(
                    self.indent(ui::checkbox(
                        "save-password",
                        "保存密码",
                        self.save_password,
                        true,
                        self.dark,
                        cx.listener(|this, _, _, cx| {
                            this.save_password = !this.save_password;
                            cx.notify();
                        }),
                    ))
                    .mt(px(10.)),
                );
        } else if self.kind == DbKind::Access {
            // Access 只读：只挑现有的库文件；密码只给加密库用
            body = body
                .child(
                    self.form_line(
                        "数据库文件",
                        h_flex()
                            .items_center()
                            .gap(px(4.))
                            .w(px(WIDE_W + 4. + BROWSE_W))
                            .child(
                                div()
                                    .w(px(WIDE_W))
                                    .child(ui::field_input(&self.database, self.dark, window, cx)),
                            )
                            .child(self.browse_button(cx)),
                    )
                    .mt(px(38.5)),
                )
                .child(
                    self.form_line(
                        "密码",
                        div()
                            .w(px(MID_W))
                            .child(ui::field_input(&self.password, self.dark, window, cx)),
                    )
                    .mt(px(8.)),
                )
                .child(
                    self.indent(ui::checkbox(
                        "save-password",
                        "保存密码",
                        self.save_password,
                        true,
                        self.dark,
                        cx.listener(|this, _, _, cx| {
                            this.save_password = !this.save_password;
                            cx.notify();
                        }),
                    ))
                    .mt(px(10.)),
                );
        } else {
            body = body
                .child(
                    self.form_line(
                        "主机",
                        div()
                            .w(px(WIDE_W))
                            .child(ui::field_input(&self.host, self.dark, window, cx)),
                    )
                    .mt(px(38.)),
                )
                // SQL Server 的常规页不摆端口框：命名实例的端口由 SQL Browser 报，
                // 要钉死端口写在主机里（`主机,端口`），与参考界面一致。
                .when(self.kind != DbKind::SqlServer, |s| {
                    s.child(
                        self.form_line(
                            "端口",
                            div()
                                .w(px(MID_W))
                                .child(ui::field_input(&self.port, self.dark, window, cx)),
                        )
                        .mt(px(8.)),
                    )
                })
                .child(
                    self.form_line(
                        "初始数据库",
                        div()
                            .w(px(WIDE_W))
                            .child(ui::field_input(&self.database, self.dark, window, cx)),
                    )
                    .mt(px(8.)),
                )
                // 同一个填法在服务名与 SID 之间含义不同，得让用户指明白
                .when(self.kind == DbKind::Oracle, |s| {
                    s.child(
                        self.form_line(
                            "连接类型",
                            div().w(px(WIDE_W)).child(self.ora_sid_radios(cx)),
                        )
                        .mt(px(8.)),
                    )
                })
                .when(self.kind == DbKind::SqlServer, |s| {
                    s.child(
                        self.form_line(
                            "验证",
                            div().w(px(WIDE_W)).child(self.auth_select(cx)),
                        )
                        .mt(px(8.)),
                    )
                })
                // Windows 验证用当前 Windows 账号，没有用户名/密码可填
                .when(!self.windows_auth, |s| {
                    s.child(
                        self.form_line(
                            "用户名",
                            div()
                                .w(px(MID_W))
                                .child(ui::field_input(&self.user, self.dark, window, cx)),
                        )
                        .mt(px(8.)),
                    )
                })
                // Snowflake 的 SQL API 只认密钥对签出的 JWT 或现成令牌，
                // 这两栏（外加仓库 / 角色）是驱动真会发出去的参数
                .when(self.kind == DbKind::Snowflake, |s| {
                    s.child(
                        self.form_line(
                            "认证方式",
                            div().w(px(WIDE_W)).child(self.sf_auth_radios(cx)),
                        )
                        .mt(px(8.)),
                    )
                    .when(!self.sf_token_auth, |s| {
                        s.child(
                            self.form_line(
                                "私钥文件",
                                h_flex()
                                    .items_center()
                                    .gap(px(4.))
                                    .w(px(WIDE_W + 4. + BROWSE_W))
                                    .child(
                                        div()
                                            .w(px(WIDE_W))
                                            .child(ui::field_input(
                                                &self.sf_key_path,
                                                self.dark,
                                                window,
                                                cx,
                                            )),
                                    )
                                    .child(self.sf_browse_button(cx)),
                            )
                            .mt(px(8.)),
                        )
                    })
                    .child(
                        self.form_line(
                            "计算仓库",
                            div()
                                .w(px(WIDE_W))
                                .child(ui::field_input(&self.sf_warehouse, self.dark, window, cx)),
                        )
                        .mt(px(8.)),
                    )
                    .child(
                        self.form_line(
                            "角色",
                            div()
                                .w(px(WIDE_W))
                                .child(ui::field_input(&self.sf_role, self.dark, window, cx)),
                        )
                        .mt(px(8.)),
                    )
                })
                .when(!self.windows_auth && self.shows_password_row(), |s| {
                    s.child(
                        self.form_line(
                            if self.kind == DbKind::Snowflake {
                                "访问令牌"
                            } else {
                                "密码"
                            },
                            div()
                                .w(px(MID_W))
                                .child(ui::field_input(&self.password, self.dark, window, cx)),
                        )
                        .mt(px(8.)),
                    )
                    .child(
                        self.indent(ui::checkbox(
                            "save-password",
                            "保存密码",
                            self.save_password,
                            true,
                            self.dark,
                            cx.listener(|this, _, _, cx| {
                                this.save_password = !this.save_password;
                                cx.notify();
                            }),
                        ))
                        .mt(px(10.)),
                    )
                });
        }

        body = body.child(
            self.indent(
                div()
                    .h(px(18.))
                    .flex()
                    .items_center()
                    .text_size(px(12.))
                    .text_color(subtle)
                    .when_some(self.status.clone(), |s, text| s.child(text)),
            )
            .mt(px(6.)),
        );

        v_flex()
            .flex_1()
            .min_h_0()
            .child(ui::page_tabs(self.tabs(), 0, self.dark))
            .child(
                ui::dialog_surface(self.dark)
                    .child(v_flex().w_full().items_center().child(body)),
            )
            .child(self.form_footer(cx))
    }

    /// 表单页底部动作栏：左边测试连接 / URI，右边上一步 / 确定 / 取消。
    fn form_footer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let can_save = self.can_save(cx);
        ui::footer_bar(self.dark)
            .child(
                ui::secondary_button("test", "测试连接")
                    .w(px(148.))
                    .disabled(self.testing)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.test_connection(cx);
                    })),
            )
            .child(
                ui::secondary_button("uri", "URI...")
                    .on_click(cx.listener(|this, _, window, cx| this.goto_uri_form(window, cx))),
            )
            .child(div().flex_1())
            // 编辑态与「扩展」页按类型直开的表单都没有类型选择这一步，不留「上一步」的死键
            .when(matches!(self.mode, ConnDialogMode::Create), |s| {
                s.child(
                    ui::secondary_button("back", "上一步").on_click(cx.listener(
                        |this, _, _, cx| {
                            this.step = Step::Choose;
                            cx.notify();
                        },
                    )),
                )
            })
            .child(
                ui::primary_button_enabled("ok", "确定", self.dark, can_save, cx)
                    .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
            )
            .child(
                ui::secondary_button("cancel-form", "取消")
                    .on_click(|_, window, _| window.remove_window()),
            )
    }
}

impl Render for NewConnectionDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_title(window);
        // 建窗时设过的红绿灯位置会被 AppKit 首次上屏的重排顶回去，激活后补设一次。
        if !self.tl_aligned && window.is_window_active() {
            self.tl_aligned = true;
            crate::ui::reapply_traffic_lights(window, ui::TITLE_H);
        }
        let p = self.pal();
        v_flex()
            .size_full()
            .bg(to_hsla(p.chrome))
            .text_color(to_hsla(p.foreground))
            .child(self.title_bar())
            .child(match self.step {
                Step::Choose => self.choose(cx).into_any_element(),
                Step::Form => self.form(window, cx).into_any_element(),
            })
    }
}

/// 纯色方块 + 双字母缩写：正式品牌图标要按官方素材接入，先用可辨识的占位。
type UriParts = (DbKind, String, u16, String, String, String);

fn parse_uri(raw: &str) -> Option<UriParts> {
    let (scheme, rest) = raw.split_once("://")?;
    let kind = match scheme.to_ascii_lowercase().as_str() {
        "mysql" => DbKind::MySql,
        "mariadb" => DbKind::MariaDb,
        "postgres" | "postgresql" => DbKind::PostgreSql,
        "sqlserver" | "mssql" => DbKind::SqlServer,
        "mongodb" => DbKind::MongoDb,
        "redis" => DbKind::Redis,
        "clickhouse" => DbKind::ClickHouse,
        // 连接串只带得出账号 / 用户 / 令牌：私钥那一路必须回表单填
        "snowflake" => DbKind::Snowflake,
        _ => return None,
    };
    let (credentials, location) = match rest.rsplit_once('@') {
        Some((credentials, location)) => (Some(credentials), location),
        None => (None, rest),
    };
    let (authority, database) = match location.split_once('/') {
        Some((authority, database)) => (authority, database),
        None => (location, ""),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, port.parse::<u16>().ok()?),
        None => (authority, kind.default_port()),
    };
    if host.is_empty() {
        return None;
    }
    let (user, password) = match credentials {
        Some(credentials) => match credentials.split_once(':') {
            Some((user, password)) => (user.to_string(), password.to_string()),
            None => (credentials.to_string(), String::new()),
        },
        None => (kind.default_user().to_string(), String::new()),
    };
    Some((
        kind,
        host.to_string(),
        port,
        database.to_string(),
        user,
        password,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui_test_support::{isolate_store, open_app};
    use gpui_kit::TestAppContext;
    use gpui_kit::test::TestWindowExt;

    // 显式引回标准 test 宏：`use super::*` 会把 gpui 的同名 test 宏带进作用域
    use core::prelude::v1::test;

    #[gpui_kit::test]
    fn new_connection_dialog_closes_on_escape(cx: &mut TestAppContext) {
        isolate_store("connesc");
        let (_main, app) = open_app(cx);
        let handle = cx
            .update(|cx| {
                open_new_connection(app, false, cx);
                cx.windows().last().copied()
            })
            .expect("connection window opened");
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.press("escape", cx);
        })
        .unwrap();
        assert_eq!(cx.windows().len(), 1, "Esc 关连接窗");
    }
}
