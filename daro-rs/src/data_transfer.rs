//! 「数据传输」的核心引擎：把一张表的**数据行**从源连接搬到目标连接（可跨库 / 跨服务器）。
//!
//! 设计取舍：
//! - 只搬「数据」，不搬结构——目标表需已存在（建表由结构同步 / 设计器负责）。按**列名大小写
//!   不敏感**匹配源列 → 目标列，匹配不上的目标列跳过、源里多余的列忽略。
//! - 值渲染 / 分批 INSERT 直接复用 [`crate::data_import`] 的成熟件（`build_insert_batches`），
//!   与「数据导入向导」同一套方言引号与转义口径，避免两处各写一份。
//! - 局限：源值经驱动统一成字符串（`Vec<Vec<String>>`），无法区分「空串」与「NULL」，
//!   默认按空串→NULL（`empty_as_null`）处理，与导入向导一致；这是字符串投影的固有精度损失。
//!
//! 比较与搬运全程只在目标端**写数据**，不碰目标结构；读源、写目标各自走自己的连接。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::backend::Target;
use crate::data_import::{self, ImportColumn};
use crate::mock::DbKind;

/// 一次传输的可选项。
#[derive(Clone, Debug)]
pub struct TransferOptions {
    /// 每批 INSERT 的行数。
    pub batch_size: usize,
    /// 写入前是否清空目标表（`DELETE FROM`）。
    pub truncate_target: bool,
    /// 目标表不存在时，按源结构自动建表（复用结构同步的建表口径）。
    pub create_target_if_missing: bool,
}

impl Default for TransferOptions {
    fn default() -> Self {
        Self { batch_size: 500, truncate_target: false, create_target_if_missing: false }
    }
}

/// 传输回执。
#[derive(Clone, Debug, Default)]
pub struct TransferReport {
    /// 实际写入的目标列（匹配上的）。
    pub columns: Vec<String>,
    /// 读到的源行数。
    pub rows_read: usize,
    /// 成功写入的行数。
    pub rows_written: usize,
    /// 执行的 INSERT 批次。
    pub batches: usize,
}

/// 按列名（大小写不敏感）把源列匹配到目标列，生成导入映射。
/// 目标里没匹配到源的列 `source_index = None`（不写）；源里多出的列自然被忽略。
/// 输出顺序 = 目标列顺序，与 [`data_import::build_insert_batches`] 约定一致。
pub fn plan_mapping(src_cols: &[String], dst_cols: &[String]) -> Vec<ImportColumn> {
    dst_cols
        .iter()
        .map(|d| {
            let si = src_cols.iter().position(|s| s.eq_ignore_ascii_case(d));
            let mut col = ImportColumn::new(d.clone(), "");
            col.source_index = si;
            col
        })
        .collect()
}

/// 取一张表全部数据行（列名 + 行）。`max_rows` 兜底防超内存。
fn read_all(
    tg: &Target,
    kind: DbKind,
    schema: &str,
    table: &str,
    max_rows: usize,
) -> Result<(Vec<String>, Vec<Vec<String>>), String> {
    let qual = data_import::qualified_name(kind, schema, table);
    let page = tg
        .execute(&format!("SELECT * FROM {qual}"), max_rows)?
        .select
        .ok_or_else(|| "源查询没有返回结果集".to_string())?;
    let cols = page.columns.iter().map(|c| c.name.clone()).collect();
    Ok((cols, page.rows))
}

/// 取目标表的列名（不取数据：`WHERE 1 = 0`）。
fn read_column_names(
    tg: &Target,
    kind: DbKind,
    schema: &str,
    table: &str,
) -> Result<Vec<String>, String> {
    let qual = data_import::qualified_name(kind, schema, table);
    let page = tg
        .execute(&format!("SELECT * FROM {qual} WHERE 1 = 0"), 1)?
        .select
        .ok_or_else(|| "读不到目标表列信息（表可能不存在）".to_string())?;
    Ok(page.columns.iter().map(|c| c.name.clone()).collect())
}

/// 传输写目标时用的导入选项。关键口径：各驱动把 NULL 统一渲染成文本 `"NULL"`、空串仍是 `""`
/// （见各 driver 的 `NULL_TEXT`），所以这里 `null_as="NULL"` + `empty_as_null=false`——
/// 单元格恰为 `"NULL"` 才写 SQL NULL，真正的空字符串保留成 `''`。比导入向导默认口径更准。
pub fn transfer_import_opts(opts: &TransferOptions) -> data_import::ImportOptions {
    data_import::ImportOptions {
        batch_size: opts.batch_size.max(1),
        empty_as_null: false,
        null_as: "NULL".to_string(),
        ..Default::default()
    }
}

/// 纯函数：给定源/目标列名，返回匹配上的目标列名（用于预览与错误提示）。
pub fn matched_columns(src_cols: &[String], dst_cols: &[String]) -> Vec<String> {
    dst_cols
        .iter()
        .filter(|d| src_cols.iter().any(|s| s.eq_ignore_ascii_case(d)))
        .cloned()
        .collect()
}

/// 执行一轮表数据传输。`progress` 回填 (已完成批次, 总批次)，`cancel` 置位即中断。
#[allow(clippy::too_many_arguments)]
pub fn transfer_table(
    src: &Target,
    dst: &Target,
    src_kind: DbKind,
    src_schema: &str,
    src_table: &str,
    dst_kind: DbKind,
    dst_schema: &str,
    dst_table: &str,
    opts: &TransferOptions,
    progress: &Arc<Mutex<(usize, usize)>>,
    cancel: &Arc<AtomicBool>,
) -> Result<TransferReport, String> {
    let (src_cols, rows) = read_all(src, src_kind, src_schema, src_table, 500_000)?;
    // 目标列名；读不到（表不存在）且开了自动建表 → 按源结构建，再重读。
    let dst_cols = match read_column_names(dst, dst_kind, dst_schema, dst_table) {
        Ok(c) => c,
        Err(e) => {
            if !opts.create_target_if_missing {
                return Err(format!("读不到目标表列信息：{e}"));
            }
            let mut meta = crate::read_design_meta(src, src_table)
                .map_err(|e| format!("目标表不存在且按源建表失败：{e}"))?;
            // 自动建的目标表去掉自增 / 标识 / 生成列：这样源里读到的显式主键值能直接插入
            // （否则 SQL Server IDENTITY_INSERT OFF 会拒、PG/Oracle 标识列也拒绝显式值）。
            // 保留主键 / 唯一 / 外键 / 检查 / 索引等结构。
            for c in &mut meta.cols {
                c.auto_inc = false;
                c.identity.clear();
                c.gen_expr.clear();
                c.gen_kind.clear();
            }
            let ddl = crate::structure_compare::create_script(
                dst_kind,
                dst_schema,
                dst_table,
                &meta,
            );
            // 建表脚本可能多条（默认值 / 注释 / 索引独立语句），逐句执行。
            for stmt in crate::split_sql_statements(&ddl) {
                let s = stmt.trim();
                if s.is_empty() || s.lines().all(|l| l.trim().is_empty() || l.trim().starts_with("--")) {
                    continue;
                }
                dst.execute(s, 0).map_err(|e| format!("自动建目标表失败：{e}"))?;
            }
            read_column_names(dst, dst_kind, dst_schema, dst_table)?
        }
    };
    let mapping = plan_mapping(&src_cols, &dst_cols);
    let report_cols: Vec<String> = mapping
        .iter()
        .filter(|m| m.source_index.is_some())
        .map(|m| m.target_column.clone())
        .collect();
    if report_cols.is_empty() {
        return Err("源表与目标表没有同名可匹配的列".to_string());
    }

    let qual = data_import::qualified_name(dst_kind, dst_schema, dst_table);
    if opts.truncate_target && !opts.create_target_if_missing {
        // 刚自动建出来的空表无需再清空。
        if cancel.load(Ordering::Relaxed) {
            return Err("已取消".to_string());
        }
        dst.execute(&format!("DELETE FROM {qual}"), 0)?;
    }

    let import_opts = transfer_import_opts(opts);
    let batches = data_import::build_insert_batches(
        &rows,
        &mapping,
        &import_opts,
        dst_kind,
        dst_schema,
        dst_table,
    );
    *progress.lock().unwrap() = (0, batches.len());

    let mut written = 0usize;
    for (i, sql) in batches.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err("已取消".to_string());
        }
        // 每批写入的行数 = VALUES 里元组个数（按 "), (" 粗数，末批非满）
        let in_batch = sql.matches("), (").count() + 1;
        dst.execute(sql, 0).map_err(|e| format!("第 {} 批写入失败：{e}", i + 1))?;
        written += in_batch;
        *progress.lock().unwrap() = (i + 1, batches.len());
    }

    Ok(TransferReport {
        columns: report_cols,
        rows_read: rows.len(),
        rows_written: written,
        batches: batches.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::{plan_mapping, transfer_table, TransferOptions};

    fn c(s: &str) -> String {
        s.to_string()
    }

    #[test]
    fn mapping_matches_by_case_insensitive_name_and_skips_unmatched() {
        // 目标列序为准；大小写不同也算匹配；源里多出的 col、目标里没源的列各自处理
        let src = vec![c("Id"), c("NAME"), c("extra")];
        let dst = vec![c("id"), c("name"), c("missing")];
        let m = plan_mapping(&src, &dst);
        assert_eq!(m.len(), 3);
        assert_eq!(m[0].target_column, "id");
        assert_eq!(m[0].source_index, Some(0), "Id ↔ id");
        assert_eq!(m[1].source_index, Some(1), "NAME ↔ name");
        assert_eq!(m[2].source_index, None, "missing 没有对应源列 → 不写");
    }

    #[test]
    fn null_sentinel_preserved_and_empty_string_kept() {
        // 驱动把 NULL 渲染成文本 "NULL"、空串仍是 ""。传输按此还原：哨兵→NULL，空串→''
        use super::{transfer_import_opts, TransferOptions};
        use super::super::data_import::build_insert_batches;
        use crate::mock::DbKind;
        let mapping = plan_mapping(&[c("id"), c("email")], &[c("id"), c("email")]);
        let rows = vec![vec![c("1"), c("NULL"),], vec![c("2"), c("")]];
        let sql = build_insert_batches(
            &rows,
            &mapping,
            &transfer_import_opts(&TransferOptions::default()),
            DbKind::PostgreSql,
            "public",
            "t",
        );
        assert_eq!(sql.len(), 1);
        assert!(
            sql[0].contains("(1, NULL), (2, '')"),
            "第一行 email 应为 NULL，第二行应为空串：{}",
            sql[0]
        );
    }

    #[test]
    fn mapping_reuses_import_batcher_shape() {
        // plan_mapping 产出的映射直接喂给 data_import 的分批器，列序与列名都对得上
        use super::super::data_import::{ImportOptions, build_insert_batches};
        use crate::mock::DbKind;
        let src = vec![c("id"), c("name")];
        let dst = vec![c("id"), c("name")];
        let m = plan_mapping(&src, &dst);
        let rows = vec![vec![c("1"), c("Ann")], vec![c("2"), c("Bob")]];
        let sql = build_insert_batches(
            &rows,
            &m,
            &ImportOptions { batch_size: 1, ..Default::default() },
            DbKind::PostgreSql,
            "public",
            "t",
        );
        assert_eq!(sql.len(), 2, "batch_size=1 → 两批");
        assert!(sql[0].starts_with("INSERT INTO \"public\".\"t\" (\"id\", \"name\") VALUES (1, 'Ann');"), "{}", sql[0]);
    }

    /// 真 SQL Server 跨连接数据传输：源 `DARO_MSSQL_SCHEMA.customers` 的全部行，
    /// 灌进同一实例上另一张同结构表 `DARO_MSSQL_DST_SCHEMA.customers_copy`。
    /// 先建目标表 + 塞几行源数据（幂等），再传输，断言行数对上。连不上即跳过。
    #[test]
    #[ignore = "需要可达的 SQL Server（默认 docker 127.0.0.1,14330）；连不上自动跳过"]
    fn sqlserver_real_table_data_transfer() {
        use crate::mock::{Connection, DbKind};
        use crate::backend::Target;
        use std::sync::atomic::AtomicBool;
        use std::sync::{Arc, Mutex};

        let host = std::env::var("DARO_MSSQL_HOST").unwrap_or_else(|_| "127.0.0.1".into());
        let port: u16 = std::env::var("DARO_MSSQL_PORT")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(14330);
        let db = std::env::var("DARO_MSSQL_DB").unwrap_or_else(|_| "daro_test".into());
        let user = std::env::var("DARO_MSSQL_USER").unwrap_or_else(|_| "sa".into());
        let pwd = std::env::var("DARO_MSSQL_PWD").unwrap_or_default();
        let src_schema = std::env::var("DARO_MSSQL_SCHEMA").unwrap_or_else(|_| "dbo".into());
        let dst_schema = std::env::var("DARO_MSSQL_DST_SCHEMA").unwrap_or_else(|_| "dst".into());

        let conn = Connection::new("dt-conn", DbKind::SqlServer, &host, port, &db, &user, &pwd, "", true);
        let Some(probe) = Target::of(&conn, &db, &src_schema) else {
            eprintln!("[dt] skip：无驱动");
            return;
        };
        if probe.execute("SELECT 1", 1).is_err() {
            eprintln!("[dt] skip：连不上 {host}:{port}");
            return;
        }
        // 源表须存在（结构同步夹具建过）；缺就补一份带 3 行的源表
        let has_src = probe
            .execute(
                &format!(
                    "SELECT 1 FROM information_schema.tables WHERE TABLE_SCHEMA='{}' AND TABLE_NAME='customers'",
                    src_schema.replace('\'', "''")
                ),
                1,
            )
            .map(|o| o.select.map(|p| !p.rows.is_empty()).unwrap_or(false))
            .unwrap_or(false);
        if !has_src {
            eprintln!("[dt] skip：没有 {src_schema}.customers 源表");
            return;
        }
        // 建目标表（同列）+ 清空
        let tgt = format!("[{dst_schema}].[customers_copy]");
        probe.execute(&format!("IF OBJECT_ID('{tgt}') IS NOT NULL DROP TABLE {tgt}"), 0).unwrap();
        probe.execute(
            &format!("CREATE TABLE {tgt}(id int NOT NULL, name nvarchar(50) NULL, email nvarchar(120) NULL, score decimal(10,2) NULL)"),
            0,
        ).unwrap();
        // 源表若空则补几行，确保真搬到了数据
        probe
            .execute(
                &format!(
                    "IF NOT EXISTS (SELECT 1 FROM [{src_schema}].[customers]) \
                     INSERT INTO [{src_schema}].[customers](name, email, score) \
                     VALUES ('Ann','a@x.com',1.5),('Bob',NULL,2.5),('Cy','c@x.com',3.5);"
                ),
                0,
            )
            .unwrap();

        // 两个独立连接（模拟跨连接搬运）
        let src = Target::of(&conn, &db, &src_schema).unwrap();
        let dst = Target::of(&conn, &db, &dst_schema).unwrap();
        let progress = Arc::new(Mutex::new((0usize, 0usize)));
        let cancel = Arc::new(AtomicBool::new(false));
        let rep = transfer_table(
            &src, &dst,
            DbKind::SqlServer, &src_schema, "customers",
            DbKind::SqlServer, &dst_schema, "customers_copy",
            &TransferOptions { truncate_target: true, ..Default::default() },
            &progress, &cancel,
        )
        .expect("传输失败");

        // 目标行数应与源一致
        let dst_count: usize = dst
            .execute(&format!("SELECT COUNT(*) FROM {tgt}"), 1)
            .ok()
            .and_then(|o| o.select)
            .and_then(|p| p.rows.into_iter().next())
            .and_then(|r| r.first().and_then(|v| v.trim().parse().ok()))
            .unwrap_or(usize::MAX);
        assert_eq!(
            dst_count, rep.rows_read,
            "目标行数应等于源行数（源 {} 行，目标 {dst_count} 行）",
            rep.rows_read
        );
        assert!(rep.rows_written > 0, "至少写了一行：{rep:?}");
        // NULL 保真：源里 Bob 的 email 是 NULL（非空串），传输后目标仍应是 NULL
        let null_emails: usize = dst
            .execute(&format!("SELECT COUNT(*) FROM {tgt} WHERE email IS NULL"), 1)
            .ok()
            .and_then(|o| o.select)
            .and_then(|p| p.rows.into_iter().next())
            .and_then(|r| r.first().and_then(|v| v.trim().parse().ok()))
            .unwrap_or(usize::MAX);
        assert!(
            null_emails >= 1,
            "源里有一行 email 为 NULL，传输后目标也应保留 NULL，实际 NULL 行数={null_emails}"
        );
        // 清理
        let _ = probe.execute(&format!("DROP TABLE {tgt}"), 0);
    }

    /// 真 SQL Server「目标表不存在自动建表」传输：源 dbo.customers → 目标 dst.auto_copy（事先删掉），
    /// 开 create_target_if_missing，断言目标被建出来且行数对上。连不上自动跳过。
    #[test]
    #[ignore = "需要可达的 SQL Server（默认 docker 127.0.0.1,14330）；连不上自动跳过"]
    fn sqlserver_real_transfer_auto_create() {
        use crate::mock::{Connection, DbKind};
        use crate::backend::Target;
        use std::sync::atomic::AtomicBool;
        use std::sync::{Arc, Mutex};

        let host = std::env::var("DARO_MSSQL_HOST").unwrap_or_else(|_| "127.0.0.1".into());
        let port: u16 = std::env::var("DARO_MSSQL_PORT").ok().and_then(|s| s.parse().ok()).unwrap_or(14330);
        let db = std::env::var("DARO_MSSQL_DB").unwrap_or_else(|_| "daro_test".into());
        let user = std::env::var("DARO_MSSQL_USER").unwrap_or_else(|_| "sa".into());
        let pwd = std::env::var("DARO_MSSQL_PWD").unwrap_or_default();
        let src_schema = std::env::var("DARO_MSSQL_SCHEMA").unwrap_or_else(|_| "dbo".into());
        let dst_schema = std::env::var("DARO_MSSQL_DST_SCHEMA").unwrap_or_else(|_| "dst".into());

        let conn = Connection::new("dtac-conn", DbKind::SqlServer, &host, port, &db, &user, &pwd, "", true);
        let Some(probe) = Target::of(&conn, &db, &src_schema) else { eprintln!("[dt] skip：无驱动"); return };
        if probe.execute("SELECT 1", 1).is_err() {
            eprintln!("[dt] skip：连不上 {host}:{port}");
            return;
        }
        let has_src = probe
            .execute(
                &format!("SELECT 1 FROM information_schema.tables WHERE TABLE_SCHEMA='{src_schema}' AND TABLE_NAME='customers'"),
                1,
            )
            .map(|o| o.select.map(|p| !p.rows.is_empty()).unwrap_or(false))
            .unwrap_or(false);
        if !has_src {
            eprintln!("[dt] skip：没有 {src_schema}.customers 源表");
            return;
        }
        // 确保源有数据
        probe.execute(
            &format!("IF NOT EXISTS (SELECT 1 FROM [{src_schema}].[customers]) INSERT INTO [{src_schema}].[customers](name,email,score) VALUES ('Z','z@x.com',9.9)"),
            0,
        ).unwrap();
        let tgt = format!("[{dst_schema}].[auto_copy]");
        let _ = probe.execute(&format!("IF OBJECT_ID('{tgt}') IS NOT NULL DROP TABLE {tgt}"), 0);

        let src = Target::of(&conn, &db, &src_schema).unwrap();
        let dst = Target::of(&conn, &db, &dst_schema).unwrap();
        let progress = Arc::new(Mutex::new((0usize, 0usize)));
        let cancel = Arc::new(AtomicBool::new(false));
        let rep = transfer_table(
            &src, &dst,
            DbKind::SqlServer, &src_schema, "customers",
            DbKind::SqlServer, &dst_schema, "auto_copy",
            &TransferOptions { create_target_if_missing: true, ..Default::default() },
            &progress, &cancel,
        )
        .expect("自动建表传输失败");
        let dst_count: usize = dst
            .execute(&format!("SELECT COUNT(*) FROM {tgt}"), 1)
            .ok()
            .and_then(|o| o.select)
            .and_then(|p| p.rows.into_iter().next())
            .and_then(|r| r.first().and_then(|v| v.trim().parse().ok()))
            .unwrap_or(usize::MAX);
        assert_eq!(dst_count, rep.rows_read, "自动建表后应把源行全搬进目标");
        let _ = probe.execute(&format!("DROP TABLE {tgt}"), 0);
    }
}
