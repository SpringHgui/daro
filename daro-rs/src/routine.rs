//! 函数 / 存储过程的方言层：支持矩阵、目录反查、DDL 与调用语句拼装。
//!
//! 设计器（bin 的 `main.rs` 与 `DesignerState`）只关心「读回来的原始定义」
//! 和「要下发的语句」。这里把六类差异收在一处：
//! - MySQL / MariaDB：`information_schema.ROUTINES` + `SHOW CREATE`；
//! - PostgreSQL：`pg_proc` + `pg_get_functiondef`；
//! - SQL Server：`INFORMATION_SCHEMA.ROUTINES` + `OBJECT_DEFINITION`；
//! - Oracle：`ALL_PROCEDURES` + `ALL_SOURCE` 多行正文；
//! - Snowflake：`INFORMATION_SCHEMA.FUNCTIONS / PROCEDURES`（本应用只读）；
//! - ClickHouse：`system.functions` / `SHOW CREATE FUNCTION`（UDF，本应用只读）。
//!
//! 这里不碰 gpui，后台 MCP 进程也能复用；所有真库查询只在调用方放到
//! 后台线程后执行。

use crate::backend::Target;
use crate::mock::DbKind;

/// 例程种类。MySQL / SQL Server 的同名对象不会兼有，PG / Oracle / Snowflake
/// 则用目录里的类型字段区分。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Function,
    Procedure,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::Function => "函数",
            Kind::Procedure => "存储过程",
        }
    }

    pub fn sql_keyword(self) -> &'static str {
        match self {
            Kind::Function => "FUNCTION",
            Kind::Procedure => "PROCEDURE",
        }
    }

    /// 解析各引擎目录里拿到的类型文案：FUNCTION/PROCEDURE、f/p、短名都认。
    pub fn from_catalog(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_uppercase().as_str() {
            "FUNCTION" | "F" => Some(Kind::Function),
            "PROCEDURE" | "PROC" | "P" => Some(Kind::Procedure),
            _ => None,
        }
    }
}

/// 设计器「参数」页的一行。名字 / 类型 / 模式 / 默认值与 `DesignParam` 对齐，
/// 单独定义是为了让这一层不依赖界面模块。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Param {
    pub name: String,
    pub ty: String,
    pub mode: String,
    pub default: String,
}

impl Param {
    pub fn is_blank(&self) -> bool {
        self.name.trim().is_empty()
            && self.ty.trim().is_empty()
            && self.mode.trim().is_empty()
            && self.default.trim().is_empty()
    }
}

/// 从真库读回的一个例程。`ddl` 是服务端原文（PG / MySQL / SQL Server /
/// ClickHouse）或定义正文（Snowflake 的 `*_DEFINITION`）；`signature` 是不带
/// 参数名的类型清单，PG / Snowflake 的 DROP 要用。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Info {
    pub kind: Kind,
    pub params: Vec<Param>,
    /// DROP / CALL 用的参数类型签名（逗号分隔，无外层括号）。
    pub signature: String,
    pub ret: String,
    pub ddl: String,
}

impl Info {
    /// 新建对象还没落库时，拿设计器参数拼一份临时签名，供 DROP / CALL 复用。
    pub fn from_params(kind: Kind, params: &[Param], ret: &str) -> Self {
        let real: Vec<&Param> = params.iter().filter(|p| !p.is_blank()).collect();
        Self {
            kind,
            // PG 的 DROP 签名只含 IN / INOUT，OUT 参数不参与重载消歧
            signature: real
                .iter()
                .filter(|p| !p.mode.trim().eq_ignore_ascii_case("OUT"))
                .map(|p| p.ty.trim())
                .filter(|t| !t.is_empty())
                .collect::<Vec<_>>()
                .join(", "),
            params: real.into_iter().cloned().collect(),
            ret: ret.trim().to_string(),
            ddl: String::new(),
        }
    }
}

/// 这个引擎有没有「函数 / 存储过程」这一类对象。与 `catalog::has_category`
/// 的 3 号分类保持同一口径；SQLite / Access / MongoDB / Redis 没有 SQL 例程。
pub fn supported(kind: DbKind) -> bool {
    matches!(
        kind,
        DbKind::MySql
            | DbKind::MariaDb
            | DbKind::PostgreSql
            | DbKind::SqlServer
            | DbKind::Oracle
            | DbKind::Snowflake
            | DbKind::ClickHouse
    )
}

/// 是否允许在本应用里写例程。Snowflake / ClickHouse 的查询页是真实链路，
/// 但整个引擎按只读交付，设计页只给看与复制 SQL。
pub fn writable(kind: DbKind) -> bool {
    supported(kind) && !matches!(kind, DbKind::Snowflake | DbKind::ClickHouse)
}

fn lit(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn rows(tg: &Target, sql: &str) -> Result<Vec<Vec<String>>, String> {
    let out = tg.execute(sql, 10_000)?;
    Ok(out.select.map(|p| p.rows).unwrap_or_default())
}

fn cell(row: Option<&Vec<String>>, ix: usize) -> String {
    row.and_then(|r| r.get(ix))
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn sql_kind_keyword(kind: Kind) -> &'static str {
    kind.sql_keyword()
}

/// 后台线程调用：从系统目录读回一个例程的函数 / 过程类型、参数与原始定义。
pub fn read_info(tg: &Target, name: &str) -> Result<Info, String> {
    match tg {
        Target::MySql { db, .. } => read_mysql_info(tg, db, name),
        Target::Pg { schema, .. } => read_pg_info(tg, schema, name),
        Target::SqlServer { db, schema, .. } => read_sqlserver_info(tg, db, schema, name),
        Target::Oracle { schema, .. } => read_oracle_info(tg, schema, name),
        Target::Snowflake { db, schema, .. } => read_snowflake_info(tg, db, schema, name),
        Target::ClickHouse { .. } => read_clickhouse_info(tg, name),
        _ => Err(format!("{} 没有函数 / 存储过程目录", tg.kind().label())),
    }
}

fn read_mysql_info(tg: &Target, db: &str, name: &str) -> Result<Info, String> {
    let head = rows(
        tg,
        &format!(
            "SELECT ROUTINE_TYPE, COALESCE(DTD_IDENTIFIER, '') FROM information_schema.ROUTINES \
             WHERE ROUTINE_SCHEMA = {} AND ROUTINE_NAME = {} ORDER BY ROUTINE_TYPE LIMIT 1",
            lit(db),
            lit(name)
        ),
    )?;
    let first = head.first();
    let kind = Kind::from_catalog(&cell(first, 0))
        .ok_or_else(|| format!("目录里找不到「{name}」的函数 / 存储过程定义"))?;
    let ret = cell(first, 1);
    let qualified = format!("{}.{}", tg.quote(db), tg.quote(name));
    let ddl = rows(
        tg,
        &format!("SHOW CREATE {} {}", sql_kind_keyword(kind), qualified),
    )?
    .first()
    .and_then(|r| r.get(1))
    .cloned()
    .unwrap_or_default();
    let param_rows = rows(
        tg,
        &format!(
            "SELECT COALESCE(PARAMETER_NAME, ''), COALESCE(DATA_TYPE, ''), \
                    COALESCE(PARAMETER_MODE, 'IN') \
             FROM information_schema.PARAMETERS \
             WHERE SPECIFIC_SCHEMA = {} AND SPECIFIC_NAME = {} AND ORDINAL_POSITION > 0 \
             ORDER BY ORDINAL_POSITION",
            lit(db),
            lit(name)
        ),
    )
    .unwrap_or_default();
    let params: Vec<Param> = param_rows
        .iter()
        .map(|r| Param {
            name: cell(Some(r), 0),
            ty: cell(Some(r), 1),
            mode: cell(Some(r), 2),
            default: String::new(),
        })
        .filter(|p| !p.is_blank())
        .collect();
    let signature = params
        .iter()
        .map(|p| p.ty.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    Ok(Info {
        kind,
        params,
        signature,
        ret,
        ddl: ddl.trim().to_string(),
    })
}

fn read_pg_info(tg: &Target, schema: &str, name: &str) -> Result<Info, String> {
    let rows = rows(
        tg,
        &format!(
            "SELECT CASE p.prokind WHEN 'p' THEN 'PROCEDURE' ELSE 'FUNCTION' END, \
                    p.prorettype::regtype::text, \
                    COALESCE(pg_get_function_identity_arguments(p.oid), ''), \
                    COALESCE(pg_get_functiondef(p.oid), ''), \
                    COALESCE(pg_get_function_arguments(p.oid), '') \
             FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
             WHERE n.nspname = {} AND p.proname = {} \
             ORDER BY p.oid LIMIT 1",
            lit(schema),
            lit(name)
        ),
    )?;
    let first = rows.first();
    if cell(first, 3).is_empty() {
        return Err(format!("目录里找不到「{name}」的函数 / 存储过程定义"));
    }
    let kind = Kind::from_catalog(&cell(first, 0)).unwrap_or(Kind::Function);
    Ok(Info {
        kind,
        params: parse_pg_params(&cell(first, 4)),
        signature: cell(first, 2),
        ret: cell(first, 1),
        ddl: cell(first, 3),
    })
}

/// `pg_get_function_arguments` 形如 `a integer, OUT b text, c double precision
/// DEFAULT 1`。这里够用于设计器回填和 CALL 的注释提示，不追求完整 PG 语法树。
fn parse_pg_params(raw: &str) -> Vec<Param> {
    split_top_level(raw, ',')
        .into_iter()
        .filter_map(|seg| {
            let seg = seg.trim();
            if seg.is_empty() {
                return None;
            }
            let mut parts = seg.split_whitespace();
            let mut mode = String::new();
            let mut head = parts.next()?;
            if matches!(
                head.to_ascii_uppercase().as_str(),
                "IN" | "OUT" | "INOUT" | "VARIADIC"
            ) {
                mode = head.to_ascii_uppercase();
                head = parts.next()?;
            }
            let rest: Vec<&str> = parts.collect();
            let named = !rest.is_empty()
                && !is_type_lead(head)
                && !rest[0].eq_ignore_ascii_case("DEFAULT");
            let (name, mut ty) = if named {
                let mut ty_parts = vec![rest[0]];
                if let Some(pos) = rest.iter().position(|p| p.eq_ignore_ascii_case("DEFAULT")) {
                    ty_parts.extend_from_slice(&rest[1..pos]);
                } else {
                    ty_parts.extend_from_slice(&rest[1..]);
                }
                (head.to_string(), ty_parts.join(" "))
            } else {
                let mut ty_parts = vec![head];
                if let Some(pos) = rest.iter().position(|p| p.eq_ignore_ascii_case("DEFAULT")) {
                    ty_parts.extend_from_slice(&rest[..pos]);
                } else {
                    ty_parts.extend_from_slice(&rest);
                }
                (String::new(), ty_parts.join(" "))
            };
            ty = ty.trim().to_string();
            if ty.is_empty() {
                return None;
            }
            Some(Param {
                name,
                ty,
                mode,
                default: String::new(),
            })
        })
        .collect()
}

fn is_type_lead(word: &str) -> bool {
    matches!(
        word.to_ascii_lowercase().as_str(),
        "int"
            | "integer"
            | "smallint"
            | "bigint"
            | "text"
            | "varchar"
            | "character"
            | "char"
            | "numeric"
            | "decimal"
            | "real"
            | "double"
            | "boolean"
            | "bool"
            | "timestamp"
            | "date"
            | "time"
            | "interval"
            | "json"
            | "jsonb"
            | "uuid"
            | "bytea"
            | "money"
            | "void"
            | "record"
    )
}

/// 按顶层分隔符拆开，跳过括号 / 引号 / dollar-quote 里的分隔符。
fn split_top_level(raw: &str, sep: char) -> Vec<String> {
    let mut out = Vec::new();
    let mut buf = String::new();
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            buf.push(c);
            if c == q {
                if q == '\'' && chars.peek() == Some(&'\'') {
                    buf.push(chars.next().unwrap());
                } else {
                    quote = None;
                }
            }
            continue;
        }
        match c {
            '\'' | '"' | '`' => {
                quote = Some(c);
                buf.push(c);
            }
            '(' => {
                depth += 1;
                buf.push(c);
            }
            ')' => {
                depth = depth.saturating_sub(1);
                buf.push(c);
            }
            c if c == sep && depth == 0 => {
                out.push(std::mem::take(&mut buf));
            }
            _ => buf.push(c),
        }
    }
    if !buf.trim().is_empty() {
        out.push(buf);
    }
    out
}

fn read_sqlserver_info(
    tg: &Target,
    db: &str,
    schema: &str,
    name: &str,
) -> Result<Info, String> {
    let prefix = if db.trim().is_empty() {
        String::new()
    } else {
        format!("{}.", tg.quote(db))
    };
    let head = rows(
        tg,
        &format!(
            "SELECT ROUTINE_TYPE FROM {prefix}INFORMATION_SCHEMA.ROUTINES \
             WHERE ROUTINE_SCHEMA = {} AND ROUTINE_NAME = {} ORDER BY ROUTINE_NAME LIMIT 1",
            lit(schema),
            lit(name)
        ),
    )?;
    let kind = Kind::from_catalog(&cell(head.first(), 0))
        .ok_or_else(|| format!("目录里找不到「{name}」的函数 / 存储过程定义"))?;
    let qualified = format!(
        "{}{}.{}",
        prefix,
        tg.quote(schema),
        tg.quote(name)
    );
    let ddl = rows(
        tg,
        &format!(
            "SELECT COALESCE(OBJECT_DEFINITION(OBJECT_ID({})), '')",
            lit(&qualified)
        ),
    )?
    .first()
    .and_then(|r| r.first())
    .cloned()
    .unwrap_or_default();
    let param_rows = rows(
        tg,
        &format!(
            "SELECT COALESCE(PARAMETER_NAME, ''), COALESCE(DATA_TYPE, ''), \
                    COALESCE(PARAMETER_MODE, 'IN') \
             FROM {prefix}INFORMATION_SCHEMA.PARAMETERS \
             WHERE SPECIFIC_SCHEMA = {} AND SPECIFIC_NAME = {} AND ORDINAL_POSITION > 0 \
             ORDER BY ORDINAL_POSITION",
            lit(schema),
            lit(name)
        ),
    )
    .unwrap_or_default();
    let params: Vec<Param> = param_rows
        .iter()
        .map(|r| Param {
            name: cell(Some(r), 0).trim_start_matches('@').to_string(),
            ty: cell(Some(r), 1),
            mode: cell(Some(r), 2),
            default: String::new(),
        })
        .filter(|p| !p.is_blank())
        .collect();
    let signature = params
        .iter()
        .map(|p| p.ty.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    Ok(Info {
        kind,
        params,
        signature,
        ret: String::new(),
        ddl: ddl.trim().to_string(),
    })
}

fn read_oracle_info(tg: &Target, schema: &str, name: &str) -> Result<Info, String> {
    let head = rows(
        tg,
        &format!(
            "SELECT OBJECT_TYPE FROM ALL_PROCEDURES \
             WHERE OWNER = UPPER({}) AND OBJECT_NAME = UPPER({}) AND PROCEDURE_NAME IS NULL \
             ORDER BY OBJECT_TYPE LIMIT 1",
            lit(schema),
            lit(name)
        ),
    )?;
    let object_type = cell(head.first(), 0);
    if object_type.is_empty() {
        return Err(format!("目录里找不到「{name}」的函数 / 存储过程定义"));
    }
    let kind = if object_type.contains("FUNCTION") {
        Kind::Function
    } else {
        Kind::Procedure
    };
    let types = if object_type == "PACKAGE" {
        "'PACKAGE', 'PACKAGE BODY'".to_string()
    } else {
        lit(&object_type)
    };
    let source = rows(
        tg,
        &format!(
            "SELECT TEXT FROM ALL_SOURCE \
             WHERE OWNER = UPPER({}) AND NAME = UPPER({}) AND TYPE IN ({types}) \
             ORDER BY TYPE, LINE",
            lit(schema),
            lit(name)
        ),
    )?;
    let ddl = source
        .iter()
        .map(|r| r.first().cloned().unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n");
    let param_rows = rows(
        tg,
        &format!(
            "SELECT ARGUMENT_NAME, DATA_TYPE, IN_OUT FROM ALL_ARGUMENTS \
             WHERE OWNER = UPPER({}) AND OBJECT_NAME = UPPER({}) \
               AND PACKAGE_NAME IS NULL AND DATA_LEVEL = 0 AND POSITION > 0 \
             ORDER BY POSITION, SEQUENCE",
            lit(schema),
            lit(name)
        ),
    )
    .unwrap_or_default();
    let params: Vec<Param> = param_rows
        .iter()
        .map(|r| Param {
            name: cell(Some(r), 0),
            ty: cell(Some(r), 1),
            mode: cell(Some(r), 2),
            default: String::new(),
        })
        .filter(|p| !p.is_blank())
        .collect();
    let signature = params
        .iter()
        .map(|p| p.ty.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    Ok(Info {
        kind,
        params,
        signature,
        ret: String::new(),
        ddl: ddl.trim().to_string(),
    })
}

fn read_snowflake_info(
    tg: &Target,
    db: &str,
    schema: &str,
    name: &str,
) -> Result<Info, String> {
    for (kind, table, name_col, def_col) in [
        (Kind::Function, "FUNCTIONS", "FUNCTION_NAME", "FUNCTION_DEFINITION"),
        (Kind::Procedure, "PROCEDURES", "PROCEDURE_NAME", "PROCEDURE_DEFINITION"),
    ] {
        let rows = rows(
            tg,
            &format!(
                "SELECT {def_col}, ARGUMENT_SIGNATURE, DATA_TYPE \
                 FROM {}.INFORMATION_SCHEMA.{table} \
                 WHERE {name_col} = {} ORDER BY {name_col} LIMIT 1",
                tg.quote(db),
                lit(name)
            ),
        )
        .unwrap_or_default();
        let first = rows.first();
        let definition = cell(first, 0);
        if definition.is_empty() {
            continue;
        }
        let signature_text = cell(first, 1);
        let signature = signature_text
            .trim()
            .strip_prefix('(')
            .and_then(|s| s.split(')').next())
            .unwrap_or("")
            .to_string();
        let params = signature
            .split(',')
            .map(|ty| Param {
                ty: ty.trim().to_string(),
                ..Param::default()
            })
            .filter(|p| !p.is_blank())
            .collect();
        return Ok(Info {
            kind,
            params,
            signature,
            ret: cell(first, 2),
            ddl: definition,
        });
    }
    Err(format!("目录里找不到「{name}」的函数 / 存储过程定义"))
}

fn read_clickhouse_info(tg: &Target, name: &str) -> Result<Info, String> {
    let ddl = rows(tg, &format!("SHOW CREATE FUNCTION {}", tg.quote(name)))?
        .first()
        .and_then(|r| r.first())
        .cloned()
        .unwrap_or_default();
    let ddl = if ddl.trim().is_empty() {
        rows(
            tg,
            &format!(
                "SELECT COALESCE(create_query, '') FROM system.functions WHERE name = {}",
                lit(name)
            ),
        )?
        .first()
        .and_then(|r| r.first())
        .cloned()
        .unwrap_or_default()
    } else {
        ddl
    };
    if ddl.trim().is_empty() {
        return Err(format!("目录里找不到「{name}」的自定义函数定义"));
    }
    let params = parse_clickhouse_params(&ddl);
    Ok(Info {
        kind: Kind::Function,
        signature: params
            .iter()
            .map(|p| p.name.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        params,
        ret: String::new(),
        ddl: ddl.trim().to_string(),
    })
}

/// ClickHouse 的 SQL UDF 定义形如 `CREATE FUNCTION f AS (a, b) -> a + b`；
/// 把参数名读出来只为 CALL 的占位提示，UDF 是多态表达式，没有声明类型。
fn parse_clickhouse_params(ddl: &str) -> Vec<Param> {
    let upper = ddl.to_ascii_uppercase();
    let Some(pos) = upper.find("AS (") else {
        return Vec::new();
    };
    let rest = &ddl[pos + 4..];
    let Some(end) = rest.find(')') else {
        return Vec::new();
    };
    rest[..end]
        .split(',')
        .map(|s| s.trim().trim_matches('`').trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|name| Param {
            name,
            ..Param::default()
        })
        .collect()
}

fn dq(name: &str) -> String {
    format!("\"{}\"", name.trim().replace('"', "\"\""))
}

fn bt(name: &str) -> String {
    format!("`{}`", name.trim().replace('`', "``"))
}

/// 新建例程的 CREATE 语句。PG / MySQL / SQL Server 与设计器既有 SQL 预览逐字
/// 一致，Oracle / Snowflake / ClickHouse 是这一轮补上的方言。
pub fn create_sql(
    kind: DbKind,
    schema: &str,
    name: &str,
    params: &[Param],
    ret: &str,
    body: &str,
) -> String {
    let body = body.trim();
    let ret = ret.trim();
    if name.trim().is_empty() {
        return "-- 先在设计器里填上对象名\n".to_string();
    }
    if body.is_empty() {
        return format!("-- 在「函数体」页写入语句后，这里显示生成的 {name} 定义\n");
    }
    let real: Vec<&Param> = params.iter().filter(|p| !p.is_blank()).collect();
    match kind {
        DbKind::PostgreSql => {
            let args = real
                .iter()
                .map(|p| {
                    let mode = match p.mode.trim().to_ascii_uppercase().as_str() {
                        "OUT" => "OUT ",
                        "INOUT" => "INOUT ",
                        _ => "",
                    };
                    let ty = if p.ty.trim().is_empty() {
                        "text".to_string()
                    } else {
                        p.ty.trim().to_string()
                    };
                    format!("{mode}{} {ty}", dq(&p.name))
                })
                .collect::<Vec<_>>()
                .join(", ");
            let ret_ty = if ret.is_empty() { "void" } else { ret };
            let qualified = if schema.trim().is_empty() {
                dq(name)
            } else {
                format!("{}.{}", dq(schema), dq(name))
            };
            format!(
                "CREATE OR REPLACE FUNCTION {qualified}({args})\nRETURNS {ret_ty}\nAS $fn$\n{body}\n$fn$\nLANGUAGE plpgsql;\n"
            )
        }
        DbKind::MySql | DbKind::MariaDb => {
            let args = real
                .iter()
                .map(|p| {
                    let mode = match p.mode.trim().to_ascii_uppercase().as_str() {
                        "OUT" => "OUT ",
                        "INOUT" => "INOUT ",
                        _ => "IN ",
                    };
                    let ty = if p.ty.trim().is_empty() {
                        "TEXT".to_string()
                    } else {
                        p.ty.trim().to_string()
                    };
                    format!("{mode}{} {ty}", bt(&p.name))
                })
                .collect::<Vec<_>>()
                .join(", ");
            let qualified = if schema.trim().is_empty() {
                bt(name)
            } else {
                format!("{}.{}", bt(schema), bt(name))
            };
            if ret.is_empty() {
                format!("CREATE PROCEDURE {qualified}({args})\n{body}\n")
            } else {
                format!("CREATE FUNCTION {qualified}({args})\nRETURNS {ret}\nDETERMINISTIC\n{body}\n")
            }
        }
        DbKind::SqlServer => {
            let args = real
                .iter()
                .map(|p| {
                    let mode = match p.mode.trim().to_ascii_uppercase().as_str() {
                        "OUT" | "OUTPUT" => "OUTPUT ",
                        _ => "",
                    };
                    let ty = if p.ty.trim().is_empty() {
                        "nvarchar(max)".to_string()
                    } else {
                        p.ty.trim().to_string()
                    };
                    format!("{mode}@{} {ty}", p.name.trim())
                })
                .collect::<Vec<_>>()
                .join(", ");
            let qualified = if schema.trim().is_empty() {
                format!("[{}]", name)
            } else {
                format!("[{}].[{}]", schema, name)
            };
            format!("CREATE PROCEDURE {qualified} {args}\nAS\n{body}\n")
        }
        DbKind::Oracle => {
            let args = real
                .iter()
                .map(|p| {
                    let mode = match p.mode.trim().to_ascii_uppercase().as_str() {
                        "OUT" => "OUT ",
                        "INOUT" => "IN OUT ",
                        _ => "IN ",
                    };
                    format!(
                        "{} {}{}",
                        p.name.trim(),
                        mode,
                        if p.ty.trim().is_empty() {
                            "VARCHAR2"
                        } else {
                            p.ty.trim()
                        }
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            let qualified = if schema.trim().is_empty() {
                name.trim().to_ascii_uppercase()
            } else {
                format!("{}.{}", schema.trim(), name.trim())
            };
            if ret.is_empty() {
                format!("CREATE OR REPLACE PROCEDURE {qualified}({args}) AS\n{body}\n/\n")
            } else {
                format!("CREATE OR REPLACE FUNCTION {qualified}({args}) RETURN {ret} AS\n{body}\n/\n")
            }
        }
        DbKind::Snowflake => {
            let args = real
                .iter()
                .map(|p| {
                    format!(
                        "{} {}",
                        p.name.trim(),
                        if p.ty.trim().is_empty() {
                            "VARCHAR"
                        } else {
                            p.ty.trim()
                        }
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            let qualified = if schema.trim().is_empty() {
                name.trim().to_string()
            } else {
                format!("{}.{}", schema.trim(), name.trim())
            };
            let returns = if ret.is_empty() { "VARCHAR" } else { ret };
            format!("CREATE OR REPLACE FUNCTION {qualified}({args})\nRETURNS {returns}\nLANGUAGE SQL AS\n{body};\n")
        }
        DbKind::ClickHouse => {
            let args = real
                .iter()
                .map(|p| p.name.trim())
                .collect::<Vec<_>>()
                .join(", ");
            format!("CREATE FUNCTION {} AS ({args}) -> {body};\n", name.trim())
        }
        _ => format!("-- 当前方言（{}）暂不支持函数 / 存储过程定义\n", kind.label()),
    }
}

/// 把服务端读回的 `CREATE ...` 改成可直接改库的形式。
fn replace_create(body: &str, replacement: &str) -> String {
    let trimmed = body.trim();
    let upper = trimmed.to_ascii_uppercase();
    if let Some(pos) = upper.find("CREATE") {
        let tail = &trimmed[pos + "CREATE".len()..];
        format!("{replacement}{tail}")
    } else {
        trimmed.to_string()
    }
}

/// 保存已有例程时下发的语句。MySQL 没有 `CREATE OR REPLACE PROCEDURE`，
/// 只能先 DROP 再按原文建回；PG 原文自带 OR REPLACE；SQL Server 把 CREATE
/// 换成 ALTER；Oracle 原文补 OR REPLACE。
pub fn apply_statements(
    tg: &Target,
    name: &str,
    info: Option<&Info>,
    raw: bool,
    body: &str,
    created: bool,
    params: &[Param],
    ret: &str,
) -> Result<Vec<String>, String> {
    let kind = tg.kind();
    if !writable(kind) {
        return Err(format!("{} 连接为只读，不能修改函数 / 存储过程", kind.label()));
    }
    let body = body.trim();
    if body.is_empty() {
        return Err("「函数体」页还没有内容".to_string());
    }
    let schema = tg.space().to_string();
    let real_kind = info.map(|i| i.kind).unwrap_or_else(|| {
        if ret.trim().is_empty() && matches!(kind, DbKind::MySql | DbKind::MariaDb) {
            Kind::Procedure
        } else {
            Kind::Function
        }
    });
    if raw {
        return match kind {
            DbKind::PostgreSql => {
                let upper = body.to_ascii_uppercase();
                if upper.contains("CREATE OR REPLACE") {
                    Ok(vec![body.to_string()])
                } else {
                    Ok(vec![replace_create(body, "CREATE OR REPLACE")])
                }
            }
            DbKind::SqlServer => Ok(vec![replace_create(body, "ALTER")]),
            DbKind::Oracle => {
                let upper = body.to_ascii_uppercase();
                if upper.contains("CREATE OR REPLACE") {
                    Ok(vec![body.to_string()])
                } else {
                    Ok(vec![replace_create(body, "CREATE OR REPLACE")])
                }
            }
            DbKind::MySql | DbKind::MariaDb => {
                let Some(info) = info else {
                    return Err("MySQL 改例程需要先从库里读回定义".to_string());
                };
                Ok(vec![
                    drop_sql(tg, info, name),
                    body.to_string(),
                ])
            }
            _ => Err("该引擎的例程修改还没接".to_string()),
        };
    }
    let sql = create_sql(kind, &schema, name, params, ret, body);
    if sql.starts_with("--") {
        return Err(sql.trim_start_matches("-- ").trim().to_string());
    }
    if !created {
        return Ok(vec![sql]);
    }
    // 新建后再次保存：设计器里还是参数 / 正文形态，需要先按签名删掉旧的
    let temp = info
        .cloned()
        .unwrap_or_else(|| Info::from_params(real_kind, params, ret));
    Ok(vec![drop_sql(tg, &temp, name), sql])
}

/// DROP 语句。签名取自目录（PG / Snowflake 的重载需要它），其余引擎只用名字。
pub fn drop_sql(tg: &Target, info: &Info, name: &str) -> String {
    let kw = info.kind.sql_keyword();
    match tg {
        Target::MySql { db, .. } => format!(
            "DROP {kw} IF EXISTS {}.{};",
            tg.quote(db),
            tg.quote(name)
        ),
        Target::Pg { schema, .. } => format!(
            "DROP {kw} IF EXISTS {}.{}({});",
            tg.quote(schema),
            tg.quote(name),
            info.signature
        ),
        Target::SqlServer { db, schema, .. } => format!(
            "DROP {kw} IF EXISTS {}{}.{};",
            if db.trim().is_empty() {
                String::new()
            } else {
                format!("{}.", tg.quote(db))
            },
            tg.quote(schema),
            tg.quote(name)
        ),
        Target::Oracle { schema, .. } => format!("DROP {kw} {}.{};", tg.quote(schema), tg.quote(name)),
        Target::Snowflake { db, schema, .. } => format!(
            "DROP {kw} IF EXISTS {}.{}.{}({});",
            tg.quote(db),
            tg.quote(schema),
            tg.quote(name),
            info.signature
        ),
        Target::ClickHouse { .. } => format!("DROP FUNCTION IF EXISTS {};", tg.quote(name)),
        _ => format!("-- {} 不支持 DROP {kw}", tg.kind().label()),
    }
}

/// 跑例程的调用语句：写进新查询页签，用户点「执行」即可看到结果。
/// 参数用 `NULL /* 名字 类型 */` 占位，既保持语句可执行，也把签名摆出来。
pub fn call_sql(tg: &Target, info: &Info, name: &str) -> String {
    let real: Vec<&Param> = info.params.iter().filter(|p| !p.is_blank()).collect();
    let args = real
        .iter()
        .map(|p| match tg {
            Target::SqlServer { .. } => {
                let out = if matches!(
                    p.mode.trim().to_ascii_uppercase().as_str(),
                    "OUT" | "OUTPUT" | "INOUT"
                ) {
                    " OUTPUT"
                } else {
                    ""
                };
                format!(
                    "@{} = NULL{out} /* {} */",
                    p.name.trim(),
                    p.ty.trim()
                )
            }
            Target::Oracle { .. } => {
                if p.ty.trim().is_empty() {
                    format!("NULL /* {} */", p.name.trim())
                } else {
                    format!("NULL /* {} {} */", p.name.trim(), p.ty.trim())
                }
            }
            _ => {
                if p.ty.trim().is_empty() {
                    format!("NULL /* {} */", p.name.trim())
                } else {
                    format!("NULL /* {}: {} */", p.name.trim(), p.ty.trim())
                }
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    match tg {
        Target::MySql { db, .. } => {
            let qual = format!("{}.{}", tg.quote(db), tg.quote(name));
            if info.kind == Kind::Procedure {
                format!("CALL {qual}({args});")
            } else {
                format!("SELECT {qual}({args});")
            }
        }
        Target::Pg { schema, .. } => {
            let qual = format!("{}.{}", tg.quote(schema), tg.quote(name));
            if info.kind == Kind::Procedure {
                format!("CALL {qual}({args});")
            } else {
                format!("SELECT {qual}({args});")
            }
        }
        Target::SqlServer { db, schema, .. } => {
            let prefix = if db.trim().is_empty() {
                String::new()
            } else {
                format!("{}.", tg.quote(db))
            };
            format!("EXEC {prefix}{}.{}{};", tg.quote(schema), tg.quote(name), {
                if args.is_empty() {
                    String::new()
                } else {
                    format!(" {args}")
                }
            })
        }
        Target::Oracle { schema, .. } => {
            let qual = format!("{}.{}", tg.quote(schema), tg.quote(name));
            if info.kind == Kind::Function {
                format!("SELECT {qual}({args}) FROM DUAL;")
            } else {
                format!("BEGIN {qual}({args});\nEND;")
            }
        }
        Target::Snowflake { db, schema, .. } => {
            let qual = format!(
                "{}.{}.{}",
                tg.quote(db),
                tg.quote(schema),
                tg.quote(name)
            );
            if info.kind == Kind::Function {
                format!("SELECT {qual}({args});")
            } else {
                format!("CALL {qual}({args});")
            }
        }
        Target::ClickHouse { .. } => format!("SELECT {}({});", tg.quote(name), args),
        _ => format!("-- {} 不能运行函数 / 存储过程", tg.kind().label()),
    }
}

/// 真运行用的调用语句。`call_sql` 只摆签名，SQL Server 的 OUTPUT 参数若直接
/// 写 `@p = NULL OUTPUT` 会因变量没声明而失败，这里补上 DECLARE 与回读 SELECT，
/// 让拿到的脚本本身就能执行；用户仍可在运行前的输入框里把 NULL 换成实参。
pub fn run_sql(tg: &Target, info: &Info, name: &str) -> String {
    if !matches!(tg, Target::SqlServer { .. }) || info.kind != Kind::Procedure {
        return call_sql(tg, info, name);
    }
    let real: Vec<&Param> = info.params.iter().filter(|p| !p.is_blank()).collect();
    if real.is_empty() {
        return call_sql(tg, info, name);
    }
    let Target::SqlServer { db, schema, .. } = tg else {
        return call_sql(tg, info, name);
    };
    let prefix = if db.trim().is_empty() {
        String::new()
    } else {
        format!("{}.", tg.quote(db))
    };
    let qualified = format!("{prefix}{}.{}", tg.quote(schema), tg.quote(name));
    let mut declares = Vec::new();
    let mut args = Vec::new();
    let mut outputs = Vec::new();
    for (ix, p) in real.iter().enumerate() {
        let pname = p.name.trim();
        let named = if pname.starts_with('@') {
            pname.to_string()
        } else {
            format!("@{pname}")
        };
        let ty = p.ty.trim();
        let is_output = matches!(
            p.mode.trim().to_ascii_uppercase().as_str(),
            "OUT" | "OUTPUT" | "INOUT"
        );
        if is_output {
            let raw: String = pname
                .trim_start_matches('@')
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' })
                .collect();
            let var = if raw.is_empty() {
                format!("@out{ix}")
            } else {
                format!("@{raw}")
            };
            let decl_ty = if ty.is_empty() { "sql_variant" } else { ty };
            declares.push(format!("DECLARE {var} {decl_ty} = NULL;"));
            args.push(format!("{named} = {var} OUTPUT"));
            outputs.push(format!("{var} AS {}", tg.quote(&format!("OUT {pname}"))));
        } else if pname.is_empty() {
            args.push(format!("NULL /* {ty} */"));
        } else {
            args.push(format!("{named} = NULL /* {ty} */"));
        }
    }
    let mut sql = String::new();
    if !declares.is_empty() {
        sql.push_str(&declares.join(" "));
        sql.push(' ');
    }
    sql.push_str(&format!(
        "EXEC {qualified}{};",
        if args.is_empty() {
            String::new()
        } else {
            format!(" {}", args.join(", "))
        }
    ));
    if !outputs.is_empty() {
        sql.push_str(&format!(" SELECT {};", outputs.join(", ")));
    }
    sql
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pg() -> Target {
        Target::Pg {
            conn: "c".into(),
            db: "d".into(),
            schema: "public".into(),
            params: crate::pg_driver::Params {
                host: "h".into(),
                port: 5432,
                user: "u".into(),
                password: String::new(),
                dbname: "d".into(),
            },
        }
    }

    fn mysql() -> Target {
        Target::MySql {
            conn: "c".into(),
            db: "d".into(),
            params: crate::mysql_driver::Params {
                host: "h".into(),
                port: 3306,
                user: "u".into(),
                password: String::new(),
                dbname: "d".into(),
                mariadb: false,
            },
        }
    }

    fn sqlserver() -> Target {
        Target::SqlServer {
            conn: "c".into(),
            db: "d".into(),
            schema: "dbo".into(),
            params: crate::sqlserver_driver::Params {
                host: "h".into(),
                port: 1433,
                user: "u".into(),
                password: String::new(),
                dbname: "d".into(),
            },
        }
    }

    #[test]
    fn support_matrix_covers_exactly_the_engines_with_routines() {
        for kind in [
            DbKind::MySql,
            DbKind::MariaDb,
            DbKind::PostgreSql,
            DbKind::SqlServer,
            DbKind::Oracle,
            DbKind::Snowflake,
            DbKind::ClickHouse,
        ] {
            assert!(supported(kind), "{kind:?} 应当有例程");
        }
        for kind in [
            DbKind::SQLite,
            DbKind::Access,
            DbKind::MongoDb,
            DbKind::Redis,
        ] {
            assert!(!supported(kind), "{kind:?} 不应当有例程");
        }
        assert!(!writable(DbKind::Snowflake));
        assert!(!writable(DbKind::ClickHouse));
        assert!(writable(DbKind::MySql));
    }

    #[test]
    fn create_sql_keeps_existing_dialects_and_adds_new_ones() {
        let params = vec![Param {
            name: "a".into(),
            ty: "int".into(),
            mode: "IN".into(),
            default: String::new(),
        }];
        assert!(create_sql(DbKind::PostgreSql, "public", "f", &params, "int", "RETURN 1;")
            .starts_with("CREATE OR REPLACE FUNCTION \"public\".\"f\"(\"a\" int)"));
        assert!(create_sql(DbKind::MySql, "", "p", &params, "", "BEGIN END;")
            .starts_with("CREATE PROCEDURE `p`("));
        assert!(create_sql(DbKind::SqlServer, "dbo", "p", &params, "", "SELECT 1;")
            .starts_with("CREATE PROCEDURE [dbo].[p]"));
        assert!(create_sql(DbKind::Oracle, "HR", "f", &params, "NUMBER", "BEGIN RETURN 1; END;")
            .starts_with("CREATE OR REPLACE FUNCTION HR.f(a IN int) RETURN NUMBER AS"));
        assert!(create_sql(DbKind::Snowflake, "PUBLIC", "f", &params, "INT", "SELECT 1;")
            .starts_with("CREATE OR REPLACE FUNCTION PUBLIC.f(a int)"));
        assert_eq!(
            create_sql(DbKind::ClickHouse, "", "twice", &params, "", "a * 2"),
            "CREATE FUNCTION twice AS (a) -> a * 2;\n"
        );
    }

    #[test]
    fn drop_and_call_sql_follow_each_dialect() {
        let info = Info {
            kind: Kind::Function,
            params: vec![Param {
                name: "a".into(),
                ty: "integer".into(),
                ..Param::default()
            }],
            signature: "integer".into(),
            ret: "integer".into(),
            ddl: String::new(),
        };
        assert_eq!(
            drop_sql(&pg(), &info, "f"),
            "DROP FUNCTION IF EXISTS \"public\".\"f\"(integer);"
        );
        assert_eq!(
            call_sql(&pg(), &info, "f"),
            "SELECT \"public\".\"f\"(NULL /* a: integer */);"
        );
        assert_eq!(
            drop_sql(&mysql(), &info, "f"),
            "DROP FUNCTION IF EXISTS `d`.`f`;"
        );
        assert_eq!(
            call_sql(&mysql(), &info, "f"),
            "SELECT `d`.`f`(NULL /* a: integer */);"
        );
        let proc = Info {
            kind: Kind::Procedure,
            ..info
        };
        assert_eq!(call_sql(&mysql(), &proc, "p"), "CALL `d`.`p`(NULL /* a: integer */);");
    }

    #[test]
    fn run_sql_is_executable_and_reads_sqlserver_outputs() {
        let f = Info {
            kind: Kind::Function,
            params: vec![Param {
                name: "a".into(),
                ty: "integer".into(),
                ..Param::default()
            }],
            signature: "integer".into(),
            ret: "integer".into(),
            ddl: String::new(),
        };
        assert_eq!(run_sql(&mysql(), &f, "f"), call_sql(&mysql(), &f, "f"));
        let p = Info {
            kind: Kind::Procedure,
            params: vec![
                Param {
                    name: "a".into(),
                    ty: "int".into(),
                    mode: "IN".into(),
                    ..Param::default()
                },
                Param {
                    name: "b".into(),
                    ty: "varchar".into(),
                    mode: "OUT".into(),
                    ..Param::default()
                },
            ],
            signature: "int, varchar".into(),
            ..f
        };
        assert_eq!(
            run_sql(&sqlserver(), &p, "p"),
            "DECLARE @b varchar = NULL; EXEC [d].[dbo].[p] @a = NULL /* int */, @b = @b OUTPUT; SELECT @b AS [OUT b];"
        );
    }

    #[test]
    fn pg_arguments_parser_handles_modes_and_spaced_types() {
        let parsed = parse_pg_params("a integer, OUT b text, c double precision DEFAULT 1");
        assert_eq!(parsed.len(), 3);
        assert_eq!((parsed[0].name.as_str(), parsed[0].ty.as_str()), ("a", "integer"));
        assert_eq!(parsed[1].mode, "OUT");
        assert_eq!((parsed[2].name.as_str(), parsed[2].ty.as_str()), ("c", "double precision"));
    }

    #[test]
    fn clickhouse_udf_arguments_are_read_for_call_hints() {
        let ddl = "CREATE FUNCTION twice AS (a, b) -> (a + b)";
        let parsed = parse_clickhouse_params(ddl);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].name, "a");
        assert_eq!(parsed[1].name, "b");
    }

    #[test]
    fn apply_statements_reuses_server_ddl_for_existing_routines() {
        let raw = "CREATE OR REPLACE FUNCTION public.f() RETURNS int AS $$ SELECT 1; $$ LANGUAGE sql;";
        assert_eq!(
            apply_statements(&pg(), "f", None, true, raw, false, &[], "").unwrap(),
            vec![raw.to_string()]
        );
        assert_eq!(
            apply_statements(&mysql(), "f", None, true, "CREATE FUNCTION `d`.`f`() RETURNS int RETURN 1;", false, &[], "").is_err(),
            true
        );
    }
}
