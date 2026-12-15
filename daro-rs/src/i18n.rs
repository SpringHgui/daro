//! i18n 地基：当前语言的全局状态 + zh/en 翻译表 + `t!` 宏。
//!
//! 设计取舍：
//! - 语言是**全局静态**（与 `palette::active()`、`sql_highlight::set_dark` 同一套全局约定）。
//!   渲染层深处直接用 `t!("key")` 读，不必把 `cx` / `Lang` 一路透传。切换语言后重绘即可生效。
//! - 翻译表用 `match key -> (zh, en)`，编译期展开、零依赖、零运行期哈希；键名冲突时 `match`
//!   重复臂会直接编译报错，天然防止漏改 / 重名。
//! - 带参用 `{0}`/`{1}` 位置占位，`t!("k", a, b)` 逐位替换（不做命名占位，够用且简单）。
//! - **未收录的键**原样返回键名本身（`t!("nope")` → "nope"），漏译在界面上肉眼可见，方便排查；
//!   单测断言「已登记的键 zh/en 都非空且互不相同」防回归。
//!
//! 本轮只接入「结构同步 / 数据传输」两个对话框的外壳文案（标题、按钮、标签、页签、状态），
//! 全仓其它界面与运行期拼接的动态提示是后续迭代。

use std::cell::Cell;
use std::sync::{Mutex, MutexGuard};

/// 跨用例串行化「会改全局语言」的测试：虽然是线程本地，同一测试内多次 set 仍需有序，
/// 且个别 harness 可能在共享执行器上跑；持锁 + 钉死语言双保险。非测试路径不需要它。
static LANG_LOCK: Mutex<()> = Mutex::new(());

pub fn lock_lang() -> MutexGuard<'static, ()> {
    LANG_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// 支持的语言。新增档位时同步扩 `code()` / `from_code()` 与 `entry()`。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lang {
    Chinese,
    English,
}

impl Lang {
    pub fn code(self) -> &'static str {
        match self {
            Lang::Chinese => "zh",
            Lang::English => "en",
        }
    }
    pub fn from_code(s: &str) -> Option<Lang> {
        match s.trim().to_ascii_lowercase().as_str() {
            "zh" | "zh-cn" | "zh_hans" | "chinese" | "中文" => Some(Lang::Chinese),
            "en" | "en-us" | "english" => Some(Lang::English),
            _ => None,
        }
    }
}

/// 当前语言。线程本地（0 = Chinese, 1 = English）：UI 都在主线程渲染，主线程 set 一次即全局生效；
/// 并行测试各在自己的线程，翻语言互不串台（进程级静态会被别的用例读到）。默认中文。
thread_local! {
    static LANG: Cell<u8> = const { Cell::new(0) };
}

pub fn lang() -> Lang {
    match LANG.with(|c| c.get()) {
        1 => Lang::English,
        _ => Lang::Chinese,
    }
}

/// 设置当前语言（启动读存档时、或用户在菜单里切换时调用）。
pub fn set_lang(l: Lang) {
    LANG.with(|c| c.set(if l == Lang::English { 1 } else { 0 }));
}

/// 取一个键在指定语言下的串。未登记返回 `None`。
fn entry_lang(key: &str, l: Lang) -> Option<&'static str> {
    let (zh, en) = entry(key)?;
    Some(match l {
        Lang::Chinese => zh,
        Lang::English => en,
    })
}

/// 按当前语言取串；未登记返回键名本身（漏译肉眼可见）。
pub fn t(key: &str) -> String {
    entry_lang(key, lang()).unwrap_or(key).to_string()
}

/// 带参：把模板里的 `{0}`/`{1}`… 依次换成实参。
pub fn t_args(key: &str, args: &[&dyn std::fmt::Display]) -> String {
    let tmpl = entry_lang(key, lang()).unwrap_or(key);
    let mut out = tmpl.to_string();
    for (i, a) in args.iter().enumerate() {
        out = out.replace(&format!("{{{i}}}"), &a.to_string());
    }
    out
}

/// 翻译表：`键 → (中文, English)`。结构同步（`sc.`）与数据传输（`dt.`）两个对话框的外壳。
fn entry(key: &str) -> Option<(&'static str, &'static str)> {
    Some(match key {
        // ── 通用 ──
        "common.close" => ("关闭", "Close"),
        "common.cancel" => ("取消", "Cancel"),
        "common.connection" => ("连接", "Connection"),
        "common.database" => ("数据库", "Database"),
        "common.schema" => ("模式", "Schema"),
        "common.table" => ("表", "Table"),

        // ── 数据传输对话框 ──
        "dt.title" => ("数据传输", "Data Transfer"),
        "dt.source" => ("源", "Source"),
        "dt.target" => ("目标", "Target"),
        "dt.pick_conn" => ("选择连接", "Select connection"),
        "dt.pick_db" => ("选择数据库", "Select database"),
        "dt.pick_schema" => ("选择模式（可留默认）", "Select schema (optional)"),
        "dt.pick_table" => ("选择表", "Select table"),
        "dt.none_pick_higher" => ("（无 / 先选上级）", "(none / pick a higher level first)"),
        "dt.truncate" => ("传输前清空目标表", "Truncate target table before transfer"),
        "dt.create_if_missing" => ("目标表不存在时按源结构自动建表", "Auto-create target table from source if missing"),
        "dt.hint" => (
            "把源表的数据行搬到目标表（按列名匹配，目标表需已存在）。",
            "Copy rows from the source table to the target table (matched by column name; the target must already exist).",
        ),
        "dt.start" => ("开始传输", "Start Transfer"),
        "dt.transferring" => ("传输中…", "Transferring…"),
        "dt.progress" => ("传输中… {0}/{1}", "Transferring… {0}/{1}"),
        "dt.done" => ("完成：读 {0} 行，写 {1} 行，{2} 批，列 [{3}]", "Done: read {0} rows, wrote {1} rows, {2} batches, columns [{3}]"),
        "dt.need_conns" => ("请选择源与目标连接", "Choose both a source and a target connection"),
        "dt.need_all" => ("请选满源库 / 源表 / 目标库 / 目标表", "Pick source db / table and target db / table"),
        "dt.no_src_driver" => ("源连接没有可用查询驱动", "The source connection has no query driver"),
        "dt.no_dst_driver" => ("目标连接没有可用查询驱动", "The target connection has no query driver"),

        // ── 结构同步对话框 ──
        "sc.title" => ("结构同步", "Schema Sync"),
        "sc.source_of" => ("源（同步自）", "Source (sync from)"),
        "sc.target_to" => ("目标（同步到）", "Target (sync to)"),
        "sc.save_profile" => ("保存配置文件", "Save Profile"),
        "sc.load_profile" => ("加载配置文件", "Load Profile"),
        "sc.options" => ("选项", "Options"),
        "sc.status" => ("状态", "Status"),
        "sc.compare" => ("比较", "Compare"),
        "sc.prev" => ("上一步", "Back"),
        "sc.recompare" => ("重新比较", "Re-compare"),
        "sc.next" => ("下一步", "Next"),
        "sc.start" => ("开始", "Start"),
        "sc.tab_ddl" => ("DDL 比较", "DDL Diff"),
        "sc.tab_script" => ("部署脚本", "Deployment Script"),
        "sc.tab_log" => ("消息日志", "Messages"),
        "sc.group_by_op" => ("按操作分组", "Group by Operation"),
        "sc.group_by_cat" => ("按对象类型分组", "Group by Object Type"),
        "sc.op_change" => ("要修改的对象", "Objects to Alter"),
        "sc.op_create" => ("要创建的对象", "Objects to Create"),
        "sc.op_drop" => ("要删除的对象", "Objects to Drop"),
        "sc.op_none" => ("无操作", "No Change"),
        "sc.col_source" => ("源对象", "Source Object"),
        "sc.col_op" => ("操作", "Operation"),
        "sc.col_target" => ("目标对象", "Target Object"),
        "sc.filter_objects" => ("筛选对象", "Filter objects"),
        "sc.copy_script" => ("复制脚本", "Copy Script"),
        "sc.copied" => ("已复制", "Copied"),
        "sc.info" => ("信息", "Information"),
        "sc.info_cloud" => ("云名称", "Cloud"),
        "sc.info_project" => ("项目名称", "Project"),
        "sc.info_type" => ("连接类型", "Connection type"),
        "sc.info_name" => ("连接名称", "Connection name"),
        "sc.info_host" => ("主机", "Host"),
        "sc.info_port" => ("端口", "Port"),
        "sc.info_server_ver" => ("服务器版本", "Server version"),
        "sc.field_conn" => ("连接:", "Connection:"),
        "sc.field_db" => ("数据库:", "Database:"),
        "sc.field_schema" => ("模式:", "Schema:"),
        "sc.executing" => ("执行中…", "Running…"),
        "sc.cat.table" => ("表", "Tables"),
        "sc.cat.view" => ("视图", "Views"),
        "sc.cat.matview" => ("实体化视图", "Materialized views"),
        "sc.cat.func" => ("函数", "Functions"),
        "sc.cat.proc" => ("存储过程", "Procedures"),
        "sc.cat.trigger" => ("触发器", "Triggers"),

        _ => return None,
    })
}

/// 登记的所有键（供单测遍历，确保 zh/en 都已填且不同）。
pub fn all_keys() -> &'static [&'static str] {
    &[
        "common.close", "common.cancel", "common.connection", "common.database", "common.schema", "common.table",
        "dt.title", "dt.source", "dt.target", "dt.pick_conn", "dt.pick_db", "dt.pick_schema", "dt.pick_table",
        "dt.none_pick_higher", "dt.truncate", "dt.create_if_missing", "dt.hint", "dt.start", "dt.transferring",
        "dt.progress", "dt.done", "dt.need_conns", "dt.need_all", "dt.no_src_driver", "dt.no_dst_driver",
        "sc.title", "sc.source_of", "sc.target_to", "sc.save_profile", "sc.load_profile", "sc.options", "sc.status",
        "sc.compare", "sc.prev", "sc.recompare", "sc.next", "sc.start", "sc.tab_ddl", "sc.tab_script", "sc.tab_log",
        "sc.group_by_op", "sc.group_by_cat", "sc.op_change", "sc.op_create", "sc.op_drop", "sc.op_none",
        "sc.col_source", "sc.col_op", "sc.col_target", "sc.filter_objects", "sc.copy_script", "sc.copied",
        "sc.info", "sc.info_cloud", "sc.info_project", "sc.info_type", "sc.info_name", "sc.info_host",
        "sc.info_port", "sc.info_server_ver",
        "sc.field_conn", "sc.field_db", "sc.field_schema", "sc.executing",
        "sc.cat.table", "sc.cat.view", "sc.cat.matview", "sc.cat.func", "sc.cat.proc", "sc.cat.trigger",
    ]
}

/// `t!("key")` 取当前语言串；`t!("key", a, b)` 用 `{0}`/`{1}` 位置占位格式化。
#[macro_export]
macro_rules! t {
    ($key:expr) => {
        $crate::i18n::t($key)
    };
    ($key:expr, $($arg:expr),+ $(,)?) => {
        $crate::i18n::t_args($key, &[$(&$arg as &dyn ::std::fmt::Display),+])
    };
}

// ── 中文即键的「就地翻译」：给已有中文串套 L!，中文态原样返回、英文态查 zh→en 表 ──
//
// 为什么用「中文原文当键」而不是给每句起英文 id：主界面 / 菜单已有几百条硬编码中文，
// 逐条改成 `t!("menu.file")` 面太大且易和「按中文标签匹配的 UI 测试」打架。`L!("文件")`
// 在中文态**字节级原样返回**（测试零风险），英文态查一张 zh→en 表；表里没有的原样返回
// （动态内容——用户查询名、对象名——本就不该译）。配合在 helper 层（`mi`/`sub`/…）套一次，
// 整棵菜单树一次接入，不必逐调用点改。

/// `L!("中文")` / `L!("…{0}", x)`：当前中文则原样（或替换占位后）返回；英文则查表翻译，
/// 查不到保持原样。占位仍用 `{0}`/`{1}`。
#[macro_export]
macro_rules! L {
    ($zh:expr) => {
        $crate::i18n::tr_cn($zh)
    };
    ($zh:expr, $($arg:expr),+ $(,)?) => {
        $crate::i18n::tr_cn_args($zh, &[$(&$arg as &dyn ::std::fmt::Display),+])
    };
}

/// 中文态原样返回；英文态查 zh→en 表，缺词原样。
pub fn tr_cn(zh: impl Into<String>) -> String {
    let zh = zh.into();
    if lang() == Lang::Chinese {
        return zh;
    }
    en_of(&zh).map(str::to_string).unwrap_or(zh)
}

/// 带占位的 `tr_cn`：先按中文模板替换 `{0}`…，再决定是否翻译模板。
/// 英文表里同名条目应自带同样的 `{0}` 占位。
pub fn tr_cn_args(zh: &str, args: &[&dyn std::fmt::Display]) -> String {
    let tmpl: String = if lang() == Lang::Chinese {
        zh.to_string()
    } else {
        en_of(zh).map(str::to_string).unwrap_or_else(|| zh.to_string())
    };
    let mut out = tmpl;
    for (i, a) in args.iter().enumerate() {
        out = out.replace(&format!("{{{i}}}"), &a.to_string());
    }
    out
}

/// zh → en 查询表（就地翻译用）。菜单 / 主界面 / 常用动态提示集中在此，避免遗漏时英文界面夹中文。
fn en_of(zh: &str) -> Option<&'static str> {
    Some(match zh {
        // 顶部菜单名
        "文件" => "File", "编辑" => "Edit", "查看" => "View", "工具" => "Tools",
        "窗口" => "Window", "帮助" => "Help", "表" => "Table", "查询" => "Query",
        "格式" => "Format", "收藏夹" => "Favorites",
        // 应用菜单
        "关于 daro-rs" => "About daro-rs", "检查更新..." => "Check for Updates...",
        "设置..." => "Settings...", "主题..." => "Theme...", "扩展..." => "Extensions...",
        "图标主题" => "Icon Theme", "面板布局" => "Pane Layout", "显示导航窗格" => "Show Navigation Pane",
        "显示信息窗格" => "Show Info Pane", "重置面板宽度" => "Reset Pane Width",
        "服务" => "Services", "隐藏 daro-rs" => "Hide daro-rs", "隐藏其他" => "Hide Others",
        "显示全部" => "Show All", "退出 daro-rs" => "Quit daro-rs",
        // 文件
        "新建项目..." => "New Project...", "新建连接..." => "New Connection...", "新建" => "New",
        "视图" => "View", "函数" => "Function", "使用 URI 打开..." => "Open with URI...",
        "打开文件" => "Open File", "项目..." => "Project...", "连接..." => "Connection...",
        "SQL 文件..." => "SQL File...", "运行 SQL 文件..." => "Run SQL File...",
        "打开最近使用过的" => "Open Recent", "保存" => "Save", "另存为..." => "Save As...",
        "另存为外部文件..." => "Save As External File...", "导出结果..." => "Export Result...",
        "导入连接..." => "Import Connections...", "导出连接..." => "Export Connections...",
        "管理云..." => "Manage Cloud...", "关闭窗口" => "Close Window", "关闭选项卡" => "Close Tab",
        "（暂无最近使用过的查询）" => "(no recent queries)",
        // 编辑
        "复制" => "Copy", "粘贴" => "Paste", "全选" => "Select All", "撤消" => "Undo",
        "重做" => "Redo", "剪切" => "Cut", "含引号复制" => "Copy with Quotes",
        "单引号 '…'" => "Single quotes '…'", "双引号 \"…\"" => "Double quotes \"…\"",
        "反引号 `…`" => "Backticks `…`", "从剪贴板堆栈粘贴" => "Paste from Clipboard History",
        "线条" => "Lines", "选择当前语句" => "Select Current Statement", "查找" => "Find",
        "查找下一个" => "Find Next", "替换" => "Replace", "代码补全" => "Code Completion",
        "显示代码补全" => "Show Completions", "创建片段" => "Create Snippet",
        // 查看
        "导航窗格" => "Navigation Pane", "信息窗格" => "Info Pane", "隐藏连接组" => "Hide Connection Groups",
        "仅显示活跃对象" => "Show Active Objects Only", "在顶部显示筛选" => "Show Filter on Top",
        "常规" => "General", "代码段" => "Code", "标识符" => "Identifiers", "AI 对话" => "AI Chat",
        "列表" => "List", "详细信息" => "Details", "ER 图表" => "ER Diagram",
        "隐藏对象组" => "Hide Object Groups", "排序" => "Sort", "选择列" => "Choose Columns",
        "显示隐藏的项目" => "Show Hidden Items", "显示表配置文件" => "Show Table Config Files",
        "显示" => "Display", "在网格中显示备注" => "Show Comments in Grid",
        "在网格中显示图像" => "Show Images in Grid", "冻结列" => "Freeze Column",
        "解除所有冻结列" => "Unfreeze All Columns", "设置列宽" => "Set Column Width",
        "设置行高" => "Set Row Height",
        // 工具
        "数据传输..." => "Data Transfer...", "数据生成..." => "Data Generator...",
        "数据脱敏..." => "Data Masking...", "数据字典..." => "Data Dictionary...",
        "数据同步..." => "Data Sync...", "结构同步..." => "Schema Sync...",
        "命令列界面..." => "Command Line Interface...", "服务器监控" => "Server Monitor",
        "在数据库或模式中查找..." => "Find in Database or Schema...", "历史日志..." => "History Log...",
        "选项..." => "Options...", "语言 / Language" => "Language",
        "（子菜单内容待截图核对）" => "(submenu content pending screenshot)",
        // 表 / 查询菜单常见
        "刷新" => "Refresh", "提交事务" => "Commit Transaction", "回滚事务" => "Rollback Transaction",
        "运行" => "Run", "停止" => "Stop", "运行当前语句" => "Run Current Statement",
        "美化 SQL" => "Prettify SQL", "说明执行计划" => "Explain Plan",
        "继续遇错执行" => "Continue on Error",
        // 收藏夹 / 帮助
        "收藏夹" => "Favorites", "添加到收藏夹" => "Add to Favorites",
        "清除收藏夹" => "Clear Favorites", "清空所有收藏夹" => "Clear All Favorites",
        "联机帮助" => "Online Help", "提交反馈" => "Send Feedback",
        // 结构同步运行时
        "请先为源和目标各选好数据库（PostgreSQL 还要选模式）" => "Pick a database for both source and target (a schema too on PostgreSQL).",
        "源和目标必须是同一种数据库引擎" => "Source and target must be the same engine.",
        "源与目标是同一个库，换个目标再比较" => "Source and target are the same database — pick a different target.",
        "该连接没有可用的查询驱动" => "This connection has no query driver available.",
        "请至少勾选一类要比较的对象" => "Tick at least one object category to compare.",
        "目标库信息已失效，请重新比较" => "Target info is stale; re-run the comparison.",
        "目标连接没有可用的查询驱动" => "The target connection has no query driver available.",
        "没有要执行的语句：先在比较页勾选对象" => "No statements to run: tick objects in the compare page first.",
        "部署有失败语句：{0}" => "Deployment stopped at a failed statement: {0}",
        "部署完成：{0} 条语句，{1} ms" => "Deployment done: {0} statements, {1} ms.",
        "先把源和目标选好再保存配置文件" => "Pick source and target first before saving a profile.",
        "比较中… {0}/{1}" => "Comparing… {0}/{1}",
        "比较中…" => "Comparing…",
        "脚本只供复核，daro 不会自动执行；数据不参与比较。" => "The script is for review; daro will not run it. Data is not compared.",
        "没有勾选要部署的对象：回到比较页勾选后再来。" => "No objects checked; go back to the compare page and tick some.",
        "读取数据库清单失败：{0}" => "Failed to list databases: {0}",
        "读取模式清单失败：{0}" => "Failed to list schemas: {0}",
        "已取消" => "Cancelled",
        // 数据传输运行时
        "源表与目标表没有同名可匹配的列" => "Source and target tables share no column names to match.",
        "读不到目标表列信息：{0}" => "Could not read target column info: {0}",
        "目标表不存在且按源建表失败：{0}" => "Target table missing and auto-create failed: {0}",
        "自动建目标表失败：{0}" => "Auto-creating the target table failed: {0}",
        "源查询没有返回结果集" => "Source query returned no result set",
        "读不到目标表列信息（表可能不存在）" => "Could not read target column info (table may not exist)",

        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_registered_key_has_distinct_zh_and_en() {
        for k in all_keys() {
            let (zh, en) = entry(k).unwrap_or_else(|| panic!("键 {k} 在 all_keys 里但 entry 没有"));
            assert!(!zh.is_empty() && !en.is_empty(), "{k} 有空串");
            assert_ne!(zh, en, "{k} 中英相同（多半漏译）");
        }
    }

    #[test]
    fn switching_language_changes_lookup() {
        let _g = lock_lang();
        let prev = lang();
        set_lang(Lang::Chinese);
        assert_eq!(t("sc.title"), "结构同步");
        set_lang(Lang::English);
        assert_eq!(t("sc.title"), "Schema Sync");
        set_lang(prev);
    }

    #[test]
    fn positional_args_are_substituted() {
        let _g = lock_lang();
        let prev = lang();
        set_lang(Lang::Chinese);
        assert_eq!(t_args("dt.progress", &[&"3", &"5".to_string()]), "传输中… 3/5");
        assert_eq!(
            t_args("dt.done", &[&10, &10, &2, &"id, name".to_string()]),
            "完成：读 10 行，写 10 行，2 批，列 [id, name]"
        );
        set_lang(prev);
    }

    #[test]
    fn unknown_key_falls_back_to_itself() {
        let _g = lock_lang();
        let prev = lang();
        set_lang(Lang::English);
        assert_eq!(t("not.a.real.key"), "not.a.real.key");
        set_lang(prev);
    }

    #[test]
    fn lang_code_roundtrip() {
        assert_eq!(Lang::from_code("en-US"), Some(Lang::English));
        assert_eq!(Lang::from_code(" zh ").map(|l| l.code()), Some("zh"));
        assert_eq!(Lang::from_code("fr"), None);
    }

    #[test]
    fn tr_cn_is_byte_identical_passthrough_in_chinese() {
        // 中文态必须原样返回（UI 测试按中文标签匹配，绝不能被改动）。
        let _g = lock_lang();
        let prev = lang();
        set_lang(Lang::Chinese);
        assert_eq!(tr_cn("文件"), "文件");
        assert_eq!(tr_cn("用户自定义查询名"), "用户自定义查询名");
        set_lang(prev);
    }

    #[test]
    fn tr_cn_translates_known_and_passes_through_unknown_in_english() {
        let _g = lock_lang();
        let prev = lang();
        set_lang(Lang::English);
        assert_eq!(tr_cn("文件"), "File");
        assert_eq!(tr_cn("结构同步..."), "Schema Sync...");
        // 表外内容（用户查询名等动态串）原样透传，不被误译。
        assert_eq!(tr_cn("我的查询 X"), "我的查询 X");
        set_lang(prev);
    }
}
