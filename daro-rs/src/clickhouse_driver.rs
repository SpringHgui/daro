//! ClickHouse 驱动：走 HTTP 接口（默认 8123，TLS 的托管实例把主机写成 `https://主机`）。
//!
//! 为什么不引官方 `clickhouse` crate：
//! - 它的行模型是编译期 `#[derive(Row)]` 结构体，没有「列在运行期才知道」的动态
//!   行类型。daro 让用户跑任意 SQL，每条查询的列形都不一样。
//! - 它实际也走 HTTP（`RowBinaryWithNamesAndTypes` over hyper），并不是原生 TCP
//!   9000，省不掉网络层，只是多带几个依赖 crate。
//!
//! 这里用仓库已有的 `ureq` 同步发 HTTP，结果集吃 `JSONCompact`：`meta` 给列名与
//! ClickHouse 类型文案，`data` 是「行 = 值数组」，正好一一对到 `db_types` 的网格
//! 口径，新增依赖为零。
//!
//! 方言口径：
//! - 标识符反引号，内部 `` ` `` 双写；字面量单引号，内部 `'` 双写
//! - 一条连接看全部库，取数一律 `` `库`.`表` `` 全限定；**没有模式层**（与 MySQL 同构）
//! - 分页 `LIMIT n OFFSET m`
//! - **没有事务**：`backend::Target::supports_tx` 对这一档恒 false，也不实现
//!   `TxBackend`
//! - HTTP 接口一次只收一条语句（实测报 `Multi-statements are not allowed`），
//!   脚本必须逐条一发——上层已按分号切好
//!
//! 取消：每次请求带一个 `query_id`，「停止」另发 `KILL QUERY WHERE query_id = …`
//! 让服务端掐断在跑的语句，被阻塞的那次读随之返回错误（与 MySQL 档的
//! `KILL QUERY <连接号>` 同一口径，换了个服务端机制）。服务端自己生成的
//! query_id（翻页 / 目录这类不带任务号的请求）从响应头
//! `X-ClickHouse-Query-Id` 收回并记在连接键上，供 `cancel_last_query` 掐。
//!
//! 分页稳定性：表页没点列头排序时，默认按 `system.tables` 的排序键发 ORDER BY
//! （物化视图解析目标表后取其排序键）；解析不出排序键才保持无序翻页，并给出
//! 「可能重复 / 漏行」的提示。
//!
//! 压缩：数据面请求统一带 `enable_http_compression=1`，`Accept-Encoding` 由
//! ureq 的 gzip 特性自动挂，大导出不再付全量网络成本。
//!
//! 行数上限：JSON 是一次性回包，光在客户端「读够就停」拦不住服务端算全表，所以把
//! 上限作为 `max_result_rows` + `result_overflow_mode='break'` 下发让服务端早停，
//! 客户端再按 `max_rows` 收口并标「已截断」。
//!
//! 实测的两个反直觉点：
//! - `Int64` / `UInt64` 默认以 JSON **字符串**返回（`output_format_json_quote_64bit_integers`），
//!   所以「是不是数值列」只能看 `meta.type`，不能看 JSON 值类型。
//! - `X-ClickHouse-Summary` 的 `written_rows` 把**物化视图内表的写入也算进去**，
//!   带 MV 的表插 1 行会报 2 行——这是服务端事实，不是驱动算错。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::Value as Json;

use crate::backend::TxHandle;
use crate::db_types::{ColMeta, ExecOutcome, RowKey, ScriptRun, SelectPage, StmtRun};

/// 查询页一次最多取回的行数（与其它档同一口径，超出只标「已截断」）。
pub const QUERY_ROW_LIMIT: usize = 5000;

/// 建连上限（秒）：树展开在 UI 线程同步探活，主机不可达时不能把界面冻住。
const CONNECT_TIMEOUT_SECS: u64 = 5;

/// 目录类查询的上限（秒）：库 / 表 / 列元数据都是服务端秒级就该回来的小查询。
const CATALOG_TIMEOUT_SECS: u64 = 10;

/// 单次读取多久没数据算挂（秒）。数据面不设总时长：大结果集跑几分钟是正常的，
/// 只有「不再吐数据」才判挂，卡死的查询由 `KILL QUERY` 掐。
const READ_TIMEOUT_SECS: u64 = 30;

/// 与其它档同一口径：真 NULL 显示成字面 `NULL`。
const NULL_TEXT: &str = "NULL";

/// 视图类的引擎名。ClickHouse 的 `system.tables` 里表 / 视图不分列，靠 engine 认。
/// 表清单要刨掉的引擎：普通视图 / 窗口视图 / 实时视图 / 物化视图。物化视图在
/// `system.tables` 里 engine 就是 `MaterializedView`，不列进来会同时出现在
/// 「表」和「物化视图」两个分类下。
const VIEW_ENGINES: &[&str] = &["View", "WindowView", "LiveView", "MaterializedView"];

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Params {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    /// 登录默认库（空 = 不指定）。取数一律走全限定名，这里只影响查询页里
    /// 不带库名的表名落在哪个库。
    pub dbname: String,
}

/// 服务端托管实例只有 HTTPS 口，所以协议靠主机前缀表达：
/// 允许 `主机`、`主机:端口`、`http://主机`、`https://主机:8443`。
impl Params {
    fn endpoint(&self) -> (String, u16) {
        let raw = self.host.trim();
        let (scheme, rest) = if let Some(r) = raw.strip_prefix("https://") {
            ("https", r.trim_end_matches('/'))
        } else if let Some(r) = raw.strip_prefix("http://") {
            ("http", r.trim_end_matches('/'))
        } else {
            ("http", raw)
        };
        // IPv6 字面量本身带冒号，只在「一个冒号且后面全是数字」时才当端口切
        let (host, port) = match rest.rsplit_once(':') {
            Some((h, p)) if !h.is_empty() && !h.contains(':') && p.parse::<u16>().is_ok() => {
                (h, p.parse::<u16>().ok())
            }
            _ => (rest, None),
        };
        let port = port.unwrap_or(self.port);
        (
            format!("{scheme}://{host}"),
            if port == 0 { 8123 } else { port },
        )
    }
}

/// 「已打开」的连接登记表。HTTP 没有长连接，这里存的是连接参数 + 「这套参数探活
/// 过」这个事实：UI 的已连接状态、以及 `read_retry` 判断「失败后值不值得重连」都
/// 看它，语义与其它档的句柄表对齐。
static SESSIONS: LazyLock<Mutex<HashMap<String, Params>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// 在跑语句的 `query_id`：任务号 → query_id，「停止」时按它发 KILL QUERY。
static RUNNING: LazyLock<Mutex<HashMap<u64, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
/// 每条连接最后一次的 query_id（含服务端自生成的）：表页 / 导出这类没有
/// `Job` 的请求被放弃时，`cancel_last_query` 按它发 KILL。
static LAST_QUERY: LazyLock<Mutex<HashMap<String, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static NEXT_JOB: AtomicU64 = AtomicU64::new(1);

// ── 发请求 ───────────────────────────────────────────────────────

/// 一次 HTTP 往返的成功回执（正文 + 服务端统计头）。
///
/// 响应头 `X-ClickHouse-Query-Id` 在 `post` 里就地记进 `LAST_QUERY`（不带
/// `query_id` 设置的请求——翻页、目录——只有服务端回传的这个 id 可用于事后 KILL）。
pub struct Reply {
    body: String,
    summary: Option<String>,
}

impl Reply {
    /// 写操作的影响行数只在这个头上——HTTP 正文里没有「affected rows」这个概念。
    /// 注意它含物化视图内表的联动写入。
    pub fn written_rows(&self) -> usize {
        let Some(raw) = self.summary.as_deref() else {
            return 0;
        };
        let Ok(v) = serde_json::from_str::<Json>(raw) else {
            return 0;
        };
        let text = match v.get("written_rows") {
            Some(Json::String(s)) => s.clone(),
            Some(other) => other.to_string(),
            None => return 0,
        };
        text.trim_matches('"').parse().unwrap_or(0)
    }
}

/// 查询串参数值编码：库名 / query_id 里可能出现空格、引号、斜杠，不能直接拼进 URL。
fn enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 发一条语句。设置项走 URL 查询串，凭据走请求头（不进访问日志里的 URL）。
///
/// `key` 是注册表的键：网络层失败（连不上 / 超时）时把这条连接标成「没打开」，
/// 上层 `read_retry` 就会重连再试一次；服务端答了但语句报错（4xx / 5xx）是 SQL
/// 本身的问题，标记留着——重连解决不了，反而让每次刷新都多花一次建连。
fn post(
    p: &Params,
    sql: &str,
    settings: &[(&'static str, String)],
    key: Option<&str>,
    global_timeout: Option<Duration>,
) -> Result<Reply, String> {
    let (base, port) = p.endpoint();
    let mut qs = String::from("wait_end_of_query=1");
    for (k, v) in settings {
        qs.push('&');
        qs.push_str(k);
        qs.push('=');
        qs.push_str(&enc(v));
    }
    let url = format!("{base}:{port}/?{qs}");

    let mut builder = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(CONNECT_TIMEOUT_SECS)))
        .timeout_per_read(Some(Duration::from_secs(READ_TIMEOUT_SECS)))
        // 信任根走操作系统证书库（Windows「受信任的根证书颁发机构」）：
        // ureq 默认只认内置 Mozilla 根，企业 TLS 巡检代理 / 私有的 CA 签的
        // 服务端证书会直接 invalid peer certificate。只改本驱动这一个
        // Agent，其它 ureq 使用方保持现状。
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                .build(),
        );
    if let Some(t) = global_timeout {
        builder = builder.timeout_global(Some(t));
    }
    let agent: ureq::Agent = builder.build().into();

    let request = agent.post(&url);
    let request = if !p.user.trim().is_empty() {
        request.header("X-ClickHouse-User", p.user.trim())
    } else {
        request
    };
    let request = if !p.password.is_empty() {
        request.header("X-ClickHouse-Key", p.password.clone())
    } else {
        request
    };
    // 关掉 ureq 的状态码报错，才读得到服务端 4xx/5xx 正文里的 `Code: … DB::Exception`。
    let result = request
        .config()
        .http_status_as_error(false)
        .build()
        .send(sql);
    // 能走到 Err 分支的只有传输层失败（连不上 / 超时 / 响应被截），无条件摘登记标记；
    // 服务端答了的语句错误说明通道是通的，重连解决不了，标记要留着。
    let mut response = match result {
        Ok(r) => r,
        Err(e) => {
            forget(key);
            return Err(e.to_string());
        }
    };
    let status = response.status().as_u16();
    let summary = response
        .headers()
        .get("x-clickhouse-summary")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let query_id = response
        .headers()
        .get("x-clickhouse-query-id")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    // 记下这条连接最后跑的是哪个 query_id（服务端头为准：请求没带 query_id
    // 设置时，服务端自己生成的 id 只有这里能拿到）。
    if let (Some(k), Some(q)) = (key, query_id.as_deref()) {
        LAST_QUERY.lock().unwrap().insert(k.to_string(), q.to_string());
    }
    let body = match response.body_mut().read_to_string() {
        Ok(b) => b,
        Err(e) => {
            // 头都收到了才断，是服务端把响应截了（查询被 KILL 也走这里）
            forget(key);
            return Err(e.to_string());
        }
    };
    if !(200..300).contains(&status) {
        let detail = body.trim();
        return Err(if detail.is_empty() {
            format!("ClickHouse 返回 HTTP {status}")
        } else {
            detail.to_string()
        });
    }
    Ok(Reply { body, summary })
}

/// 把这条连接标成「没打开」，上层 `read_retry` 下一次会重新探活再试。
/// `LAST_QUERY` 要留着：正文读到一半断掉（客户端放弃 / 网络断）恰恰是唯一
/// 还没拿到服务端回执、KILL 还有意义的时刻；对已结束的查询 KILL 是幂等空转。
fn forget(key: Option<&str>) {
    if let Some(key) = key {
        SESSIONS.lock().unwrap().remove(key);
    }
}

/// 让服务端掐断一个 query_id。ClickHouse 的 KILL QUERY 只有 `WHERE` 形态
/// （`KILL QUERY IF EXISTS <id>` 是 25.x 的 KILL MUTATION 语法，这里用不了），
/// 语句已经跑完时命中 0 条不算错，天然幂等。
pub fn kill_query(p: &Params, query_id: &str) -> Result<(), String> {
    post(
        p,
        &format!("KILL QUERY WHERE query_id = {}", lit(query_id)),
        &[],
        None,
        Some(Duration::from_secs(CATALOG_TIMEOUT_SECS)),
    )
    .map(|_| ())
}

/// 掐掉这条连接最后一次的查询：表页 / 导出 / 目录请求没有 `Job` 句柄，
/// 上层放弃（切页签、关窗口、导出中止）时按连接键调用它。查不到 id 就静默。
#[allow(dead_code)] // 调用点在 backend::Job / 表页放弃路径（并行改动中）
pub fn cancel_last_query(key: &str, p: &Params) {
    let qid = LAST_QUERY.lock().unwrap().get(key).cloned();
    if let Some(q) = qid {
        let _ = kill_query(p, &q);
    }
}

// ── JSONCompact 解析 ─────────────────────────────────────────────

#[derive(Deserialize)]
struct Field {
    #[serde(default)]
    name: String,
    #[serde(default, rename = "type")]
    ty: String,
}

#[derive(Deserialize)]
struct Packet {
    #[serde(default)]
    meta: Vec<Field>,
    #[serde(default)]
    data: Vec<Vec<Json>>,
}

/// 一个 JSONCompact 值 → 网格文本。标量按 ClickHouse 已序列化好的原文；
/// Array / Map / Tuple 要折成 **ClickHouse 字面量**（`['a', 'b']`、`{'k': 'v'}`），
/// 直接打印 JSON（`["a","b"]`）既不是服务端显示的写法，也贴不回 SQL 里执行。
pub fn value_text(v: &Json) -> String {
    match v {
        Json::Null => NULL_TEXT.to_string(),
        Json::String(s) => s.clone(),
        Json::Bool(b) => b.to_string(),
        Json::Number(n) => n.to_string(),
        Json::Array(a) => {
            format!("[{}]", a.iter().map(lit_of).collect::<Vec<_>>().join(", "))
        }
        Json::Object(o) => format!(
            "{{{}}}",
            o.iter()
                .map(|(k, v)| format!("{}: {}", quote_str(k), lit_of(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// 复合列内部的元素 → ClickHouse 字面量片段（字符串带引号、嵌套递归）。
fn lit_of(v: &Json) -> String {
    match v {
        Json::String(s) => quote_str(s),
        Json::Array(a) => {
            format!("[{}]", a.iter().map(lit_of).collect::<Vec<_>>().join(", "))
        }
        Json::Object(o) => format!(
            "{{{}}}",
            o.iter()
                .map(|(k, v)| format!("{}: {}", quote_str(k), lit_of(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        other => value_text(other),
    }
}

/// ClickHouse 的字符串字面量：单引号包裹，内部的 `\` 与 `'` 都要转义。
fn quote_str(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// 回包 → 一页网格。`columns` 为空（查询页）时用 `meta` 给的列形；
/// 非空（表页）用目录给的元数据（带主键 / 只读标记），顺序与 `meta` 一致。
fn page_of(body: &str, columns: Vec<ColMeta>, pk: &[usize], max_rows: usize) -> Result<SelectPage, String> {
    if body.trim().is_empty() {
        return Ok(SelectPage {
            fetch_ms: 0,
            columns,
            rows: Vec::new(),
            keys: Vec::new(),
            truncated: false,
        });
    }
    let packet: Packet =
        serde_json::from_str(body).map_err(|e| format!("解析 ClickHouse 响应失败：{e}"))?;
    let described: Vec<ColMeta> = packet
        .meta
        .iter()
        .map(|f| {
            let mut m = ColMeta::new(f.name.clone(), f.ty.clone(), ty_is_numeric(&f.ty));
            m.writable = false;
            m
        })
        .collect();
    let columns = if columns.is_empty() {
        dedup_names(described)
    } else {
        columns
    };
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut keys: Vec<RowKey> = Vec::new();
    let mut truncated = false;
    for row in packet.data {
        if rows.len() >= max_rows {
            truncated = true;
            break;
        }
        let vals: Vec<String> = (0..columns.len())
            .map(|i| row.get(i).map(value_text).unwrap_or_else(|| NULL_TEXT.to_string()))
            .collect();
        keys.push(pk.iter().filter_map(|i| vals.get(*i)).cloned().collect());
        rows.push(vals);
    }
    Ok(SelectPage {
        fetch_ms: 0,
        columns,
        rows,
        keys,
        truncated,
    })
}

/// 列名去重：`SELECT a, a` 会给出两个同名列，网格按名字筛选 / 排序要能区分。
fn dedup_names(cols: Vec<ColMeta>) -> Vec<ColMeta> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut out = cols;
    for m in out.iter_mut() {
        let n = seen.entry(m.name.clone()).or_insert(0);
        if *n > 0 {
            m.name = format!("{}:{n}", m.name);
        }
        *n += 1;
    }
    out
}

/// 一条语句的成功回执 → 网格页或影响行数。与其它档同一套消息文案。
fn outcome(stmt: &str, reply: Reply, max_rows: usize) -> Result<ExecOutcome, String> {
    if query_is_select(stmt) {
        let page = page_of(&reply.body, Vec::new(), &[], max_rows)?;
        let message = if page.truncated {
            format!("结果超过 {max_rows} 行，仅显示前 {max_rows} 行")
        } else {
            String::new()
        };
        return Ok(ExecOutcome {
            select: Some(page),
            affected: 0,
            message,
        });
    }
    let affected = reply.written_rows();
    Ok(ExecOutcome {
        select: None,
        affected,
        message: format!("Query OK, {affected} rows affected"),
    })
}

// ── SQL 片段 ─────────────────────────────────────────────────────

/// 引号包标识符（ClickHouse 认反引号，内部 `` ` `` 双写）。
pub fn quote_ident(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

/// `` `库`.`表` `` 形态的全限定名。
pub fn qualify(db: &str, table: &str) -> String {
    format!("{}.{}", quote_ident(db), quote_ident(table))
}

/// 单引号字面量：只用于拼只读的目录查询，值来自用户填的库 / 表名。
/// ClickHouse 的字符串字面量吃反斜杠转义，所以反斜杠要先双写。
fn lit(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "''"))
}

/// ClickHouse 的类型文案 → 数值列判定（右对齐 + 数值排序）。
pub fn ty_is_numeric(ty: &str) -> bool {
    let t = base_type(ty);
    t.starts_with("Int")
        || t.starts_with("UInt")
        || matches!(
            t,
            "Float32" | "Float64" | "BFloat16" | "Decimal" | "Decimal32" | "Decimal64" | "Decimal128" | "Decimal256"
        )
}

/// 剥掉 `Nullable(...)` / `LowCardinality(...)` 包装，去掉参数与空格后的类型名。
/// 目录里的类型是带包装的完整写法（`Nullable(UInt64)`、`Decimal(10, 2)`）。
pub fn base_type(ty: &str) -> &str {
    let mut t = ty.trim();
    loop {
        let inner = t
            .strip_prefix("Nullable(")
            .or_else(|| t.strip_prefix("LowCardinality("))
            .and_then(|rest| rest.strip_suffix(')'));
        match inner {
            Some(i) => t = i.trim(),
            None => break,
        }
    }
    let head = t.split_once('(').map(|(h, _)| h).unwrap_or(t);
    head.split_once(' ').map(|(h, _)| h).unwrap_or(head).trim()
}

fn cap(n: usize) -> u64 {
    (n as u64).min(i64::MAX as u64)
}

/// 顶层出结果的语句粗判（与另几档同一套启发式，词换成 ClickHouse 有的）。
pub fn query_is_select(stmt: &str) -> bool {
    let head = stmt
        .trim_start()
        .trim_start_matches('(')
        .trim_start()
        .to_ascii_lowercase();
    [
        "select", "with", "explain", "show", "desc", "describe", "exists",
    ]
    .iter()
    .any(|p| head.starts_with(p))
}

/// 一次执行的公共设置：格式 + 落库 + 服务端早停 + 可取消的 query_id + 传输压缩。
fn exec_settings(db: &str, max_rows: usize, query_id: Option<&str>) -> Vec<(&'static str, String)> {
    let mut v = vec![
        ("default_format", "JSONCompact".to_string()),
        ("max_result_rows", (max_rows + 1).to_string()),
        ("result_overflow_mode", "break".to_string()),
        // 数据面一律开 HTTP 压缩：ureq 的 gzip 特性会自动带 Accept-Encoding 并
        // 解压正文（实测夹具回 Content-Encoding: gzip），大导出不再付全量网络成本。
        ("enable_http_compression", "1".to_string()),
    ];
    if !db.trim().is_empty() {
        v.push(("database", db.trim().to_string()));
    }
    if let Some(q) = query_id {
        v.push(("query_id", q.to_string()));
    }
    v
}

// ── 连接生命周期 ─────────────────────────────────────────────────

fn ping(p: &Params) -> Result<(), String> {
    post(
        p,
        "SELECT 1",
        &[("default_format", "TabSeparated".to_string())],
        None,
        Some(Duration::from_secs(CATALOG_TIMEOUT_SECS)),
    )
    .map(|_| ())
}

/// 打开一条连接：探活成功后登记（HTTP 无长连接，登记的语义是「这套参数连得上」）。
pub fn open(key: &str, p: &Params) -> Result<(), String> {
    ping(p)?;
    SESSIONS.lock().unwrap().insert(key.to_string(), p.clone());
    Ok(())
}

pub fn is_open(key: &str) -> bool {
    SESSIONS.lock().unwrap().contains_key(key)
}

pub fn ensure(key: &str, p: &Params) -> Result<(), String> {
    if is_open(key) {
        return Ok(());
    }
    open(key, p)
}

pub fn close(key: &str) {
    let removed = SESSIONS.lock().unwrap().remove(key);
    drop(removed);
    LAST_QUERY.lock().unwrap().remove(key);
}

/// 「测试连接」：探活但不登记。
pub fn probe(p: &Params) -> Result<(), String> {
    ping(p)
}

// ── 目录清单 ─────────────────────────────────────────────────────

/// 目录类查询：短全局超时，卡死的元数据查询不会连带堵死取数。
fn catalog_rows(p: &Params, sql: &str) -> Result<Vec<Vec<String>>, String> {
    let settings = exec_settings("", QUERY_ROW_LIMIT, None);
    let reply = post(p, sql, &settings, None, Some(Duration::from_secs(CATALOG_TIMEOUT_SECS)))?;
    Ok(page_of(&reply.body, Vec::new(), &[], QUERY_ROW_LIMIT)?.rows)
}

fn catalog_list(p: &Params, sql: &str) -> Result<Vec<String>, String> {
    Ok(catalog_rows(p, sql)?
        .into_iter()
        .filter_map(|r| r.into_iter().next())
        .collect())
}

/// 服务器上的库清单。
pub fn try_list_databases(p: &Params) -> Result<Vec<String>, String> {
    catalog_list(p, "SHOW DATABASES")
}

/// 某库下的表清单。
///
/// 按引擎刨掉视图类，还要刨掉 `.inner_id.*` / `.inner.*`——物化视图的内表在
/// `system.tables` 里就是一张 MergeTree 真表，不滤掉树上会冒出一堆用户没建过的表。
pub fn try_list_tables(p: &Params, db: &str) -> Result<Vec<String>, String> {
    let engines = VIEW_ENGINES
        .iter()
        .map(|e| lit(e))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT name FROM system.tables WHERE database = {} AND engine NOT IN ({}) \
         AND name NOT LIKE '.inner%' ORDER BY name",
        lit(db),
        engines
    );
    catalog_list(p, &sql)
}

/// 某库下的普通视图清单。
pub fn try_list_views(p: &Params, db: &str) -> Result<Vec<String>, String> {
    catalog_list(
        p,
        &format!(
            "SELECT name FROM system.tables WHERE database = {} AND engine = 'View' ORDER BY name",
            lit(db)
        ),
    )
}

/// 某库下的物化视图清单（带内表过滤，理由同 [try_list_tables]）。
pub fn try_list_matviews(p: &Params, db: &str) -> Result<Vec<String>, String> {
    catalog_list(
        p,
        &format!(
            "SELECT name FROM system.tables WHERE database = {} AND engine = 'MaterializedView' \
             AND name NOT LIKE '.inner%' ORDER BY name",
            lit(db)
        ),
    )
}

/// 用户自定义函数（SQL UDF / 可执行 UDF）。ClickHouse 没有存储过程，UDF 也是
/// 服务端全局对象，不属于某一个库；树上仍然挂在展开的那个库下面，避免为了
/// 几个函数多造一层节点。
///
/// `system.functions.create_query` 在新版标了弃用但仍在；真被移除时退到
/// `system.user_defined_functions`（可执行 UDF 的目录表）。
pub fn try_list_routines(p: &Params) -> Result<Vec<String>, String> {
    match catalog_list(
        p,
        "SELECT name FROM system.functions WHERE create_query <> '' ORDER BY name",
    ) {
        Ok(names) => Ok(names),
        Err(_) => catalog_list(p, "SELECT name FROM system.user_defined_functions ORDER BY name"),
    }
}

/// 某表的列元数据。`is_in_primary_key` 给排序键内的列打主键标记——ClickHouse 的
/// 「主键」是排序键，既不唯一也不约束插入，这里只用作行身份。
pub fn try_table_columns(p: &Params, db: &str, table: &str) -> Result<Vec<ColMeta>, String> {
    let sql = format!(
        "SELECT name, type, default_kind, is_in_primary_key FROM system.columns \
         WHERE database = {} AND table = {} ORDER BY position",
        lit(db),
        lit(table)
    );
    let mut cols = Vec::new();
    for r in catalog_rows(p, &sql)? {
        if r.len() < 4 {
            continue;
        }
        let mut meta = ColMeta::new(r[0].clone(), r[1].clone(), ty_is_numeric(&r[1]));
        // ALIAS / MATERIALIZED 列的值由表达式算，MATERIALIZED 列还不进 `SELECT *`
        meta.writable = !matches!(r[2].as_str(), "ALIAS" | "MATERIALIZED");
        meta.pk = r[3] == "1";
        cols.push(meta);
    }
    Ok(cols)
}

/// 某库下的「表 → 列」，查询编辑器补全用；一次查完。
pub fn all_columns_by_table(p: &Params, db: &str) -> Vec<(String, Vec<String>)> {
    let sql = format!(
        "SELECT table, name FROM system.columns WHERE database = {} \
         AND name NOT LIKE '.inner%' ORDER BY table, position",
        lit(db)
    );
    let Ok(rows) = catalog_rows(p, &sql) else {
        return Vec::new();
    };
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    for row in rows {
        let (Some(table), Some(col)) = (row.first(), row.get(1)) else {
            continue;
        };
        match out.last_mut() {
            Some((name, cols)) if name == table => cols.push(col.clone()),
            _ => out.push((table.clone(), vec![col.clone()])),
        }
    }
    out
}

// ── 行取数 ───────────────────────────────────────────────────────

/// 表页取数的 SQL（状态栏也展示这条）。
///
/// `orders` 空着就不发 ORDER BY：表页这一页没有 WHERE 可裁剪分区，排序要跨全部
/// part 归并，大表上直接把打开表页拖死（见 select_table_sql 内的实测数字）。
/// 代价是不排序时 ClickHouse 不保证跨页行序，翻页可能重复 / 漏行——比打不开轻，
/// 且用户点列头排序会带上 ORDER BY。
pub fn select_table_sql(
    cols: &[ColMeta],
    db: &str,
    table: &str,
    where_sql: Option<&str>,
    orders: &[(String, bool)],
    limit: usize,
    offset: usize,
) -> String {
    let list = if cols.is_empty() {
        "*".to_string()
    } else {
        cols.iter()
            .map(|c| quote_ident(&c.name))
            .collect::<Vec<_>>()
            .join(", ")
    };
    // 兜底默认排序由 select_table 从 system.tables 的排序键取好后传进 `orders`，
    // 这里不再自己查目录：状态栏展示 SQL（backend）也走这条路，口径要一致。
    // 注意没带 ORDER BY 时 ClickHouse 不保证跨页行序（跨 part 读取顺序可变），
    // 拿不到排序键的表只能无序翻页，提示见 paging_notice。
    let keys: Vec<(String, bool)> = orders.to_vec();
    let order_part = if keys.is_empty() {
        String::new()
    } else {
        let parts: Vec<String> = keys
            .iter()
            .map(|(c, asc)| format!("{} {}", quote_ident(c), if *asc { "ASC" } else { "DESC" }))
            .collect();
        format!(" ORDER BY {}", parts.join(", "))
    };
    let where_part = where_sql.map(|w| format!(" WHERE {w}")).unwrap_or_default();
    format!(
        "SELECT {list} FROM {}{where_part}{order_part} LIMIT {} OFFSET {}",
        qualify(db, table),
        cap(limit),
        cap(offset)
    )
}

// ── 排序键（稳定分页）─────────────────────────────────────────────

/// 物化视图 `create_table_query` 里 `TO` 解析出的目标表。
#[derive(Debug, PartialEq, Eq)]
pub enum MvTarget {
    /// 显式目标：`TO db.tbl`（两段名字可带反引号）。
    Qualified { db: String, table: String },
    /// 隐式内表：`` TO `db`.`.inner_id.<uuid>` ``（或建 MV 时没写 TO，
    /// 内表名同样是 `.inner_id.` + MV 自身的 uuid）。存 uuid，按它回查
    /// `system.tables`。
    InnerUuid(String),
}

/// 从 CREATE MATERIALIZED VIEW 语句里抠 `TO <目标>`。
///
/// 手写小状态机（不能上正则，零新增依赖是硬约束）：跳过反引号 / 单引号内部
/// 和括号深度 >0 的位置，才认顶层裸词 `TO`（整词匹配，`toDate` 不算），
/// 随后取 `名字.名字` 两段。解析不出返回 `None`（无 TO 子句 = 隐式内表）。
pub fn parse_mv_target(create_sql: &str) -> Option<MvTarget> {
    let cs: Vec<char> = create_sql.chars().collect();
    let n = cs.len();
    let is_ident = |c: char| c.is_alphanumeric() || c == '_';
    let mut i = 0usize;
    let mut in_bt = false;
    let mut in_sq = false;
    let mut depth = 0usize;
    while i < n {
        let c = cs[i];
        if in_bt {
            if c == '`' {
                if cs.get(i + 1) == Some(&'`') {
                    i += 2;
                    continue;
                }
                in_bt = false;
            }
            i += 1;
            continue;
        }
        if in_sq {
            if c == '\'' {
                if cs.get(i + 1) == Some(&'\'') {
                    i += 2;
                    continue;
                }
                in_sq = false;
            }
            i += 1;
            continue;
        }
        match c {
            '`' => {
                in_bt = true;
                i += 1;
            }
            '\'' => {
                in_sq = true;
                i += 1;
            }
            '(' => {
                depth += 1;
                i += 1;
            }
            ')' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            _ if depth == 0 && !is_ident(c) => i += 1,
            _ if depth == 0 => {
                // 顶层裸词 token
                let start = i;
                while i < n && is_ident(cs[i]) {
                    i += 1;
                }
                let tok: String = cs[start..i].iter().collect();
                if !tok.eq_ignore_ascii_case("TO") {
                    continue;
                }
                let (a, b) = parse_to_names(&cs, &mut i)?;
                // `` `.inner_id.<uuid>` ``：目标名带这个前缀就是隐式内表。
                // 注意 uuid 段内也含点，只能剥固定前缀，不能按点再拆。
                for name in [b.as_str(), a.as_str()] {
                    if let Some(u) = name.strip_prefix(".inner_id.") {
                        return Some(MvTarget::InnerUuid(u.to_string()));
                    }
                }
                return Some(MvTarget::Qualified { db: a, table: b });
            }
            _ => i += 1,
        }
    }
    None
}

/// 读 `TO` 后面的 `名字.名字`（各段可反引号包裹，内部 `` `` `` 双写转义）。
/// 只找到一段（`TO `.inner_id.uuid` `` 独立成段）时第二段为空串。
/// `i` 传入时指向 `TO` 之后，返回时指向目标末尾。
fn parse_to_names(cs: &[char], i: &mut usize) -> Option<(String, String)> {
    let n = cs.len();
    // 跳空白
    while *i < n && cs[*i].is_whitespace() {
        *i += 1;
    }
    let read_name = |i: &mut usize| -> Option<String> {
        if cs.get(*i) == Some(&'`') {
            *i += 1;
            let mut out = String::new();
            while *i < n {
                let c = cs[*i];
                if c == '`' {
                    if cs.get(*i + 1) == Some(&'`') {
                        out.push('`');
                        *i += 2;
                        continue;
                    }
                    *i += 1;
                    return Some(out);
                }
                out.push(c);
                *i += 1;
            }
            return None; // 反引号没闭合，别硬猜
        }
        let mut out = String::new();
        while *i < n && (cs[*i].is_alphanumeric() || cs[*i] == '_' || cs[*i] == '.') {
            out.push(cs[*i]);
            *i += 1;
        }
        if out.is_empty() {
            None
        } else {
            Some(out)
        }
    };
    let first = read_name(i)?;
    // 裸词读法允许点号，`db.tbl` 会整段吞进来：按点拆一次（uuid 段带连字符，
    // 只会以反引号出现，不受影响）
    if let Some((a, b)) = first.split_once('.') {
        if !a.is_empty() && !b.is_empty() && !b.contains('.') {
            return Some((a.to_string(), b.to_string()));
        }
    }
    // 第二段还没到手：裸词可能把连接点吞在尾部（`db.` + 反引号段），
    // 也可能点还留在原地（反引号段 + `.` + 反引号段）
    if first.ends_with('.') || cs.get(*i) == Some(&'.') {
        let db = first.trim_end_matches('.').to_string();
        if cs.get(*i) == Some(&'.') {
            *i += 1;
        }
        let second = read_name(i)?;
        return Some((db, second));
    }
    Some((first, String::new()))
}

/// `sorting_key` / `primary_key` 文案 → 列名清单。
/// 只收裸列名：`(a DESC, b)`、`tupleElement(...)` 这类带修饰 / 表达式的段
/// 直接丢——发 ORDER BY 要加反引号，原文塞回去是注入口子。
pub fn split_sort_keys(s: &str) -> Vec<String> {
    s.split(',')
        .map(str::trim)
        .filter(|x| {
            !x.is_empty() && x.chars().all(|c| c.is_alphanumeric() || c == '_')
        })
        .map(|x| x.to_string())
        .collect()
}

/// 查 `system.tables` 单行：`engine / sorting_key / primary_key / create / uuid`。
fn table_info(p: &Params, db: &str, table: &str) -> Option<(String, String, String, String, String)> {
    let sql = format!(
        "SELECT engine, sorting_key, primary_key, create_table_query, toString(uuid) \
         FROM system.tables WHERE database = {} AND name = {} LIMIT 1",
        lit(db),
        lit(table)
    );
    catalog_rows(p, &sql)
        .ok()?
        .into_iter()
        .next()
        .and_then(|r| {
            (r.len() >= 5)
                .then(|| (r[0].clone(), r[1].clone(), r[2].clone(), r[3].clone(), r[4].clone()))
        })
}

/// 某表的排序键列名（可能为空 = 解析不出，调用方须按无序翻页处理）。
///
/// 为什么不只看 `system.columns.is_in_primary_key`：物化视图的列实测全是 0，
/// MV 自己的 `sorting_key` 也是空串——稳定分页要顺着 `create_table_query` 的
/// `TO` 目标（隐式内表按 `.inner_id.<uuid>` 回查 `system.tables`）拿**目标表**
/// 的排序键。`engine_full` 对 MV 是空串，这里不用它。
pub fn try_table_sort_keys(p: &Params, db: &str, table: &str) -> Vec<String> {
    let Some((engine, sorting, primary, create, uuid)) = table_info(p, db, table) else {
        return Vec::new();
    };
    if engine != "MaterializedView" {
        let v = split_sort_keys(&sorting);
        return if v.is_empty() { split_sort_keys(&primary) } else { v };
    }
    // 内表定位串：TO 的 `.inner_id.<uuid>`，或没写 TO 时 MV 自身 uuid。
    // 实测（24.8）内表行的 uuid 列和名字里嵌的 uuid **不相等**，所以按
    // `.inner_id.<uuid>` 表名回查，而不是 WHERE uuid=。
    let inner = match parse_mv_target(&create) {
        Some(MvTarget::Qualified { db, table }) => {
            let (s, pr) = table_info(p, &db, &table)
                .map(|(_, s, pr, _, _)| (s, pr))
                .unwrap_or_default();
            let v = split_sort_keys(&s);
            return if v.is_empty() { split_sort_keys(&pr) } else { v };
        }
        Some(MvTarget::InnerUuid(u)) => format!(".inner_id.{u}"),
        None => format!(".inner_id.{uuid}"),
    };
    if let Some((_, s, pr, _, _)) = table_info(p, db, &inner) {
        let v = split_sort_keys(&s);
        return if v.is_empty() { split_sort_keys(&pr) } else { v };
    }
    // 兜底：老版本把内表放在独立「库」里，只按表名全库找一次
    let sql = format!(
        "SELECT sorting_key, primary_key FROM system.tables WHERE name = {} LIMIT 1",
        lit(&inner)
    );
    catalog_rows(p, &sql)
        .ok()
        .and_then(|r| r.into_iter().next())
        .map(|r| {
            let v = split_sort_keys(r.first().map(String::as_str).unwrap_or(""));
            if v.is_empty() {
                split_sort_keys(r.get(1).map(String::as_str).unwrap_or(""))
            } else {
                v
            }
        })
        .unwrap_or_default()
}

/// 无序翻页的诚实提示（与「结果超过 N 行」同一套文案口径）。
pub fn paging_notice(ordered: bool) -> Option<&'static str> {
    (!ordered).then_some("该表解析不出排序键，分页未加 ORDER BY：翻页可能重复 / 漏行")
}

/// 表页取数：先查目录拿列形（带主键 / 只读标记），再按全限定名取一页。
#[allow(clippy::too_many_arguments)]
pub fn select_table(
    key: &str,
    p: &Params,
    db: &str,
    table: &str,
    where_sql: Option<&str>,
    orders: &[(String, bool)],
    offset: usize,
    limit: usize,
) -> Result<SelectPage, String> {
    select_table_noticed(key, p, db, table, where_sql, orders, offset, limit).map(|(page, notice)| {
        if let Some(n) = notice {
            eprintln!("[clickhouse] {db}.{table}：{n}");
        }
        page
    })
}

/// `select_table` + 无序提示：`SelectPage` 没有消息字段（`ExecOutcome.message`
/// 那套只在查询页可达），带外把提示还给上层，由上层并入状态栏 / 导出日志。
#[allow(clippy::too_many_arguments)]
pub fn select_table_noticed(
    key: &str,
    p: &Params,
    db: &str,
    table: &str,
    where_sql: Option<&str>,
    orders: &[(String, bool)],
    offset: usize,
    limit: usize,
) -> Result<(SelectPage, Option<&'static str>), String> {
    let mut cols = try_table_columns(p, db, table)?;
    let sort_keys = try_table_sort_keys(p, db, table);
    // MV 的列 is_in_primary_key 恒 0：用目标表排序键把行身份列补标上（元数据诚实）
    if !cols.iter().any(|c| c.pk) {
        for k in &sort_keys {
            if let Some(i) = cols.iter().position(|c| &c.name == k) {
                cols[i].pk = true;
            }
        }
    }
    let pk: Vec<usize> = cols
        .iter()
        .enumerate()
        .filter(|(_, c)| c.pk)
        .map(|(i, _)| i)
        .collect();
    // 用户没点列头排序时，拿目录里的排序键兜底发 ORDER BY：OFFSET 分页才有稳定
    // 行序（不兜底时大表 / MV 翻页会重复 / 漏行，导出正是这条路）。解析不出
    // 排序键才保持无序——跨全部 part 归并的代价换不来正确的分页，宁缺毋滥。
    let fallback: Vec<(String, bool)> = if orders.is_empty() {
        sort_keys
            .iter()
            .filter(|k| cols.iter().any(|c| &c.name == *k))
            .map(|k| (k.clone(), true))
            .collect()
    } else {
        Vec::new()
    };
    let eff_orders: &[(String, bool)] = if orders.is_empty() { &fallback } else { orders };
    // 多取一行探「后面还有没有」：HTTP 回包是一次性正文，不像游标能边读边停，
    // 页大小正好装满时会误判成还有下一页。page_of 收到 limit 就把多余那行丢掉。
    let probe = limit.saturating_add(1);
    let sql = select_table_sql(&cols, db, table, where_sql, eff_orders, probe, offset);
    let settings = exec_settings("", probe, None);
    let reply = post_keyed(key, p, &sql, &settings)?;
    let page = page_of(&reply.body, cols, &pk, limit)?;
    Ok((page, paging_notice(!eff_orders.is_empty())))
}

/// 当前筛选条件下的总行数。
pub fn count_table(
    key: &str,
    p: &Params,
    db: &str,
    table: &str,
    where_sql: Option<&str>,
) -> Result<usize, String> {
    let where_part = where_sql.map(|w| format!(" WHERE {w}")).unwrap_or_default();
    let sql = format!("SELECT count() FROM {}{where_part}", qualify(db, table));
    let settings = exec_settings("", 1, None);
    let reply = post_keyed(key, p, &sql, &settings)?;
    Ok(page_of(&reply.body, Vec::new(), &[], 1)?
        .rows
        .first()
        .and_then(|r| r.first())
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0))
}

/// 表页 / 计数走的惰性建连入口（与其它档一样，先保证登记在，再打网络）。
fn post_keyed(
    key: &str,
    p: &Params,
    sql: &str,
    settings: &[(&'static str, String)],
) -> Result<Reply, String> {
    post(p, sql, settings, Some(key), None)
}

// ── 语句执行 ─────────────────────────────────────────────────────

/// 执行一条语句（查询页 / 建表等）。`db` 是页签当前选的库。
pub fn execute_stmt(
    key: &str,
    p: &Params,
    db: &str,
    stmt: &str,
    max_rows: usize,
) -> Result<ExecOutcome, String> {
    let trimmed = stmt.trim();
    let settings = exec_settings(db, max_rows, None);
    let reply = post_keyed(key, p, trimmed, &settings)?;
    outcome(trimmed, reply, max_rows)
}

/// MCP / 单语句后台执行：每次请求挂上这个任务的 `query_id`，「停止」能真的从
/// 服务端掐断在跑的语句。
#[allow(dead_code)] // 只有 MCP 后台（lib）调用，UI 那份拷贝用不到
pub fn execute_job(
    job: &Job,
    p: &Params,
    db: &str,
    stmt: &str,
    max_rows: usize,
) -> Result<ExecOutcome, String> {
    if job.is_cancelled() {
        return Err("查询已取消".to_string());
    }
    let trimmed = stmt.trim();
    let settings = exec_settings(db, max_rows, Some(&job.query_id()));
    job.attach();
    let r = post(p, trimmed, &settings, None, None).and_then(|reply| outcome(trimmed, reply, max_rows));
    // 被取消 / 被放弃的收尾：detach 前对服务端兜底补一发 KILL（幂等；正常路径
    // UI 线程已经 interrupt 过，这里管住「只置了标志、没人 interrupt」的调用方）
    if job.is_cancelled() {
        job.cancel();
    }
    job.detach();
    r
}

// ── 后台脚本执行（查询页「运行」）───────────────────────────────

/// 一次后台脚本的取消通道。ClickHouse 没有可打断的本地句柄：置标志只能收住
/// 「语句之间」，正在跑的那条要另发 `KILL QUERY WHERE query_id = …`。
#[derive(Clone)]
pub struct Job {
    id: u64,
    cancel: Arc<AtomicBool>,
    params: Params,
}

impl Job {
    /// 只置标志：不碰网络，UI 线程直接调用也安全。
    pub fn request_stop(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    fn query_id(&self) -> String {
        format!("daro-{}-{}", std::process::id(), self.id)
    }

    /// 把本次任务当前在跑的 query_id 挂上 / 摘掉，供 `interrupt` 查。
    fn attach(&self) {
        RUNNING.lock().unwrap().insert(self.id, self.query_id());
    }

    fn detach(&self) {
        RUNNING.lock().unwrap().remove(&self.id);
    }

    /// 另发一次请求让服务端掐断；要连服务器，可能阻塞，调用方放后台线程。
    pub fn interrupt(&self) {
        let qid = RUNNING.lock().unwrap().get(&self.id).cloned();
        if let Some(qid) = qid {
            let _ = kill_query(&self.params, &qid);
        }
    }

    /// 置标志 + 掐服务端：给「语句被放弃 / 报错收场但服务端可能还在跑」的兜底
    /// 路径用（run_script / execute_job 内部已在跑完处调用；UI 的「停止」经
    /// backend::Job::cancel 走同一口径）。KILL 幂等，重复发没有副作用。
    pub fn cancel(&self) {
        self.request_stop();
        self.interrupt();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

/// 分配一个后台任务号（尚未挂 query_id）。
pub fn create_job(p: &Params) -> Job {
    let id = NEXT_JOB.fetch_add(1, Ordering::Relaxed);
    Job {
        id,
        cancel: Arc::new(AtomicBool::new(false)),
        params: p.clone(),
    }
}

/// 逐条执行脚本（每条一次 HTTP 请求），支持「停止」；
/// `continue_on_error=false` 时第一条报错就收手。
///
/// ClickHouse 没有跨语句事务，`supports_tx` 为 false，所以 `tx` 恒是 `None`，
/// 原样还回；`rolled_back` / `aborted_tx` 也因此恒 false。
pub fn run_script(
    job: &Job,
    p: &Params,
    db: &str,
    stmts: &[String],
    max_rows: usize,
    continue_on_error: bool,
    tx: Option<TxHandle>,
) -> (ScriptRun, Option<TxHandle>) {
    let started = Instant::now();
    let mut runs = Vec::with_capacity(stmts.len());
    let mut cancelled = false;
    let settings = exec_settings(db, max_rows, Some(&job.query_id()));
    job.attach();
    for stmt in stmts {
        if job.is_cancelled() {
            cancelled = true;
            break;
        }
        let sw = Instant::now();
        let trimmed = stmt.trim();
        let result = post(p, trimmed, &settings, None, None).and_then(|reply| {
            outcome(trimmed, reply, max_rows)
        });
        let failed = result.is_err();
        runs.push(StmtRun {
            elapsed_ms: sw.elapsed().as_millis(),
            result,
        });
        if failed && !continue_on_error {
            break;
        }
    }
    // 收尾兜底：取消或因错收场时，服务端若还挂着这条 query_id 一律 KILL 掉
    // （幂等）。正常「停止」UI 线程已 interrupt，这里补的是无人 interrupt 的放弃路径。
    if cancelled || job.is_cancelled() {
        job.cancel();
    }
    job.detach();
    (
        ScriptRun {
            runs,
            open_error: None,
            cancelled,
            rolled_back: false,
            aborted_tx: false,
            total_ms: started.elapsed().as_millis(),
        },
        tx,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p() -> Params {
        Params {
            host: "127.0.0.1".into(),
            port: 8123,
            user: "default".into(),
            password: "".into(),
            dbname: "default".into(),
        }
    }

    /// 主机字段四种写法都要落对，尤其 `https://` 前缀——托管实例只有 TLS 口。
    #[test]
    fn endpoint_accepts_bare_host_host_port_and_scheme() {
        assert_eq!(p().endpoint(), ("http://127.0.0.1".into(), 8123));
        let mut q = p();
        q.host = "ch.example.com:8443".into();
        q.port = 8123;
        assert_eq!(q.endpoint(), ("http://ch.example.com".into(), 8443));
        q.host = "https://ch.example.com".into();
        assert_eq!(q.endpoint(), ("https://ch.example.com".into(), 8123));
        q.host = "https://ch.example.com/".into();
        q.port = 0;
        assert_eq!(q.endpoint(), ("https://ch.example.com".into(), 8123));
    }

    #[test]
    fn quotes_and_qualifies_like_clickhouse() {
        assert_eq!(quote_ident("a`b"), "`a``b`");
        assert_eq!(qualify("my db", "t"), "`my db`.`t`");
        assert_eq!(lit("it's\\x"), "'it''s\\\\x'");
    }

    /// 目录里的类型带包装，数值判定要穿透 Nullable / LowCardinality 和参数。
    #[test]
    fn numeric_detection_unwraps_types() {
        assert!(ty_is_numeric("Nullable(UInt64)"));
        assert!(ty_is_numeric("Decimal(10, 2)"));
        assert!(ty_is_numeric("Float32"));
        assert!(!ty_is_numeric("LowCardinality(String)"));
        assert!(!ty_is_numeric("DateTime64(3, 'UTC')"));
        assert_eq!(base_type("Nullable(LowCardinality(FixedString(16)))"), "FixedString");
    }

    #[test]
    fn selects_push_paging_and_only_orders_on_request() {
        let mut cols =
            vec![ColMeta::new("id", "UInt64", true), ColMeta::new("nm", "String", false)];
        // 排序键列只用于行身份，不参与默认排序
        cols[0].pk = true;
        let sql = select_table_sql(&cols, "db", "t", None, &[], 100, 200);
        assert_eq!(sql, "SELECT `id`, `nm` FROM `db`.`t` LIMIT 100 OFFSET 200");
        let sql = select_table_sql(&cols, "db", "t", Some("`nm` = 'x'"), &[("nm".into(), false)], 5, 0);
        assert_eq!(
            sql,
            "SELECT `id`, `nm` FROM `db`.`t` WHERE `nm` = 'x' ORDER BY `nm` DESC LIMIT 5 OFFSET 0"
        );
    }

    /// JSONCompact 回包 → 网格：NULL、数值列对齐标记、同名列都要按统一口径折。
    /// 64 位整数服务端给的是 JSON 字符串（实测），对齐仍要按类型判成数值。
    #[test]
    fn parses_json_compact_packet() {
        let body = r#"{"meta":[{"name":"a","type":"UInt64"},{"name":"a","type":"String"}],
                       "data":[["1","x"],["2",null]],"rows":2}"#;
        let page = page_of(body, Vec::new(), &[], 10).unwrap();
        assert!(page.columns[0].numeric, "UInt64 要按数值列对齐");
        assert!(!page.columns[1].numeric);
        assert_eq!(page.columns[1].name, "a:1", "同名列要加序号后缀");
        assert_eq!(page.rows[0], vec!["1".to_string(), "x".to_string()]);
        assert_eq!(page.rows[1][1], NULL_TEXT);
        assert!(!page.truncated);
    }

    #[test]
    fn marks_truncation_at_row_limit() {
        let body = r#"{"meta":[{"name":"a","type":"UInt8"}],"data":[[1],[2],[3]],"rows":3}"#;
        let page = page_of(body, Vec::new(), &[], 2).unwrap();
        assert_eq!(page.rows.len(), 2);
        assert!(page.truncated);
    }

    /// 行身份按排序键下标取值，查询页（无 pk）就是空向量。
    #[test]
    fn row_key_follows_sort_key_columns() {
        let body = r#"{"meta":[{"name":"a","type":"UInt8"},{"name":"b","type":"String"}],"data":[[1,"x"]]}"#;
        let page = page_of(body, Vec::new(), &[0], 10).unwrap();
        assert_eq!(page.keys[0], vec!["1".to_string()]);
        let page = page_of(body, Vec::new(), &[], 10).unwrap();
        assert!(page.keys[0].is_empty());
    }

    /// 非 SELECT 的回包是空正文，不能当解析失败。
    #[test]
    fn empty_body_is_not_a_parse_error() {
        let page = page_of("", Vec::new(), &[], 10).unwrap();
        assert!(page.rows.is_empty());
        assert!(!page.truncated);
    }

    #[test]
    fn written_rows_comes_from_summary_header() {
        let r = Reply {
            body: String::new(),
            summary: Some(r#"{"read_rows":"0","written_rows":"42"}"#.into()),
        };
        assert_eq!(r.written_rows(), 42);
        let r = Reply { body: String::new(), summary: None };
        assert_eq!(r.written_rows(), 0);
    }

    #[test]
    fn url_param_encoding_covers_identifier_chars() {
        assert_eq!(enc("a b'c/d"), "a%20b%27c%2Fd");
        assert_eq!(enc("default"), "default");
    }

    #[test]
    fn select_headwords_cover_clickhouse_read_statements() {
        assert!(query_is_select("  WITH x AS (SELECT 1) SELECT * FROM x"));
        assert!(query_is_select("EXPLAIN PIPELINE SELECT 1"));
        assert!(query_is_select("SHOW DATABASES"));
        assert!(!query_is_select("INSERT INTO t VALUES (1)"));
    }

    /// 服务端早停要跟着页大小走，带库名和 query_id 时都得挂上，数据面恒带压缩开关。
    #[test]
    fn exec_settings_caps_result_and_carries_cancel_id() {
        let s = exec_settings("daro_test", 500, Some("daro-1-2"));
        let got: Vec<&str> = s.iter().map(|(k, _)| *k).collect();
        assert_eq!(
            got,
            vec![
                "default_format",
                "max_result_rows",
                "result_overflow_mode",
                "enable_http_compression",
                "database",
                "query_id"
            ]
        );
        assert_eq!(s[1].1, "501", "上限要多留一行才判得出「还有更多」");
        assert_eq!(s[3].1, "1", "数据面必须开 HTTP 压缩");
        assert_eq!(s[5].1, "daro-1-2");
        let s = exec_settings("", 10, None);
        assert_eq!(s.len(), 4, "没库名和 query_id 就不该塞空参数");
    }

    /// 复合列要折成 ClickHouse 字面量，而不是 JSON 原文（贴回 SQL 要能执行）。
    #[test]
    fn composite_values_render_as_clickhouse_literals() {
        let arr: Json = serde_json::from_str(r#"["a","b'c"]"#).unwrap();
        assert_eq!(value_text(&arr), "['a', 'b\\'c']");
        let map: Json = serde_json::from_str(r#"{"k":"v"}"#).unwrap();
        assert_eq!(value_text(&map), "{'k': 'v'}");
        // Tuple 在 JSONCompact 里就是数组；嵌套 + 数值 + NULL 元素
        let nested: Json = serde_json::from_str(r#"[1,["x",null],{"a":[true]}]"#).unwrap();
        assert_eq!(value_text(&nested), "[1, ['x', NULL], {'a': [true]}]");
        // 反斜杠要双写（ClickHouse 字面量吃反斜杠转义）
        let bs: Json = serde_json::from_str(r#"["a\\b"]"#).unwrap();
        assert_eq!(value_text(&bs), "['a\\\\b']");
        // 标量口径不变：字符串原样、NULL 占位、数字按 JSON 原文
        assert_eq!(value_text(&Json::String("hi".into())), "hi");
        assert_eq!(value_text(&Json::Null), NULL_TEXT);
        assert_eq!(value_text(&Json::from(42u64)), "42");
    }

    /// `TO` 解析：显式目标 / 反引号 / 隐式内表 uuid / 干扰项（引号、括号、词中词）。
    #[test]
    fn parses_mv_to_target_from_create_statement() {
        // 实测 24.8 的原样回包（裸名两段）
        let q = parse_mv_target(
            "CREATE MATERIALIZED VIEW probe_ch.mv_b TO probe_ch.t (`id` UInt64) AS SELECT id FROM probe_ch.t WHERE id > 0",
        );
        assert_eq!(q, Some(MvTarget::Qualified { db: "probe_ch".into(), table: "t".into() }));
        // 带空格 / 反引号的库表名（列定义里的反引号不能干扰扫描）
        let q = parse_mv_target(
            "CREATE MATERIALIZED VIEW `my db`.mv (`a``b` UInt8) TO `my db`.`dest tbl` AS SELECT 1",
        );
        assert_eq!(q, Some(MvTarget::Qualified { db: "my db".into(), table: "dest tbl".into() }));
        // 隐式内表：目标名带 `.inner_id.` 前缀 → 只给 uuid
        let q = parse_mv_target(
            "CREATE MATERIALIZED VIEW d.mv TO d.`.inner_id.9a8da4e4-d312-4c6c-ae9c-12c357eb6494` AS SELECT 1",
        );
        assert_eq!(q, Some(MvTarget::InnerUuid("9a8da4e4-d312-4c6c-ae9c-12c357eb6494".into())));
        // 干扰项：字符串里的 TO、函数名 toDate（词中词）、顶层 ORDER BY 都不算命中；
        // 没写 TO 子句 → None（调用方走 MV 自身 uuid 的 `.inner_id.` 兜底）
        assert_eq!(parse_mv_target("CREATE MATERIALIZED VIEW d.mv AS SELECT toDate(x) AS `TO`, 'TO y' AS s FROM d.t ORDER BY x"), None);
        // 单段（TO 后只有内表名，没带库前缀）
        let q = parse_mv_target("CREATE MATERIALIZED VIEW d.mv TO `.inner_id.1111` AS SELECT 1");
        assert_eq!(q, Some(MvTarget::InnerUuid("1111".into())));
        // 大小写混写的 to 也认
        let q = parse_mv_target("CREATE MATERIALIZED VIEW d.mv to d.t AS SELECT 1");
        assert_eq!(q, Some(MvTarget::Qualified { db: "d".into(), table: "t".into() }));
    }

    /// 排序键文案 → 列名：只收裸列名，带修饰 / 表达式的段丢掉。
    #[test]
    fn sort_key_splitting_keeps_bare_columns_only() {
        assert_eq!(split_sort_keys("id"), vec!["id".to_string()]);
        assert_eq!(split_sort_keys("a, b"), vec!["a".to_string(), "b".to_string()]);
        assert_eq!(split_sort_keys("(a, b)"), Vec::<String>::new(), "外层括号残段不是裸列名");
        assert_eq!(split_sort_keys(""), Vec::<String>::new());
        // DESC 修饰和表达式列不认（发 ORDER BY 要重新加反引号，原文塞回去不安全）
        assert_eq!(split_sort_keys("id DESC, ts"), vec!["ts".to_string()]);
        assert_eq!(split_sort_keys("tupleElement(t, 1), k"), vec!["k".to_string()]);
    }

    /// 无序翻页要有诚实提示，有序时不给。
    #[test]
    fn unordered_paging_is_disclosed() {
        assert!(paging_notice(true).is_none());
        let n = paging_notice(false).unwrap();
        assert!(n.contains("排序键") && n.contains("重复"), "提示要说清后果：{n}");
    }

    /// 连不上（端口没人监听）时要把登记标成「没打开」，上层 read_retry 才会重连
    /// 重试；留着标记的话这条连接之后每次刷新都只重复报同一个断连错误。
    #[test]
    fn transport_failure_clears_the_marker() {
        let key = "clickhouse-断连标记";
        let dead = Params { port: 1, ..p() };
        SESSIONS.lock().unwrap().insert(key.to_string(), dead.clone());
        let e = execute_stmt(key, &dead, "", "SELECT 1", 10).unwrap_err();
        assert!(!e.is_empty(), "要把失败原因报出去：{e}");
        assert!(!is_open(key), "通道失败后不该还标着已打开");
        close(key);
    }

    // ── 真机用例（本机 Docker 夹具，默认跳过）────────────────────

    /// 夹具服务：`daro-ch-test` 容器（HTTP 127.0.0.1:18123，口令 daro-test）。
    /// 连不上就返回 `None`，让用例打印 skip——这几条证的是「HTTP 协议层真的走得通」，
    /// 骗过去的通过没有意义。
    fn ch_server() -> Option<Params> {
        let p = Params {
            host: std::env::var("DARO_CH_HOST").unwrap_or_else(|_| "127.0.0.1".into()),
            port: std::env::var("DARO_CH_PORT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(18123),
            user: std::env::var("DARO_CH_USER").unwrap_or_else(|_| "default".into()),
            password: std::env::var("DARO_CH_PASSWORD").unwrap_or_else(|_| "daro-test".into()),
            dbname: String::new(),
        };
        match probe(&p) {
            Ok(()) => Some(p),
            Err(e) => {
                eprintln!("[clickhouse] skip：夹具不可达（{e}）");
                None
            }
        }
    }

    /// 每次运行一个独占的库 + 独占的连接键，跑完整库删掉：ClickHouse 没有事务，
    /// 夹具只能靠名字隔离，否则并行用例互踩。
    fn ch_fixture(tag: &str) -> Option<(String, Params, String)> {
        let p = ch_server()?;
        let db = format!("daro_it_{tag}");
        let key = format!("clickhouse-真机-{tag}");
        close(&key);
        ensure(&key, &p).expect("夹具连不上");
        // 建库这一步不能带 dbname：URL 上的 database 参数会先校验库存在，
        // 库还没建就直接 UNKNOWN_DATABASE
        execute_stmt(&key, &p, "", &format!("DROP DATABASE IF EXISTS `{db}`"), 0)
            .expect("夹具清场失败");
        execute_stmt(&key, &p, "", &format!("CREATE DATABASE IF NOT EXISTS `{db}`"), 0)
            .unwrap_or_else(|e| panic!("夹具建库失败：{e}"));
        for stmt in [
            format!(
                "CREATE TABLE IF NOT EXISTS `{db}`.member \
                 (id UInt64, nm LowCardinality(String), score Nullable(Float64), \
                  tags Array(String), at DateTime64(3, 'UTC')) \
                 ENGINE = MergeTree ORDER BY id"
            ),
            format!(
                "CREATE MATERIALIZED VIEW IF NOT EXISTS `{db}`.mv_cnt \
                 ENGINE = MergeTree ORDER BY () AS \
                 SELECT nm, count() AS c FROM `{db}`.member GROUP BY nm"
            ),
            format!(
                "CREATE VIEW IF NOT EXISTS `{db}`.v_nm AS \
                 SELECT id, nm FROM `{db}`.member WHERE score IS NOT NULL"
            ),
        ] {
            execute_stmt(&key, &p, &db, &stmt, 0).unwrap_or_else(|e| panic!("夹具建对象失败：{e}\n{stmt}"));
        }
        Some((key, p, db))
    }

    fn ch_teardown(key: &str, p: &Params, db: &str) {
        let _ = execute_stmt(key, p, "", &format!("DROP DATABASE IF EXISTS `{db}`"), 0);
        close(key);
    }

    /// 目录三查 + 列形：树上「表 / 视图 / 物化视图」三类各自拿到该拿的，
    /// 且物化视图的内表 `.inner_id.*` 不许混进表清单。
    #[test]
    #[ignore = "打本机 ClickHouse 容器，需要服务可达"]
    fn catalog_splits_tables_views_and_matviews() {
        let Some((key, p, db)) = ch_fixture("catalog") else { return };
        execute_stmt(&key, &p, &db, "INSERT INTO member VALUES (1, '张三', 9.5, ['a','b'], now64(3))", 0)
            .expect("夹具写行失败");

        assert!(try_list_databases(&p).unwrap().contains(&db));
        assert_eq!(try_list_tables(&p, &db).unwrap(), vec!["member".to_string()]);
        assert_eq!(try_list_views(&p, &db).unwrap(), vec!["v_nm".to_string()]);
        assert_eq!(try_list_matviews(&p, &db).unwrap(), vec!["mv_cnt".to_string()]);

        let cols = try_table_columns(&p, &db, "member").unwrap();
        let names: Vec<&str> = cols.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["id", "nm", "score", "tags", "at"]);
        assert!(cols[0].pk, "排序键列要标成主键，网格才有行身份");
        assert!(cols[0].numeric, "UInt64 即便回包是字符串也要按数值对齐");
        assert!(!cols[1].numeric);
        assert!(cols.iter().all(|c| c.writable), "普通列没有只读标记");

        let by_table = all_columns_by_table(&p, &db);
        assert!(by_table.iter().any(|(t, c)| t == "member" && c.len() == 5));
        ch_teardown(&key, &p, &db);
    }

    /// 取数一条链：筛选 / 排序下推 + 翻页 + 计数 + 中文与 NULL 的原样回传。
    #[test]
    #[ignore = "打本机 ClickHouse 容器，需要服务可达"]
    fn pages_filters_and_sorts_like_the_grid() {
        let Some((key, p, db)) = ch_fixture("grid") else { return };
        execute_stmt(
            &key,
            &p,
            &db,
            "INSERT INTO member (id, nm, score) VALUES \
             (1, '张三', 1.5), (2, '李四', NULL), (3, '王五', 3.5), (4, '赵六', 4.5)",
            0,
        )
        .expect("夹具写行失败");

        // 默认页现在会按目录里的排序键兜底发 ORDER BY（稳定分页），
        // 这里显式点排序的行为不变
        let page = select_table(&key, &p, &db, "member", None, &[("id".into(), true)], 0, 3).unwrap();
        assert_eq!(page.rows.len(), 3);
        assert!(page.truncated, "还有第 4 行就要标截断");
        assert_eq!(page.rows[0][0], "1");
        assert_eq!(page.keys[0], vec!["1".to_string()], "行身份取排序键");

        let next =
            select_table(&key, &p, &db, "member", None, &[("id".into(), true)], 3, 3).unwrap();
        assert_eq!(next.rows.len(), 1);
        assert_eq!(next.rows[0][0], "4");

        let sorted = select_table(
            &key,
            &p,
            &db,
            "member",
            Some("score IS NOT NULL"),
            &[("score".to_string(), false)],
            0,
            10,
        )
        .unwrap();
        let ids: Vec<&str> = sorted.rows.iter().map(|r| r[0].as_str()).collect();
        assert_eq!(ids, vec!["4", "3", "1"], "ORDER BY score DESC 要真的下推");
        assert_eq!(sorted.rows[0][1], "赵六", "中文原样回传");

        assert_eq!(count_table(&key, &p, &db, "member", None).unwrap(), 4);
        assert_eq!(
            count_table(&key, &p, &db, "member", Some("score IS NULL")).unwrap(),
            1
        );

        let nulls = select_table(&key, &p, &db, "member", Some("id = 2"), &[], 0, 1).unwrap();
        assert_eq!(nulls.rows[0][2], NULL_TEXT, "NULL 要落成占位文本");
        ch_teardown(&key, &p, &db);
    }

    /// 查询页「运行」：逐条出结果、写入行数取自 X-ClickHouse-Summary（含物化视图
    /// 的副作用行），「停止」要真的让服务端把在跑的语句掐了。
    #[test]
    #[ignore = "打本机 ClickHouse 容器，需要服务可达"]
    fn runs_scripts_and_kills_a_live_query() {
        let Some((key, p, db)) = ch_fixture("script") else { return };
        let stmts: Vec<String> = [
            "CREATE TABLE t_one (id UInt64) ENGINE = MergeTree ORDER BY id",
            "INSERT INTO t_one SELECT number FROM numbers(5)",
            "SELECT count() FROM t_one",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let job = create_job(&p);
        let (run, tx) = run_script(&job, &p, &db, &stmts, QUERY_ROW_LIMIT, false, None);
        assert!(tx.is_none(), "ClickHouse 没有事务，句柄不该凭空冒出来");
        assert_eq!(run.runs.len(), 3, "三条都要跑完：{:?}", run.runs[0].result);
        assert!(!run.cancelled && !run.rolled_back && !run.aborted_tx);
        for r in &run.runs {
            assert!(r.result.is_ok(), "夹具脚本失败：{:?}", r.result.as_ref().err());
        }
        let page = run.runs[2].result.as_ref().unwrap().select.as_ref().unwrap();
        assert_eq!(page.rows[0][0], "5");

        // 中途报错 + continue_on_error=false：后面的语句不再执行
        let half = vec![
            "SELECT 1".to_string(),
            "SELECT * FROM 不存在".to_string(),
            "SELECT 2".to_string(),
        ];
        let job2 = create_job(&p);
        let (run2, _) = run_script(&job2, &p, &db, &half, QUERY_ROW_LIMIT, false, None);
        assert_eq!(run2.runs.len(), 2, "遇错即停，第三条不该跑");
        assert!(run2.runs[1].result.is_err());

        // 长跑语句：cancel 之后服务端进程表里不该再留这条 query_id。
        // 不能用 `count() FROM numbers(N)`——服务端能在毫秒级算完并缓冲整个
        // 回包，600 毫秒后 cancel 时语句早结束了（实测本机 24.8 约 0.5 秒）；
        // 改成逐行 toString + 多级 multiIf 过滤，稳定跑 3 秒以上
        let slow = create_job(&p);
        let qid = slow.query_id();
        let p2 = p.clone();
        let worker = slow.clone();
        let heavy = "SELECT count() FROM numbers(100000000) \
                     WHERE multiIf(toString(rand() + number) LIKE '%111111%', 1, \
                                   toString(number * number) LIKE '%999999%', 1, 0)";
        let h = std::thread::spawn(move || execute_job(&worker, &p2, "", heavy, 10));
        std::thread::sleep(std::time::Duration::from_millis(600));
        slow.cancel();
        let err = h.join().unwrap().expect_err("被 KILL 的语句该报错");
        assert!(
            err.contains("CANCELLED") || err.contains("KILLED"),
            "取消要拿到服务端的明确答复：{err}"
        );
        let left = execute_stmt(
            &key,
            &p,
            "",
            &format!("SELECT count() FROM system.processes WHERE query_id = {}", lit(&qid)),
            1,
        )
        .unwrap();
        assert_eq!(left.select.unwrap().rows[0][0], "0", "服务端还在跑就没掐干净");
        ch_teardown(&key, &p, &db);
    }

    /// 稳定分页：MV 列的 `is_in_primary_key` 恒 0、MV 自身 `sorting_key` 是空串
    /// （实测 24.8），排序键必须顺着 `create_table_query` 的目标表解析出来，
    /// 表页 / 导出默认页才有确定行序；解析不出的表要带诚实提示。
    #[test]
    #[ignore = "打本机 ClickHouse 容器，需要服务可达"]
    fn mv_paging_resolves_destination_sort_key() {
        let Some((key, p, db)) = ch_fixture("sortkey") else { return };
        // 先建对象再写行：MV 只对创建后的插入生效
        for stmt in [
            format!(
                "CREATE TABLE `{db}`.dst (id UInt64, nm String) \
                 ENGINE = MergeTree ORDER BY (id, nm)"
            ),
            format!(
                "CREATE MATERIALIZED VIEW `{db}`.mv_nm ENGINE = MergeTree ORDER BY nm AS \
                 SELECT nm, count() AS c FROM `{db}`.member GROUP BY nm"
            ),
            format!(
                "CREATE MATERIALIZED VIEW `{db}`.mv_to TO `{db}`.dst AS \
                 SELECT id, nm FROM `{db}`.member WHERE score IS NOT NULL"
            ),
        ] {
            execute_stmt(&key, &p, &db, &stmt, 0).unwrap_or_else(|e| panic!("夹具建对象失败：{e}"));
        }
        execute_stmt(
            &key,
            &p,
            &db,
            "INSERT INTO member (id, nm, score) VALUES (3, '王五', 3.5), (1, '张三', 1.5), (2, '李四', NULL)",
            0,
        )
        .expect("夹具写行失败");

        // MV 列目录全不标主键（is_in_primary_key=0 的服务端事实）
        let cols = try_table_columns(&p, &db, "mv_nm").unwrap();
        assert!(cols.iter().all(|c| !c.pk), "MV 列的 is_in_primary_key 实测全 0");
        assert_eq!(
            try_table_sort_keys(&p, &db, "mv_nm"),
            vec!["nm".to_string()],
            "隐式内表（无 TO）要按 .inner_id.<uuid> 解析"
        );
        assert_eq!(
            try_table_sort_keys(&p, &db, "mv_to"),
            vec!["id".to_string(), "nm".to_string()],
            "TO 目标要跟着走"
        );

        // 默认排序 + 行身份都来自目标表排序键：跨页拼接不重不漏
        let (page, notice) =
            select_table_noticed(&key, &p, &db, "mv_nm", None, &[], 0, 1).unwrap();
        assert!(notice.is_none(), "解析出排序键就不该报无序提示：{notice:?}");
        assert_eq!(page.rows.len(), 1);
        assert_eq!(page.keys[0], vec!["张三".to_string()], "行身份取解析出的排序键（UTF-8 字节序张<李<王）");
        let page2 = select_table(&key, &p, &db, "mv_nm", None, &[], 1, 1).unwrap();
        assert_eq!(page2.rows[0][0], "李四", "第二页按 nm 升序衔接");
        let all = select_table(&key, &p, &db, "mv_nm", None, &[], 0, 10).unwrap();
        assert_eq!(all.rows.len(), 3);

        // 无排序键的表（ORDER BY () 的 mv_cnt）：保持无序，但提示必须诚实
        let (page, notice) =
            select_table_noticed(&key, &p, &db, "mv_cnt", None, &[], 0, 10).unwrap();
        assert!(page.rows.iter().all(|r| r.len() == 2));
        if try_table_sort_keys(&p, &db, "mv_cnt").is_empty() {
            assert!(notice.is_some(), "解析不出排序键时必须报「翻页可能重复/漏行」");
        }
        ch_teardown(&key, &p, &db);
    }

    /// 压缩链路 + 服务端 query_id 台账：数据面带 `enable_http_compression=1`
    /// 后正文要能照常解压；响应头里的 id 记进连接键，`cancel_last_query`
    /// 才有东西可 KILL（24.8 无 `KILL QUERY IF EXISTS` 语法，用 WHERE 形态，幂等）。
    #[test]
    #[ignore = "打本机 ClickHouse 容器，需要服务可达"]
    fn compressed_pages_record_query_id_for_cancel() {
        let Some((key, p, db)) = ch_fixture("gz") else { return };
        execute_stmt(&key, &p, &db, "INSERT INTO member SELECT number, concat('n', toString(number)), 1.0, ['a'], now64(3) FROM numbers(5000)", 0)
            .expect("夹具写行失败");
        // 5000 行走压缩路径：解压坏了在这里就炸了
        let out = execute_stmt(&key, &p, &db, "SELECT id, nm FROM member ORDER BY id", 6000).unwrap();
        let page = out.select.unwrap();
        assert_eq!(page.rows.len(), 5000, "压缩正文必须完整解压：{} 行", page.rows.len());
        assert_eq!(page.rows[4999][1], "n4999");
        // 台账里有 id（服务端响应头回传），且对已结束的查询 cancel 不报错也不炸
        assert!(LAST_QUERY.lock().unwrap().contains_key(&key), "响应头 X-ClickHouse-Query-Id 没记上");
        cancel_last_query(&key, &p);
        cancel_last_query("clickhouse-不存在的键", &p);
        // Array(String) 列渲染成 ClickHouse 字面量（任务 5 的真机口径）
        let out = execute_stmt(&key, &p, &db, "SELECT tags FROM member LIMIT 1", 1).unwrap();
        assert_eq!(out.select.unwrap().rows[0][0], "['a']");
        ch_teardown(&key, &p, &db);
    }
}
