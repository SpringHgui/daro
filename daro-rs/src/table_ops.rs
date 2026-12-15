//! 表 / 视图右键菜单的 DDL：语句拼装与文案。
//!
//! 各方言的引用符与「库 / 模式」限定名一律问 [Target]（它已经知道自己是
//! SQLite 的 ATTACH 库名、PG 的模式名还是 MySQL 的库名），这里只管动词本身。
//! 文案与关键字都按 [ObjKind] 出，表菜单和视图菜单因此共用同一条链路。

use crate::backend::Target;
use crate::mock::DbKind;

/// DDL 动的是哪一类对象。目录分类下标里有可执行 DDL 通路的对象。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjKind {
    Table,
    View,
    /// 实体化视图（仅 PostgreSQL 有该分类）：有自己的物化数据，但无逐行
    /// DELETE / TRUNCATE 语义，只支持删除与改名。
    MaterializedView,
}

impl ObjKind {
    /// 分类下标 → 对象类型；函数 / 查询等还没有 DDL 通路，给 None 让上层置灰。
    pub fn from_cat(k: usize) -> Option<Self> {
        match k {
            0 => Some(ObjKind::Table),
            1 => Some(ObjKind::View),
            2 => Some(ObjKind::MaterializedView),
            _ => None,
        }
    }

    /// 文案里的名词：「删除表」/「删除视图」/「删除实体化视图」、「新表名」等。
    pub fn noun(self) -> &'static str {
        match self {
            ObjKind::Table => "表",
            ObjKind::View => "视图",
            ObjKind::MaterializedView => "实体化视图",
        }
    }
}

/// 对象上可执行的四种结构 / 数据操作。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableOp {
    /// DROP TABLE / DROP VIEW
    Drop,
    /// DELETE FROM ——参考界面的「清空表」，逐行删除，触发器照走、自增计数不动
    Clear,
    /// TRUNCATE TABLE —— 整表清空并复位自增；SQLite 无该语法，退成 DELETE FROM
    Truncate,
    /// ALTER TABLE … RENAME TO（MySQL 走 RENAME TABLE）
    Rename,
}

impl TableOp {
    /// 这一项在该类对象上到底做不做得了：视图没有自己的数据本体，清空 / 截断
    /// 无从谈起；改名各家都不认 `ALTER TABLE`（SQLite 实测直接回 `view vw may
    /// not be altered`，PG 要 `ALTER VIEW`、MySQL 能不能用 `RENAME TABLE` 没有
    /// 实测样本），重建视图体的链路还没做——三项一起挡在菜单外，不摆点了报错
    /// 的入口。
    /// 这一项在该类对象、该引擎上到底做不做得了：视图没有自己的数据本体，清空 /
    /// 截断无从谈起；改名按引擎判定——MySQL 的 `RENAME TABLE`、PostgreSQL 的
    /// `ALTER TABLE … RENAME TO` 对视图同样生效，SQL Server 走 `sp_rename`；SQLite
    /// 实测直接回 `view … may not be altered`，仍置灰。不摆点了报错的入口。
    /// 清空 / 截断三项始终只在表上可达。
    pub fn applies_to(self, kind: ObjKind, db: DbKind) -> bool {
        match self {
            TableOp::Drop => true,
            TableOp::Clear | TableOp::Truncate => matches!(kind, ObjKind::Table),
            TableOp::Rename => match kind {
                ObjKind::Table => true,
                // 视图改名：MySQL 的 RENAME TABLE、PostgreSQL 的 ALTER TABLE 对视图
                // 生效，SQL Server 走 sp_rename；SQLite 实测拒绝改视图名 → 仍置灰
                ObjKind::View => matches!(
                    db,
                    DbKind::MySql | DbKind::MariaDb | DbKind::PostgreSql | DbKind::SqlServer
                ),
                // 实体化视图仅 PostgreSQL 有该分类
                ObjKind::MaterializedView => db == DbKind::PostgreSql,
            },
        }
    }

    /// 菜单项与确认框标题用的动作名（照参考界面的「删除表 / 删除视图」文案）。
    /// 返回 `&'static str`：弹窗标题那侧的接口就是这个签名，文案又是固定几条，
    /// 拼 `format!` 反而要把对话框签名一起改。
    pub fn label(self, kind: ObjKind) -> &'static str {
        match (self, kind) {
            (TableOp::Drop, ObjKind::Table) => "删除表",
            (TableOp::Drop, ObjKind::View) => "删除视图",
            (TableOp::Drop, ObjKind::MaterializedView) => "删除实体化视图",
            // 清空 / 截断只在表上可达（applies_to 挡住了视图）
            (TableOp::Clear, _) => "清空表",
            (TableOp::Truncate, _) => "截断表",
            (TableOp::Rename, _) => "重命名",
        }
    }

    /// 失败弹窗标题。重命名在菜单里不带名词，标题要补上；其余三项与菜单同名。
    pub fn fail_title(self, kind: ObjKind) -> &'static str {
        match self {
            TableOp::Rename => match kind {
                ObjKind::Table => "重命名表",
                ObjKind::View => "重命名视图",
                ObjKind::MaterializedView => "重命名实体化视图",
            },
            other => other.label(kind),
        }
    }

    /// 确认框正文：说清动的是哪张对象、会不会连结构一起没。
    pub fn confirm_text(self, table: &str, kind: ObjKind) -> String {
        let noun = kind.noun();
        match self {
            TableOp::Drop if kind == ObjKind::View => format!(
                "确实要删除视图「{table}」吗？\n视图定义会被移除，基表数据不受影响。"
            ),
            TableOp::Drop => format!(
                "确实要删除{noun}「{table}」吗？\n{noun}结构与其中全部数据都会被移除。"
            ),
            TableOp::Clear => format!("确实要清空{noun}「{table}」吗？\n其中全部数据将被删除。"),
            TableOp::Truncate => format!(
                "确实要截断{noun}「{table}」吗？\n全部数据将被删除，自增计数一并复位。"
            ),
            TableOp::Rename => String::new(),
        }
    }
}

/// 拼出该方言下这条操作的语句。`new_name` 只有重命名用得到，其余传空串。
pub fn statement(tg: &Target, op: TableOp, table: &str, new_name: &str, kind: ObjKind) -> String {
    let name = tg.qualified_table(table);
    match (op, kind) {
        (TableOp::Drop, ObjKind::Table) => format!("DROP TABLE {name}"),
        (TableOp::Drop, ObjKind::View) => format!("DROP VIEW {name}"),
        // 实体化视图仅 PostgreSQL 有该分类，用专用关键字（普通 DROP VIEW 删不掉）
        (TableOp::Drop, ObjKind::MaterializedView) => {
            format!("DROP MATERIALIZED VIEW {name}")
        }
        // 清空 / 截断只在表上可达（applies_to 挡住了视图 / 实体化视图），语句照表拼
        (TableOp::Clear, _) => format!("DELETE FROM {name}"),
        // SQLite 没有 TRUNCATE：DELETE 是官方等价写法（自增计数复位需要
        // 再动 sqlite_sequence，这里不偷偷多做，行为差异写进文档）
        (TableOp::Truncate, _) if tg.kind() == DbKind::SQLite => format!("DELETE FROM {name}"),
        (TableOp::Truncate, _) => format!("TRUNCATE TABLE {name}"),
        // 改名三方言都用表的写法：MySQL 的 RENAME TABLE、PG 与 SQLite 的
        // ALTER TABLE … RENAME TO 对视图同样生效（视图在目录里就是一条名字）
        (TableOp::Rename, ObjKind::MaterializedView) => {
            let to = tg.quote(new_name);
            format!("ALTER MATERIALIZED VIEW {name} RENAME TO {to}")
        }
        (TableOp::Rename, _) => {
            let to = tg.quote(new_name);
            match tg.kind() {
                // MySQL 的 RENAME TABLE 两侧都要带库名，否则可能落到连接默认的库里
                DbKind::MySql | DbKind::MariaDb => format!("RENAME TABLE {name} TO {}{to}", tg.qualified_prefix()),
                // SQL Server 没有 ALTER TABLE … RENAME：表 / 视图统一走存储过程
                // sp_rename，对象名按当前库的 `schema.name` 字符串字面量给（不加方
                // 括号、不带库名），新名只给对象本身、不带 schema
                DbKind::SqlServer => {
                    let schema = {
                        let s = tg.space();
                        if s.trim().is_empty() { "dbo".to_string() } else { s.to_string() }
                    };
                    format!(
                        "EXEC sp_rename '{schema}.{obj}', '{new}', 'OBJECT'",
                        obj = sql_lit(table),
                        new = sql_lit(new_name),
                    )
                }
                _ => format!("ALTER TABLE {name} RENAME TO {to}"),
            }
        }
    }
}

/// SQL Server 存储过程参数字符串字面量：单引号包裹，内部 `'` 双写。
fn sql_lit(s: &str) -> String {
    s.replace('\'', "''")
}

/// 维护动作：分析统计信息 / 重建索引。只列「有正确原生命令」的组合，做不了的
/// 引擎由 [maint_statement] 返回 `None`，菜单据此置灰——不用 `OPTIMIZE` 冒充
/// MySQL 的 REINDEX，也不给不支持的引擎摆点了报错的入口。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Maint {
    Analyze,
    Reindex,
}

impl Maint {
    pub fn label(self) -> &'static str {
        match self {
            Maint::Analyze => "分析表",
            Maint::Reindex => "重建表索引",
        }
    }
}

/// 拼出该引擎下这条表级维护语句；无对等原生命令时返回 `None`（菜单置灰）。
pub fn maint_statement(tg: &Target, m: Maint, table: &str) -> Option<String> {
    let name = tg.qualified_table(table);
    // SQL Server 的维护命令只认当前库内的 `schema.table` 两段名（带库名会报错），
    // 不能用 qualified_table 的三段名。
    let two_part = format!("{}{}", tg.qualified_prefix(), tg.quote(table));
    match (m, tg.kind()) {
        (Maint::Analyze, DbKind::PostgreSql) | (Maint::Analyze, DbKind::SQLite) => {
            Some(format!("ANALYZE {name}"))
        }
        (Maint::Analyze, DbKind::MySql) | (Maint::Analyze, DbKind::MariaDb) => {
            Some(format!("ANALYZE TABLE {name}"))
        }
        // SQL Server 无 ANALYZE：UPDATE STATISTICS 是等价的统计信息更新
        (Maint::Analyze, DbKind::SqlServer) => Some(format!("UPDATE STATISTICS {two_part}")),
        (Maint::Reindex, DbKind::PostgreSql) => Some(format!("REINDEX TABLE {name}")),
        (Maint::Reindex, DbKind::SQLite) => Some(format!("REINDEX {name}")),
        (Maint::Reindex, DbKind::SqlServer) => {
            Some(format!("ALTER INDEX ALL ON {two_part} REBUILD"))
        }
        // MySQL / MariaDB 无 REINDEX TABLE 语义，其余引擎无独立索引重建 → None 置灰
        _ => None,
    }
}

/// 库级维护语句。菜单只在 PostgreSQL 出现「维护 ▸」，这里也只给 PG 对等命令：
/// 分析整库用无参 `ANALYZE`（跑在当前库连接上），重建整库索引用
/// `REINDEX DATABASE <db>`。其余引擎返回 `None`（不会出现该项 / 置灰）。
pub fn maint_db_statement(tg: &Target, m: Maint) -> Option<String> {
    match (m, tg.kind()) {
        (Maint::Analyze, DbKind::PostgreSql) => Some("ANALYZE;".to_string()),
        (Maint::Reindex, DbKind::PostgreSql) => {
            Some(format!("REINDEX DATABASE {}", tg.quote(tg.db_name())))
        }
        _ => None,
    }
}

/// 真空数据库的六个变体（仅 PostgreSQL 有 VACUUM，菜单也只在 PG 出现）。选项用
/// 现代括号语法（`VACUUM (FULL, ANALYZE)`），不带表名＝整库。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Vac {
    Plain,
    Analyze,
    Full,
    FullAnalyze,
    Freeze,
    FreezeAnalyze,
}

impl Vac {
    pub fn label(self) -> &'static str {
        match self {
            Vac::Plain => "真空",
            Vac::Analyze => "真空分析",
            Vac::Full => "完全真空",
            Vac::FullAnalyze => "完全真空分析",
            Vac::Freeze => "真空冻结",
            Vac::FreezeAnalyze => "真空冻结分析",
        }
    }
    fn options(self) -> &'static str {
        match self {
            Vac::Plain => "",
            Vac::Analyze => " (ANALYZE)",
            Vac::Full => " (FULL)",
            Vac::FullAnalyze => " (FULL, ANALYZE)",
            Vac::Freeze => " (FREEZE)",
            Vac::FreezeAnalyze => " (FREEZE, ANALYZE)",
        }
    }
}

/// 库级 VACUUM 语句；仅 PostgreSQL。
pub fn vacuum_db_statement(tg: &Target, v: Vac) -> Option<String> {
    match tg.kind() {
        DbKind::PostgreSql => Some(format!("VACUUM{};", v.options())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::Connection;

    fn target(kind: DbKind, db: &str, schema: &str) -> Target {
        let conn = Connection::new("t", kind, "h", 0, db, "u", "p", "", true);
        Target::of(&conn, db, schema).expect("真连接要有落点")
    }

    #[test]
    fn maintenance_statements_are_engine_specific() {
        // 分析表
        assert_eq!(
            maint_statement(&target(DbKind::PostgreSql, "shop", "crm"), Maint::Analyze, "orders"),
            Some(r#"ANALYZE "crm"."orders""#.to_string())
        );
        assert_eq!(
            maint_statement(&target(DbKind::MySql, "shop", ""), Maint::Analyze, "orders"),
            Some("ANALYZE TABLE `shop`.`orders`".to_string())
        );
        assert_eq!(
            maint_statement(&target(DbKind::SQLite, "main", ""), Maint::Analyze, "orders"),
            Some(r#"ANALYZE "main"."orders""#.to_string())
        );
        assert_eq!(
            maint_statement(&target(DbKind::SqlServer, "shop", "dbo"), Maint::Analyze, "orders"),
            Some("UPDATE STATISTICS [dbo].[orders]".to_string())
        );
        // 重建表索引
        assert_eq!(
            maint_statement(&target(DbKind::PostgreSql, "shop", "crm"), Maint::Reindex, "orders"),
            Some(r#"REINDEX TABLE "crm"."orders""#.to_string())
        );
        assert_eq!(
            maint_statement(&target(DbKind::SQLite, "main", ""), Maint::Reindex, "orders"),
            Some(r#"REINDEX "main"."orders""#.to_string())
        );
        assert_eq!(
            maint_statement(&target(DbKind::SqlServer, "shop", "dbo"), Maint::Reindex, "orders"),
            Some("ALTER INDEX ALL ON [dbo].[orders] REBUILD".to_string())
        );
        // MySQL 没有对等的 REINDEX TABLE → None，菜单据此置灰（不拿 OPTIMIZE 冒充）
        assert_eq!(maint_statement(&target(DbKind::MySql, "shop", ""), Maint::Reindex, "orders"), None);
        // 只读 / 无索引概念引擎一律 None
        assert_eq!(
            maint_statement(&target(DbKind::MongoDb, "shop", ""), Maint::Analyze, "orders"),
            None
        );
    }

    #[test]
    fn db_maintenance_statements() {
        let pg = target(DbKind::PostgreSql, "shop", "crm");
        assert_eq!(maint_db_statement(&pg, Maint::Analyze), Some("ANALYZE;".to_string()));
        assert_eq!(
            maint_db_statement(&pg, Maint::Reindex),
            Some(r#"REINDEX DATABASE "shop""#.to_string())
        );
        // 仅 PG：其余引擎库级维护返回 None
        assert_eq!(
            maint_db_statement(&target(DbKind::MySql, "shop", ""), Maint::Analyze),
            None
        );
        assert_eq!(
            maint_db_statement(&target(DbKind::SqlServer, "shop", "dbo"), Maint::Reindex),
            None
        );
    }

    #[test]
    fn vacuum_db_statements_are_pg_only() {
        let pg = target(DbKind::PostgreSql, "shop", "crm");
        assert_eq!(vacuum_db_statement(&pg, Vac::Plain), Some("VACUUM;".to_string()));
        assert_eq!(
            vacuum_db_statement(&pg, Vac::FullAnalyze),
            Some("VACUUM (FULL, ANALYZE);".to_string())
        );
        assert_eq!(
            vacuum_db_statement(&pg, Vac::Freeze),
            Some("VACUUM (FREEZE);".to_string())
        );
        // 仅 PG：其它引擎一律 None（菜单置灰）
        assert_eq!(
            vacuum_db_statement(&target(DbKind::MySql, "shop", ""), Vac::Plain),
            None
        );
        // 文案与六个变体一一对应
        assert_eq!(Vac::FullAnalyze.label(), "完全真空分析");
    }

    #[test]
    fn drop_clear_truncate_are_qualified_per_dialect() {
        let mysql = target(DbKind::MySql, "shop", "");
        assert_eq!(
            statement(&mysql, TableOp::Drop, "orders", "", ObjKind::Table),
            "DROP TABLE `shop`.`orders`"
        );
        assert_eq!(
            statement(&mysql, TableOp::Clear, "orders", "", ObjKind::Table),
            "DELETE FROM `shop`.`orders`"
        );
        assert_eq!(
            statement(&mysql, TableOp::Truncate, "orders", "", ObjKind::Table),
            "TRUNCATE TABLE `shop`.`orders`"
        );

        let pg = target(DbKind::PostgreSql, "shop", "crm");
        assert_eq!(
            statement(&pg, TableOp::Drop, "orders", "", ObjKind::Table),
            r#"DROP TABLE "crm"."orders""#
        );
        // 模式为空时 Target 兜到 public
        let pg_default = target(DbKind::PostgreSql, "shop", "");
        assert_eq!(
            statement(&pg_default, TableOp::Truncate, "orders", "", ObjKind::Table),
            r#"TRUNCATE TABLE "public"."orders""#
        );

        let sqlite = target(DbKind::SQLite, "main", "");
        assert_eq!(
            statement(&sqlite, TableOp::Drop, "orders", "", ObjKind::Table),
            r#"DROP TABLE "main"."orders""#
        );
        // SQLite 没有 TRUNCATE 语法，截断退成 DELETE（不能拼出跑不动的语句）
        assert_eq!(
            statement(&sqlite, TableOp::Truncate, "orders", "", ObjKind::Table),
            r#"DELETE FROM "main"."orders""#
        );
    }

    #[test]
    fn view_drop_uses_the_view_keyword_in_every_dialect() {
        let mysql = target(DbKind::MySql, "shop", "");
        assert_eq!(
            statement(&mysql, TableOp::Drop, "v_orders", "", ObjKind::View),
            "DROP VIEW `shop`.`v_orders`"
        );
        let pg = target(DbKind::PostgreSql, "shop", "crm");
        assert_eq!(
            statement(&pg, TableOp::Drop, "v_orders", "", ObjKind::View),
            r#"DROP VIEW "crm"."v_orders""#
        );
        let sqlite = target(DbKind::SQLite, "main", "");
        assert_eq!(
            statement(&sqlite, TableOp::Drop, "v_orders", "", ObjKind::View),
            r#"DROP VIEW "main"."v_orders""#
        );
        // 视图没有数据本体：清空 / 截断在视图上不可达，菜单据此置灰
        assert!(!TableOp::Clear.applies_to(ObjKind::View, DbKind::MySql));
        assert!(!TableOp::Truncate.applies_to(ObjKind::View, DbKind::PostgreSql));
        // 视图改名按引擎：MySQL / MariaDB / PostgreSQL / SQL Server 放开，SQLite 留灰
        assert!(TableOp::Rename.applies_to(ObjKind::View, DbKind::MySql));
        assert!(TableOp::Rename.applies_to(ObjKind::View, DbKind::MariaDb));
        assert!(TableOp::Rename.applies_to(ObjKind::View, DbKind::PostgreSql));
        assert!(TableOp::Rename.applies_to(ObjKind::View, DbKind::SqlServer));
        assert!(!TableOp::Rename.applies_to(ObjKind::View, DbKind::SQLite));
        assert!(TableOp::Drop.applies_to(ObjKind::View, DbKind::SQLite));
        // 文案跟着对象类型走
        assert_eq!(TableOp::Drop.label(ObjKind::View), "删除视图");
        assert!(TableOp::Drop
            .confirm_text("v_orders", ObjKind::View)
            .contains("视图定义会被移除"));
    }

    #[test]
    fn rename_keeps_the_target_in_its_own_database() {
        let mysql = target(DbKind::MySql, "shop", "");
        assert_eq!(
            statement(&mysql, TableOp::Rename, "orders", "orders_new", ObjKind::Table),
            "RENAME TABLE `shop`.`orders` TO `shop`.`orders_new`"
        );
        let pg = target(DbKind::PostgreSql, "shop", "crm");
        assert_eq!(
            statement(&pg, TableOp::Rename, "orders", "orders_new", ObjKind::Table),
            r#"ALTER TABLE "crm"."orders" RENAME TO "orders_new""#
        );
        let sqlite = target(DbKind::SQLite, "main", "");
        assert_eq!(
            statement(&sqlite, TableOp::Rename, "orders", "orders_new", ObjKind::Table),
            r#"ALTER TABLE "main"."orders" RENAME TO "orders_new""#
        );
        // 视图改名走同一写法（三方言的这条语句都认视图）
        assert_eq!(
            statement(&mysql, TableOp::Rename, "v_a", "v_b", ObjKind::View),
            "RENAME TABLE `shop`.`v_a` TO `shop`.`v_b`"
        );
        assert_eq!(
            statement(&sqlite, TableOp::Rename, "v_a", "v_b", ObjKind::View),
            r#"ALTER TABLE "main"."v_a" RENAME TO "v_b""#
        );
    }

    #[test]
    fn materialized_view_drop_and_rename_use_the_matview_keyword() {
        // 实体化视图仅 PostgreSQL 有此分类：删除 / 改名走专用关键字
        let pg = target(DbKind::PostgreSql, "shop", "crm");
        assert_eq!(
            statement(&pg, TableOp::Drop, "mv_orders", "", ObjKind::MaterializedView),
            r#"DROP MATERIALIZED VIEW "crm"."mv_orders""#
        );
        assert_eq!(
            statement(&pg, TableOp::Rename, "mv_orders", "mv_new", ObjKind::MaterializedView),
            r#"ALTER MATERIALIZED VIEW "crm"."mv_orders" RENAME TO "mv_new""#
        );
        // 门控：删除 / 改名可达；清空 / 截断不适用（无逐行 / 复位自增语义）
        assert!(TableOp::Drop.applies_to(ObjKind::MaterializedView, DbKind::PostgreSql));
        assert!(TableOp::Rename.applies_to(ObjKind::MaterializedView, DbKind::PostgreSql));
        assert!(!TableOp::Clear.applies_to(ObjKind::MaterializedView, DbKind::PostgreSql));
        assert!(!TableOp::Truncate.applies_to(ObjKind::MaterializedView, DbKind::PostgreSql));
        // 文案与名词跟着走
        assert_eq!(ObjKind::from_cat(2), Some(ObjKind::MaterializedView));
        assert_eq!(TableOp::Drop.label(ObjKind::MaterializedView), "删除实体化视图");
        assert_eq!(
            TableOp::Rename.fail_title(ObjKind::MaterializedView),
            "重命名实体化视图"
        );
        assert!(TableOp::Drop
            .confirm_text("mv_orders", ObjKind::MaterializedView)
            .contains("实体化视图"));
    }

    #[test]
    fn sqlserver_rename_uses_sp_rename_for_table_and_view() {
        // SQL Server 无 ALTER TABLE … RENAME：表 / 视图都走 sp_rename，对象名给
        // 当前库的 `schema.name` 字符串字面量，新名只给对象本身
        let mssql = target(DbKind::SqlServer, "shop", "dbo");
        assert_eq!(
            statement(&mssql, TableOp::Rename, "orders", "orders_new", ObjKind::Table),
            "EXEC sp_rename 'dbo.orders', 'orders_new', 'OBJECT'"
        );
        assert_eq!(
            statement(&mssql, TableOp::Rename, "v_a", "v_b", ObjKind::View),
            "EXEC sp_rename 'dbo.v_a', 'v_b', 'OBJECT'"
        );
        // 非 dbo 模式带进对象名字符串
        let mssql2 = target(DbKind::SqlServer, "shop", "sales");
        assert_eq!(
            statement(&mssql2, TableOp::Rename, "v", "v2", ObjKind::View),
            "EXEC sp_rename 'sales.v', 'v2', 'OBJECT'"
        );
        // 名字含单引号要在字符串字面量里双写，否则能提前闭合注入
        assert_eq!(
            statement(&mssql, TableOp::Rename, "o'Brien", "x", ObjKind::Table),
            "EXEC sp_rename 'dbo.o''Brien', 'x', 'OBJECT'"
        );
        // 表 / 视图在 SQL Server 上都可改名
        assert!(TableOp::Rename.applies_to(ObjKind::Table, DbKind::SqlServer));
        assert!(TableOp::Rename.applies_to(ObjKind::View, DbKind::SqlServer));
    }

    #[test]
    fn identifiers_with_the_quote_character_are_doubled() {
        // 反引号 / 双引号在标识符里要双写，否则拼出的语句能把后面的内容当语句跑
        let mysql = target(DbKind::MySql, "sh`op", "");
        assert_eq!(
            statement(&mysql, TableOp::Drop, "or`ders", "", ObjKind::Table),
            "DROP TABLE `sh``op`.`or``ders`"
        );
        let pg = target(DbKind::PostgreSql, "shop", "cr\"m");
        assert_eq!(
            statement(&pg, TableOp::Rename, "or\"ders", "new\"name", ObjKind::View),
            r#"ALTER TABLE "cr""m"."or""ders" RENAME TO "new""name""#
        );
    }
}
